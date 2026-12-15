//! Media Foundation 硬解后端：H.264 解码器 MFT，输出 NV12。
//!
//! 只用硬件解码器（`MFT_ENUM_FLAG_HARDWARE`）并给它挂上 D3D11 设备管理器走 DXVA。枚举不到、
//! 激活失败、类型设置失败，一律返回 `Err`：调用方据此让这一路不宣告 AVC，服务端退回软件解码。
//!
//! COM 对象全部活在本结构里，而本结构只在解码线程上创建和使用。

use std::mem::ManuallyDrop;
use std::ptr::null_mut;
use std::sync::OnceLock;

use ironrdp_egfx::annex_b::{AccessUnit, ParameterSets};
use tracing::debug;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_FLAG, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
};
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFActivate, IMFDXGIDeviceManager, IMFMediaType, IMFSample, IMFTransform,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_FRAME_SIZE,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_VERSION, MFCreateDXGIDeviceManager, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFStartup, MFT_CATEGORY_VIDEO_DECODER,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_H264,
    MFVideoFormat_NV12,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::core::{Error, GUID, IUnknown, Interface};

use super::convert;
use super::decoder::{Backend, Decoded, RawFrame};

/// 进程级的 Media Foundation 启动：只要成功过一次就不再重复。
fn startup() -> Result<(), String> {
    static STARTED: OnceLock<Result<(), String>> = OnceLock::new();
    STARTED
        .get_or_init(|| {
            // SAFETY: 没有参数要解引用；MFStartup 只在本进程生效，重复调用也安全。
            unsafe { MFStartup(MF_VERSION, 0) }.map_err(|error| format!("MFStartup 失败：{error}"))
        })
        .clone()
}

fn describe(error: Error) -> String {
    error.to_string()
}

fn create_device() -> Result<ID3D11Device, String> {
    let mut device: Option<ID3D11Device> = None;
    // SAFETY: 适配器传空表示用默认显卡；输出指针指向本函数里的局部变量，调用期间有效。
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_FLAG(0),
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
    }
    .map_err(|error| format!("创建 D3D11 设备失败：{error}"))?;
    device.ok_or_else(|| "D3D11 没有给出设备".to_owned())
}

fn create_device_manager(device: &ID3D11Device) -> Result<IMFDXGIDeviceManager, String> {
    let mut token = 0u32;
    let mut manager: Option<IMFDXGIDeviceManager> = None;
    // SAFETY: 两个输出指针都指向本函数里的局部变量。
    unsafe { MFCreateDXGIDeviceManager(&mut token, &mut manager) }
        .map_err(|error| format!("创建显卡设备管理器失败：{error}"))?;
    let manager = manager.ok_or_else(|| "没有拿到显卡设备管理器".to_owned())?;
    let unknown: IUnknown = device
        .cast()
        .map_err(|error| format!("D3D11 设备不是 IUnknown：{error}"))?;
    // SAFETY: `unknown` 在调用期间有效，`token` 是上面这次创建给出的复位令牌。
    unsafe { manager.ResetDevice(&unknown, token) }
        .map_err(|error| format!("把显卡交给设备管理器失败：{error}"))?;
    Ok(manager)
}

fn create_hardware_decoder() -> Result<IMFTransform, String> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let mut activates: *mut Option<IMFActivate> = null_mut();
    let mut count = 0u32;
    // SAFETY: 类别与两个类型描述都是常量；`activates` 接收一段由调用方负责归还的数组。
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &mut activates,
            &mut count,
        )
    }
    .map_err(|error| format!("枚举硬件 H.264 解码器失败：{error}"))?;

    if count == 0 || activates.is_null() {
        return Err("这台机器没有硬件 H.264 解码器".to_owned());
    }
    // SAFETY: 枚举结果是一段 `count` 个 `IMFActivate` 的数组；只取第一个，用完整段还给系统。
    let activate = unsafe { (*activates).clone() };
    unsafe { CoTaskMemFree(Some(activates as *const core::ffi::c_void)) };

    let activate = activate.ok_or_else(|| "枚举结果里没有可用的解码器".to_owned())?;
    // SAFETY: 激活对象在本函数内有效，激活出来的解码器由返回值持有。
    unsafe { activate.ActivateObject::<IMFTransform>() }
        .map_err(|error| format!("激活硬件解码器失败：{error}"))
}

fn set_guid(media_type: &IMFMediaType, key: &GUID, value: &GUID) -> Result<(), String> {
    // SAFETY: 两个 GUID 都指向调用方持有的有效值；媒体类型在调用期间有效。
    unsafe { media_type.SetGUID(key as *const GUID, value as *const GUID) }
        .map_err(|error| format!("设置媒体类型属性失败：{error}"))
}

/// 解码器提供的第一个 NV12 输出类型。
fn nv12_output_type(transform: &IMFTransform) -> Result<IMFMediaType, String> {
    for index in 0..64 {
        // SAFETY: 索引越界时接口返回错误，正好用来结束循环。
        let Ok(media_type) = (unsafe { transform.GetOutputAvailableType(0, index) }) else {
            break;
        };
        // SAFETY: 键是标准 GUID。
        let subtype = unsafe { media_type.GetGUID(&MF_MT_SUBTYPE as *const GUID) }
            .map_err(|error| format!("读输出类型的子类型失败：{error}"))?;
        if subtype == MFVideoFormat_NV12 {
            return Ok(media_type);
        }
    }
    Err("解码器没有提供 NV12 输出格式".to_owned())
}

/// 硬件 H.264 解码器。
pub(crate) struct MfBackend {
    transform: IMFTransform,
    /// 解码器自己分配输出样本时为真；否则要我们先给一个空样本。
    provides_samples: bool,
    /// 我们自己分配输出缓冲时的大小（字节）。
    output_buffer_size: u32,
    parameters: ParameterSets,
    /// 新码流必须以带参数集的关键帧开头；重置之后重新变成真。
    need_keyframe: bool,
    /// 关键帧的序列参数集给出的画面尺寸。
    frame_size: Option<(usize, usize)>,
    timestamp: i64,
    /// 设备管理器与显卡设备要活到解码器收摊：解码器内部持有它们的引用。
    _manager: IMFDXGIDeviceManager,
    _device: ID3D11Device,
}

impl MfBackend {
    pub(crate) fn new() -> Result<Self, String> {
        // SAFETY: 在解码线程上第一次调用；COM 初始化失败就当成这一路没有硬解。
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .map_err(|error| format!("COM 初始化失败：{error}"))?;
        startup()?;

        let device = create_device()?;
        let manager = create_device_manager(&device)?;
        let transform = create_hardware_decoder()?;

        // SAFETY: `manager` 在本结构内一直有效；`ulparam` 按接口约定传它的 IUnknown 指针。
        unsafe { transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize) }
            .map_err(|error| format!("给解码器设置显卡设备管理器失败：{error}"))?;

        let input_type =
            unsafe { MFCreateMediaType() }.map_err(|error| format!("建输入类型失败：{error}"))?;
        set_guid(&input_type, &MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        set_guid(&input_type, &MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        // SAFETY: 输入类型在调用期间有效。
        unsafe { transform.SetInputType(0, &input_type, 0) }
            .map_err(|error| format!("设置 H.264 输入类型失败：{error}"))?;

        let output_type = nv12_output_type(&transform)?;
        // SAFETY: 输出类型在调用期间有效。
        unsafe { transform.SetOutputType(0, &output_type, 0) }
            .map_err(|error| format!("设置 NV12 输出类型失败：{error}"))?;

        // SAFETY: 只读一个结构，接口自己填。
        let info = unsafe { transform.GetOutputStreamInfo(0) }
            .map_err(|error| format!("读输出流信息失败：{error}"))?;
        // 标志位在 windows 里是 i32 的新类型，流信息里的 dwFlags 是 u32：换算一次再比。
        let provides_samples =
            info.dwFlags & u32::try_from(MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0).unwrap_or(0) != 0;

        // SAFETY: 开始流式处理之前所有类型都已设好。
        unsafe { transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0) }
            .map_err(|error| format!("通知解码器开始流式处理失败：{error}"))?;

        Ok(Self {
            transform,
            provides_samples,
            output_buffer_size: info.cbSize,
            parameters: ParameterSets::default(),
            need_keyframe: true,
            frame_size: None,
            timestamp: 0,
            _manager: manager,
            _device: device,
        })
    }

    fn output_size(&self) -> Result<(usize, usize), String> {
        if let Some((width, height)) = self.frame_size {
            return Ok((width, height));
        }
        // SAFETY: 只读当前输出类型上的一个属性。
        let media_type = unsafe { self.transform.GetOutputCurrentType(0) }
            .map_err(|error| format!("读当前输出类型失败：{error}"))?;
        let packed = unsafe { media_type.GetUINT64(&MF_MT_FRAME_SIZE as *const GUID) }
            .map_err(|error| format!("读画面尺寸失败：{error}"))?;
        Ok((
            usize::try_from(packed >> 32).unwrap_or(0),
            usize::try_from(packed & 0xFFFF_FFFF).unwrap_or(0),
        ))
    }

    fn feed(&mut self, data: &[u8]) -> Result<(), String> {
        let length =
            u32::try_from(data.len()).map_err(|_| "一帧码流太大，放不进媒体缓冲".to_owned())?;
        // SAFETY: 缓冲按 `length` 申请；锁定后写入同样多的字节，写完解锁并设置长度，
        // 之后才把它挂到样本上交给解码器。
        unsafe {
            let buffer = MFCreateMemoryBuffer(length).map_err(describe)?;
            let mut pointer: *mut u8 = null_mut();
            let mut capacity = 0u32;
            let mut current = 0u32;
            buffer
                .Lock(&mut pointer, Some(&mut capacity), Some(&mut current))
                .map_err(describe)?;
            if usize::try_from(capacity).unwrap_or(0) < data.len() || pointer.is_null() {
                let _ = buffer.Unlock();
                return Err("媒体缓冲比码流小".to_owned());
            }
            std::ptr::copy_nonoverlapping(data.as_ptr(), pointer, data.len());
            buffer.Unlock().map_err(describe)?;
            buffer.SetCurrentLength(length).map_err(describe)?;

            let sample = MFCreateSample().map_err(describe)?;
            sample.AddBuffer(&buffer).map_err(describe)?;
            sample.SetSampleTime(self.timestamp).map_err(describe)?;
            self.timestamp += 33_333;
            self.transform
                .ProcessInput(0, &sample, 0)
                .map_err(|error| format!("喂码流失败：{error}"))?;
        }
        Ok(())
    }

    fn pull(&mut self) -> Result<Decoded, String> {
        // 输出类型变了（码流换了分辨率）时要重新设一次；只重试一次，避免来回抖动。
        for attempt in 0..2 {
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(None),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            if !self.provides_samples {
                // SAFETY: 自己分配一个空样本交给解码器填；大小按它声明的来。
                unsafe {
                    let sample = MFCreateSample().map_err(describe)?;
                    let buffer =
                        MFCreateMemoryBuffer(self.output_buffer_size.max(1)).map_err(describe)?;
                    sample.AddBuffer(&buffer).map_err(describe)?;
                    buffers[0].pSample = ManuallyDrop::new(Some(sample));
                }
            }
            let mut status = 0u32;
            // SAFETY: 数组长度与传入一致；`status` 是调用方提供的输出变量。
            let outcome = unsafe { self.transform.ProcessOutput(0, &mut buffers, &mut status) };
            match outcome {
                Ok(()) => {
                    // `pSample` 由解码器填好；`ManuallyDrop` 的解引用是安全的，克隆出来的样本
                    // 自己持有一份引用，不受 `buffers` 生命周期约束。
                    let sample = (*buffers[0].pSample)
                        .clone()
                        .ok_or_else(|| "解码器没有给出样本".to_owned())?;
                    return Ok(Decoded::Frame(self.read_nv12(&sample)?));
                }
                Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    return Ok(Decoded::Withheld);
                }
                Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE && attempt == 0 => {
                    let output_type = nv12_output_type(&self.transform)?;
                    // SAFETY: 输出类型在调用期间有效。
                    unsafe { self.transform.SetOutputType(0, &output_type, 0) }
                        .map_err(|error| format!("输出类型变化后重设失败：{error}"))?;
                    self.frame_size = None;
                    continue;
                }
                Err(error) => return Err(format!("取解码结果失败：{error}")),
            }
        }
        Err("输出类型反复变化，放弃这一帧".to_owned())
    }

    /// 把样本里的 NV12 画面读成 RGBA。
    fn read_nv12(&self, sample: &IMFSample) -> Result<RawFrame, String> {
        // SAFETY: 样本在调用期间有效；两个分支都在解锁之后才返回。
        let buffer = unsafe { sample.GetBufferByIndex(0) }.map_err(describe)?;
        let (width, height) = self.output_size()?;
        if width == 0 || height == 0 {
            return Err("解码器没有给出画面尺寸".to_owned());
        }

        let (data, stride) = match buffer.cast::<IMF2DBuffer>() {
            Ok(two_d) => {
                let mut scanline0: *mut u8 = null_mut();
                let mut pitch: i32 = 0;
                // SAFETY: 两个输出指针指向本函数里的局部变量；锁定期间只读这段内存，
                // 读完立刻解锁。空指针与负行距都先挡掉，再按长度切片。
                unsafe {
                    two_d.Lock2D(&mut scanline0, &mut pitch).map_err(describe)?;
                    let stride = usize::try_from(pitch).unwrap_or(0);
                    let rows = height + height.div_ceil(2);
                    if scanline0.is_null() || stride == 0 {
                        let _ = two_d.Unlock2D();
                        return Err("解码器给的画面指针或行距不对".to_owned());
                    }
                    let bytes =
                        std::slice::from_raw_parts(scanline0 as *const u8, stride * rows).to_vec();
                    two_d.Unlock2D().map_err(describe)?;
                    (bytes, stride)
                }
            }
            Err(_) => {
                let mut pointer: *mut u8 = null_mut();
                let mut capacity = 0u32;
                let mut current = 0u32;
                // SAFETY: 三个输出指针指向本函数里的局部变量；锁定期间只读这段内存，
                // 读完立刻解锁。空指针先挡掉，再按长度切片。
                unsafe {
                    buffer
                        .Lock(&mut pointer, Some(&mut capacity), Some(&mut current))
                        .map_err(describe)?;
                    if pointer.is_null() {
                        let _ = buffer.Unlock();
                        return Err("解码器给的画面指针是空的".to_owned());
                    }
                    let bytes =
                        std::slice::from_raw_parts(pointer as *const u8, current as usize).to_vec();
                    buffer.Unlock().map_err(describe)?;
                    (bytes, width)
                }
            }
        };

        let rgba = convert::nv12_to_rgba(&data, stride, width, height)
            .ok_or_else(|| "解码出来的 NV12 缓冲比画面小".to_owned())?;
        Ok(RawFrame {
            rgba,
            width: u32::try_from(width).unwrap_or(u32::MAX),
            height: u32::try_from(height).unwrap_or(u32::MAX),
        })
    }
}

impl Backend for MfBackend {
    fn decode(&mut self, data: &[u8]) -> Result<Decoded, String> {
        let annex_b = if convert::looks_like_annex_b(data) {
            data.to_vec()
        } else {
            convert::avc_to_annex_b(data)
                .ok_or_else(|| "码流既不是 Annex B 也不是 4 字节长度前缀的 AVC".to_owned())?
        };

        let unit = AccessUnit::parse(&annex_b);
        self.parameters.update(&unit);
        let payload = if self.need_keyframe {
            // 新码流必须从带参数集的关键帧开始；参数集可能只出现在更早的帧里，
            // `key_access_unit` 会把它们补回到这一帧前面。
            let key = self
                .parameters
                .key_access_unit(&unit)
                .ok_or_else(|| "新码流的第一帧不是带参数集的关键帧".to_owned())?;
            self.frame_size = Some((
                usize::try_from(key.sps.width).unwrap_or(0),
                usize::try_from(key.sps.height).unwrap_or(0),
            ));
            self.need_keyframe = false;
            key.data
        } else {
            annex_b
        };

        self.feed(&payload)?;
        self.pull()
    }

    fn drain(&mut self) -> Vec<Result<RawFrame, String>> {
        let mut frames = Vec::new();
        loop {
            match self.pull() {
                Ok(Decoded::Frame(frame)) => frames.push(Ok(frame)),
                Ok(Decoded::Withheld) => break,
                Err(reason) => {
                    frames.push(Err(reason));
                    break;
                }
            }
        }
        frames
    }

    fn discard(&mut self) {
        // 与 `reset` 的分别就在这里：参数集留着，下一条码流的关键帧还指望着它。
        // 但压着的帧必须扔掉，否则它会在下一次 flush 时顶掉后面那次提交的结果。
        self.need_keyframe = true;
        // SAFETY: 只发一条 flush 消息；解码器对象在本结构内一直有效。
        let _ = unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) };
        debug!("硬解后端已丢弃压着的帧，参数集留着等下一帧关键帧");
    }

    fn reset(&mut self) {
        self.need_keyframe = true;
        self.parameters.clear();
        self.frame_size = None;
        // SAFETY: 只发一条 flush 消息；解码器对象在本结构内一直有效。
        let _ = unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) };
        debug!("硬解后端已重置，等待下一条码流的关键帧");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Vec<u8> {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/h264-idr.annexb"
        );
        std::fs::read(path).unwrap_or_else(|error| panic!("读夹具 {path} 失败：{error}"))
    }

    /// 需要真实显卡与 Media Foundation 硬解；夹具由任务里的 ffmpeg 命令生成。
    #[test]
    #[ignore = "需要真实显卡与硬件 H.264 解码器"]
    fn a_key_frame_decodes_to_rgba() {
        let mut backend = MfBackend::new().expect("这台机器应该有硬件解码器");
        let outcome = backend.decode(&fixture()).expect("关键帧应该喂得进去");
        let Decoded::Frame(frame) = outcome else {
            panic!("关键帧不该被压着");
        };
        assert_eq!((frame.width, frame.height), (320, 240));
        assert_eq!(frame.rgba.len(), 320 * 240 * 4);
        assert!(
            frame
                .rgba
                .chunks_exact(4)
                .any(|pixel| pixel[..3] != [0, 0, 0]),
            "解出来的画面不该全黑"
        );
    }

    /// 长度前缀的 AVC 码流也要能吃。
    #[test]
    #[ignore = "需要真实显卡与硬件 H.264 解码器"]
    fn a_length_prefixed_key_frame_decodes_too() {
        let annex_b = fixture();
        let avc = annex_b_to_avc(&annex_b);
        let mut backend = MfBackend::new().expect("这台机器应该有硬件解码器");
        let Decoded::Frame(frame) = backend.decode(&avc).expect("AVC 码流应该喂得进去")
        else {
            panic!("关键帧不该被压着");
        };
        assert_eq!((frame.width, frame.height), (320, 240));
    }

    /// 测试用：Annex B → 4 字节大端长度前缀。
    fn annex_b_to_avc(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut rest = data;
        while let Some(start) = rest.windows(4).position(|window| window == [0, 0, 0, 1]) {
            let unit_start = start + 4;
            let end = rest[unit_start..]
                .windows(4)
                .position(|window| window == [0, 0, 0, 1])
                .map_or(rest.len(), |offset| unit_start + offset);
            let unit = &rest[unit_start..end];
            out.extend_from_slice(&(unit.len() as u32).to_be_bytes());
            out.extend_from_slice(unit);
            rest = &rest[end..];
        }
        out
    }
}
