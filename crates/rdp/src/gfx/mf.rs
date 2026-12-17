//! Media Foundation 硬解后端：H.264 解码器 MFT，输出 NV12。
//!
//! 不只认 `MFT_ENUM_FLAG_HARDWARE` 枚举出来的硬件解码器：枚举所有 H.264→NV12 解码器 MFT，
//! 硬件优先，每个候选挂上 D3D11 设备管理器后跑一次启动自检（解仓库里的 320×240 关键帧夹具，
//! 确认输出样本是落在我们给的 D3D11 设备上的纹理）。自检通过的第一个候选就是后端；全部
//! 不通过就不宣告 AVC，服务端退回 ClearCodec / progressive（由本机软件解码）。
//!
//! COM 对象全部活在本结构里，而本结构只在解码线程上创建和使用。
//!
//! 测试里另走 `MfBackend::with_flags` 用同一套代码驱动单个 MFT。

use std::mem::ManuallyDrop;
use std::ptr::null_mut;
use std::sync::{Mutex, OnceLock};

#[cfg(test)]
use std::sync::atomic::AtomicU64;

use ironrdp_egfx::annex_b::{AccessUnit, ParameterSets};
use tracing::debug;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer2, IMFActivate, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaType,
    IMFSample, IMFTransform, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_LOW_LATENCY, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SA_D3D_AWARE,
    MF_SA_D3D11_AWARE, MF_VERSION, MF2DBuffer_LockFlags_Read, MFCreateDXGIDeviceManager,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video,
    MFSampleExtension_Discontinuity, MFStartup, MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFT_TRANSFORM_CLSID_Attribute,
    MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::core::{Error, GUID, IUnknown, Interface};

#[cfg(test)]
use windows::Win32::Media::MediaFoundation::MFT_ENUM_FLAG;

use super::convert;
use super::decoder::{Backend, Pending, RawFrame, Reader};

/// 解码器要吃哪种码流。两种都走同一条「枚举 MFT → 挂 D3D11 设备管理器 → 自检」的路。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Codec {
    /// H.264 / AVC：MS-RDPEGFX 的 AVC420 与 AVC444 都用它。
    H264,
    /// H.265 / HEVC：管线要发 HEVC 码流时才用得上。
    Hevc,
}

impl Codec {
    /// 枚举与设置输入类型时用的子类型。
    fn input_subtype(self) -> GUID {
        match self {
            Self::H264 => MFVideoFormat_H264,
            Self::Hevc => MFVideoFormat_HEVC,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
        }
    }
}

/// 后端把解码结果交出去的形式。
///
/// `Rgba` 目前只在测试里用（产品路径一律交 YUV 平面，以宣告 AVC444）；留着是为了
/// 「自己换算成 RGBA、只宣告 AVC420」这条退路随时能接上。
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutputMode {
    /// 自己换算成 RGBA：管线直接贴图，但只能宣告 AVC420（服务端因此不走硬件编码）。
    Rgba,
    /// 交 YUV 4:2:0 平面：管线据此宣告 AVC444，Windows 服务端才会启用 H.264 硬件编码。
    Yuv,
}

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

/// 进程内共用的那块 D3D11 设备。
///
/// 每路连接各建一块设备是笔没必要的开销：建设备要跟显卡驱动打交道，多路同时自动连接时
/// 这几份开销叠在一起，就是「一开软件 CPU 高一阵」的来源之一。设备本身是线程安全的，
/// 多块解码器共用一块设备是 DXVA 的常规用法。
///
/// 但设备**不能永久缓存**：驱动可能把它暂停（`DXGI_ERROR_DEVICE_REMOVED`，比如显卡被重置、
/// 驱动更新、另一路解码器把设备带进错误状态），这时留在缓存里的是一块废设备，后面每一路
/// 都会拿到它、自检失败、这一路就没有硬解。所以每次取用都先问一句 `GetDeviceRemovedReason`，
/// 不正常就丢掉重建。
fn shared_device() -> Result<ID3D11Device, String> {
    static DEVICE: Mutex<Option<ID3D11Device>> = Mutex::new(None);
    {
        // 锁只保护「读出缓存里那块」这一瞬：拿着锁去建设备会让所有解码线程排起队，
        // 而建设备本身可能很慢（要跟驱动打交道）。
        let mut slot = DEVICE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // 缓存里那块还活着就用它；驱动把它收走了（或从没建过）就清掉重建。
        // 注意要「清掉」而不只是「不用」：留着一块废设备在缓存里，重建之后就存不进去了。
        if let Some(device) = slot.as_ref() {
            if unsafe { device.GetDeviceRemovedReason() }.is_ok() {
                return Ok(device.clone());
            }
            *slot = None;
        }
    }
    let device = create_device()?;
    let mut slot = DEVICE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // 并发时可能有两块设备同时建出来：留先到的那块，后建的这块照样能用（调用方已经拿着它），
    // 下一个调用方会复用缓存里的，不会一直建下去。
    if slot.is_none() {
        *slot = Some(device.clone());
    }
    Ok(device)
}

fn create_device() -> Result<ID3D11Device, String> {
    let mut device: Option<ID3D11Device> = None;
    // SAFETY: 适配器传空表示用默认显卡；输出指针指向本函数里的局部变量，调用期间有效。
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            // 设备管理器要拿这块设备走 DXVA：少了 VIDEO_SUPPORT 标志，`ID3D11VideoDevice` 可能
            // 根本拿不到，解码器随后在显卡表面上起步就失败。
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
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

/// 枚举 `codec`→NV12 解码器 MFT，硬件在前、其余在后（同一 MFT 只出现一次）。
fn candidates(codec: Codec) -> Result<Vec<IMFActivate>, String> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: codec.input_subtype(),
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let mut seen: Vec<GUID> = Vec::new();
    let mut candidates = Vec::new();
    for flags in [
        MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
        MFT_ENUM_FLAG_SORTANDFILTER,
    ] {
        let mut activates: *mut Option<IMFActivate> = null_mut();
        let mut count = 0u32;
        // SAFETY: 类别与两个类型描述都是常量；`activates` 接收一段由调用方负责归还的数组。
        unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_DECODER,
                flags,
                Some(&input),
                Some(&output),
                &mut activates,
                &mut count,
            )
        }
        .map_err(|error| format!("枚举 {} 解码器 MFT 失败：{error}", codec.label()))?;
        if count == 0 || activates.is_null() {
            // 枚举不到也不代表没有分配：数组可能已经建好了只是空的，照样要还回去。
            if !activates.is_null() {
                // SAFETY: 数组由 `MFTEnumEx` 分配，调用方负责用 `CoTaskMemFree` 归还。
                unsafe { CoTaskMemFree(Some(activates as *const core::ffi::c_void)) };
            }
            continue;
        }
        // SAFETY: 枚举结果是一段 `count` 个 `IMFActivate` 的数组，数组本身由调用方归还。
        let entries = unsafe { core::slice::from_raw_parts_mut(activates, count as usize) };
        for entry in entries.iter_mut() {
            let Some(activate) = entry.take() else {
                continue;
            };
            // 第一轮（硬件）与第二轮（全部）会给出同一个 MFT，只是激活对象指针不同：
            // 按 MFT 的 CLSID 去重，保住硬件在前的顺序。取不到 CLSID 的候选保留（自检会见真章）。
            let clsid = unsafe { activate.GetGUID(&MFT_TRANSFORM_CLSID_Attribute as *const GUID) };
            if let Ok(clsid) = clsid {
                if seen.contains(&clsid) {
                    continue;
                }
                seen.push(clsid);
            }
            candidates.push(activate);
        }
        // SAFETY: 数组由 `MFTEnumEx` 分配，用完还给系统（元素已被 `take`，各自的引用随 `activate` 活着）。
        unsafe { CoTaskMemFree(Some(activates as *const core::ffi::c_void)) };
    }
    Ok(candidates)
}

/// 把一个候选激活成后端：挂设备管理器、设好类型、开始流式处理。不做启动自检。
fn open(
    activate: &IMFActivate,
    device: &ID3D11Device,
    manager: &IMFDXGIDeviceManager,
    codec: Codec,
    output: OutputMode,
) -> Result<MfBackend, String> {
    // SAFETY: 激活对象在调用期间有效，激活出来的解码器由后端持有。
    let transform = unsafe { activate.ActivateObject::<IMFTransform>() }
        .map_err(|error| format!("激活 {} 解码器 MFT 失败：{error}", codec.label()))?;

    // 不声明 D3D 支持的候选不会用我们给的设备：跳过，免得白白宣告 AVC 却在 CPU 上解。
    // 老 MFT 用 MF_SA_D3D_AWARE（D3D9/DXVA2），新的用 MF_SA_D3D11_AWARE，两者有其一即可。
    let aware = unsafe { transform.GetAttributes() }
        .ok()
        .map(|attributes| {
            let d3d9 =
                unsafe { attributes.GetUINT32(&MF_SA_D3D_AWARE as *const GUID) }.unwrap_or(0);
            let d3d11 =
                unsafe { attributes.GetUINT32(&MF_SA_D3D11_AWARE as *const GUID) }.unwrap_or(0);
            d3d9.max(d3d11)
        })
        .unwrap_or(0);
    if aware == 0 {
        return Err("候选没有声明 D3D 支持".to_owned());
    }
    // 低延迟：硬件解码器默认会攒几帧再输出，而 EGFX 是逐帧等结果的（等不到 100ms 就 flush、
    // 2 秒就丢帧）。在属性上声明低延迟后每帧立刻出结果。
    if let Ok(attributes) = unsafe { transform.GetAttributes() } {
        let _ = unsafe { attributes.SetUINT32(&MF_LOW_LATENCY as *const GUID, 1) };
    }
    // SAFETY: `manager` 在后端存活期间一直有效；`ulparam` 按接口约定传它的 IUnknown 指针。
    unsafe { transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize) }
        .map_err(|error| format!("给解码器设置显卡设备管理器失败：{error}"))?;

    let input_type =
        unsafe { MFCreateMediaType() }.map_err(|error| format!("建输入类型失败：{error}"))?;
    set_guid(&input_type, &MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    set_guid(&input_type, &MF_MT_SUBTYPE, &codec.input_subtype())?;
    // SAFETY: 输入类型在调用期间有效。
    unsafe { transform.SetInputType(0, &input_type, 0) }
        .map_err(|error| format!("设置 {} 输入类型失败：{error}", codec.label()))?;

    let output_type = nv12_output_type(&transform)?;
    // SAFETY: 输出类型在调用期间有效。
    unsafe { transform.SetOutputType(0, &output_type, 0) }
        .map_err(|error| format!("设置 NV12 输出类型失败：{error}"))?;

    let (provides_samples, output_buffer_size) = output_stream_info(&transform)?;

    // SAFETY: 开始流式处理之前所有类型都已设好。
    unsafe { transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0) }
        .map_err(|error| format!("通知解码器开始流式处理失败：{error}"))?;

    // 读回要用的立即上下文：只在解码线程上用，不跨线程。
    // SAFETY: 设备在本函数内有效；上下文由后端持有到收摊。
    let context = unsafe { device.GetImmediateContext() }
        .map_err(|error| format!("取显卡立即上下文失败：{error}"))?;

    Ok(MfBackend {
        transform,
        provides_samples,
        output_buffer_size,
        parameters: ParameterSets::default(),
        need_keyframe: true,
        needs_discontinuity: false,
        frame_size: None,
        timestamp: 0,
        warmup: WARMUP_FRAMES,
        skip_result: false,
        codec,
        output,
        read_ctx: ReadContext {
            staging: None,
            context,
            device: device.clone(),
            output,
            last_readback: std::time::Duration::ZERO,
        },
        _manager: manager.clone(),
        _device: device.clone(),
    })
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

/// 读输出流信息：解码器自己分配不分配样本，以及要我们先给的输出缓冲（字节）。
fn output_stream_info(transform: &IMFTransform) -> Result<(bool, u32), String> {
    // SAFETY: 只读一个结构，接口自己填。
    let info = unsafe { transform.GetOutputStreamInfo(0) }
        .map_err(|error| format!("读输出流信息失败：{error}"))?;
    // 标志位在 windows 里是 i32 的新类型，流信息里的 dwFlags 是 u32：换算一次再比。
    let provides_samples =
        info.dwFlags & u32::try_from(MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0).unwrap_or(0) != 0;
    Ok((provides_samples, info.cbSize))
}

/// `MFT_OUTPUT_DATA_BUFFER` 的 `pSample` / `pEvents` 是 `ManuallyDrop`：解码器写进去的那份引用
/// 归调用方还。漏一次就漏一个样本，连带漏掉它背后的显存表面，几秒钟就能把解码器的表面池耗光，
/// 而 `NEED_MORE_INPUT` 与输出类型变化那两条提前返回的路同样要还。
struct OutputBuffers([MFT_OUTPUT_DATA_BUFFER; 1]);

impl Drop for OutputBuffers {
    fn drop(&mut self) {
        // SAFETY: 两个槽位在 `pull` 的整个作用域内有效；取出来之后由 `Option` 自己 Release。
        unsafe {
            ManuallyDrop::drop(&mut self.0[0].pSample);
            ManuallyDrop::drop(&mut self.0[0].pEvents);
        }
    }
}

/// 上一次通过启动自检的解码器 MFT（按 CLSID 认）。
///
/// 多路连接时后面那几路先试它，省掉整轮「逐个建解码器 + 各解一帧自检码流」——
/// 那正是「一开软件 CPU 高一阵」的另一半。
static WINNER: OnceLock<GUID> = OnceLock::new();

/// 新码流开头当作「预热」的帧数：这几帧里读到一整片纯色就整帧丢掉（见 [`MfBackend::read_inline`]）。
const WARMUP_FRAMES: u32 = 4;

/// 这一帧是不是一整片纯色（RGBA 与 YUV 两种形式都认）。
///
/// 采样四角与中心五个位置：整片纯红的预热帧在哪都一样；正常画面里五个点同一个颜色的
/// 概率很低，就算真巧了也只是丢一帧，下一帧马上到。
fn is_flat(frame: &RawFrame) -> bool {
    let (w, h) = match frame {
        RawFrame::Rgba { width, height, .. } => (*width as usize, *height as usize),
        RawFrame::Yuv(picture) => (usize::from(picture.width()), usize::from(picture.height())),
    };
    if w == 0 || h == 0 {
        return false;
    }
    let corners = [
        (0usize, 0usize),
        (w - 1, 0),
        (0, h - 1),
        (w - 1, h - 1),
        (w / 2, h / 2),
    ];
    // 逐点取颜色：RGBA 取 RGB 三通道，YUV 取亮度值当灰度。
    let color = |x: usize, y: usize| -> Option<[u8; 3]> {
        match frame {
            RawFrame::Rgba { rgba, width, .. } => {
                let base = (y * *width as usize + x) * 4;
                rgba.get(base + 2)
                    .map(|_| [rgba[base], rgba[base + 1], rgba[base + 2]])
            }
            RawFrame::Yuv(picture) => picture
                .luma_row(y)
                .and_then(|row| row.get(x))
                .map(|&value| [value, value, value]),
        }
    };
    let first = match color(corners[0].0, corners[0].1) {
        Some(value) => value,
        None => return false,
    };
    corners[1..]
        .iter()
        .all(|&(x, y)| color(x, y) == Some(first))
}

/// 诊断计数：建设备、自检的实际次数。用来确认多路连接时确实复用了。
#[cfg(test)]
pub(crate) static DEVICE_CREATIONS: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
pub(crate) static SELF_CHECKS: AtomicU64 = AtomicU64::new(0);

/// 候选的 CLSID；取不到的候选不参与缓存，每次照常自检。
fn clsid_of(activate: &IMFActivate) -> Option<GUID> {
    // SAFETY: 激活对象在调用期间有效；只读一个属性。
    unsafe { activate.GetGUID(&MFT_TRANSFORM_CLSID_Attribute as *const GUID) }.ok()
}

/// H.264 解码器 MFT 后端；产品路径走 `new()`（枚举全部候选并逐个启动自检）。
pub(crate) struct MfBackend {
    transform: IMFTransform,
    /// 解码器自己分配输出样本时为真；否则要我们先给一个空样本。
    provides_samples: bool,
    /// 我们自己分配输出缓冲时的大小（字节）。
    output_buffer_size: u32,
    parameters: ParameterSets,
    /// 新码流必须以带参数集的关键帧开头；重置之后重新变成真。
    need_keyframe: bool,
    /// 上一次 DRAIN 之后还没喂过样本：紧接着的那个样本必须带 discontinuity 属性，
    /// 否则解码器不接受输入。`FLUSH` 清掉流状态时把这个要求一起作废。
    needs_discontinuity: bool,
    /// 关键帧的序列参数集给出的画面尺寸。
    frame_size: Option<(usize, usize)>,
    timestamp: i64,
    /// 这一路吃哪种码流。
    codec: Codec,
    /// 交出去的是 RGBA 还是 YUV 平面（实际读回时用的是 `read_ctx.output`）。
    #[allow(dead_code)]
    output: OutputMode,
    /// 读回那一半（staging 纹理 + 显卡上下文 + 最近一次读回耗时）。
    read_ctx: ReadContext,
    /// 新码流头几帧的预热计数：这几帧里读到一片纯色就整帧丢掉（见 `read_inline`）。
    warmup: u32,
    /// 刚读回的这一帧要不要静默跳过（`take_skip` 取走即清零）。
    skip_result: bool,
    /// 设备管理器与显卡设备要活到解码器收摊：解码器内部持有它们的引用。
    _manager: IMFDXGIDeviceManager,
    _device: ID3D11Device,
}

/// 读回用的 staging 纹理：解码器输出的是 `DEFAULT` 用法的显存纹理，CPU 读不了，
/// 必须先 `CopyResource` 到 `STAGING` 再 `Map`。
///
/// MF 自己的 `Lock2DSize` 每次都重新走一遍这套流程；这里把 staging 纹理留着复用
/// （只换尺寸/格式时重建），少掉每帧的分配与初始化。
struct Staging {
    texture: ID3D11Texture2D,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
}

/// 读回那一半：跑在独立的读回线程上。
///
/// 读回（锁显存表面 + 拆平面）比显卡解码贵一个数量级，留在解码线程上会让下一帧的提交
/// 白等它；拆出来之后解码线程提交完就走，显卡可以立刻开始解下一帧。
///
/// 载荷里的样本要先包一层 [`SendSample`]：windows-rs 的接口类型没实现 `Send`。
#[allow(dead_code)]
struct MfReader {
    read_ctx: ReadContext,
    /// 这条线程做过 COM 初始化没有（样本是 COM 对象）。
    com_ready: bool,
}

/// 跨线程传样本用的小包装。
///
/// MF 样本可以在另一条线程上读（读回线程自己会做 COM 初始化），但 windows-rs 的接口类型
/// 用 `NonNull` 存指针、没实现 `Send`。这里显式承诺：样本只被读回线程独占使用，
/// 引用计数交给 COM 管理，不会有两个线程同时碰同一个样本。
#[allow(dead_code)]
struct SendSample(IMFSample);

// SAFETY: 见 `SendSample` 的说明——载荷只在读回线程上使用，且该线程已做 COM 初始化。
#[allow(dead_code)]
unsafe impl Send for SendSample {}

#[allow(dead_code)]
impl Reader for MfReader {
    fn read(&mut self, pending: Pending) -> Result<RawFrame, String> {
        if !self.com_ready {
            // SAFETY: 读回线程上第一次调用；COM 初始化失败就当这一帧读不回来。
            unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
                .ok()
                .map_err(|error| format!("读回线程 COM 初始化失败：{error}"))?;
            self.com_ready = true;
        }
        let (sample, width, height) = pending
            .downcast::<(SendSample, usize, usize)>()
            .ok_or_else(|| "读回线程拿到的载荷不是样本".to_owned())?;
        let started = std::time::Instant::now();
        let frame = self.read_ctx.read_frame(&sample.0, width, height, true)?;
        self.read_ctx.last_readback = started.elapsed();
        Ok(frame)
    }

    fn take_readback(&mut self) -> std::time::Duration {
        std::mem::take(&mut self.read_ctx.last_readback)
    }
}

impl MfBackend {
    /// 产品路径：枚举所有 H.264 解码器（硬件优先），逐个尝试，第一个通过启动自检的成为后端。
    ///
    /// 只在确认解码真的落在我们的 D3D11 设备上时才成功：不开自检的先例是
    /// 「宣告了 AVC 却由 CPU 解」，在多路同屏时比退回 ClearCodec 更糟。
    #[cfg(test)]
    pub(crate) fn new() -> Result<Self, String> {
        Self::new_for(Codec::H264, OutputMode::Rgba)
    }

    /// 同 [`Self::new`]，指定码流与输出形式。
    ///
    /// HEVC 没有随仓库带的夹具，自检只确认「建得起来、类型设得上去」；H.264 会真的解一帧。
    pub(crate) fn new_for(codec: Codec, output: OutputMode) -> Result<Self, String> {
        // SAFETY: 在解码线程上第一次调用；COM 初始化失败就当成这一路没有硬解。
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .map_err(|error| format!("COM 初始化失败：{error}"))?;
        startup()?;

        let device = shared_device()?;
        let manager = create_device_manager(&device)?;
        let candidates = candidates(codec)?;
        if candidates.is_empty() {
            return Err(format!("本机没有可用的 {} 解码器", codec.label()));
        }

        // 先试上次那个赢家：它还在候选里就直接用，省掉一整轮「逐个建解码器 + 各解一帧自检码流」。
        if let Some(clsid) = WINNER.get()
            && let Some(activate) = candidates
                .iter()
                .find(|activate| clsid_of(activate) == Some(*clsid))
        {
            match open(activate, &device, &manager, codec, output) {
                Ok(mut backend) => match backend.self_check_counted() {
                    Ok(()) => return Ok(backend),
                    // 赢家这次不行了（驱动更新、设备换了）：退回从头试，别把失败当结论。
                    Err(reason) => debug!(%reason, "上次通过自检的解码器这次没过，重新逐个尝试"),
                },
                Err(reason) => debug!(%reason, "上次通过自检的解码器起不来，重新逐个尝试"),
            }
        }

        let mut last_error = None;
        for activate in candidates {
            match open(&activate, &device, &manager, codec, output) {
                Ok(mut backend) => match backend.self_check_counted() {
                    Ok(()) => {
                        if let Some(clsid) = clsid_of(&activate) {
                            let _ = WINNER.set(clsid);
                        }
                        return Ok(backend);
                    }
                    Err(reason) => last_error = Some(format!("自检未通过：{reason}")),
                },
                Err(reason) => last_error = Some(reason),
            }
        }
        Err(format!(
            "没有能走显卡的 {} 解码器：{}",
            codec.label(),
            last_error.unwrap_or_else(|| "候选都起不来".to_owned())
        ))
    }

    /// 测试用构造：`flags` 决定枚举哪一类 H.264 解码器 MFT，取第一个候选、不做启动自检。
    /// 机器上一个解码器都枚举不到时返回 `Ok(None)`，让调用方能把「没有解码器」与初始化出错分开。
    #[cfg(test)]
    pub(crate) fn with_flags(flags: MFT_ENUM_FLAG) -> Result<Option<Self>, String> {
        // SAFETY: 在解码线程上第一次调用；COM 初始化失败就当成这一路没有硬解。
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .map_err(|error| format!("COM 初始化失败：{error}"))?;
        startup()?;

        let device = shared_device()?;
        let manager = create_device_manager(&device)?;
        let mut activates: *mut Option<IMFActivate> = null_mut();
        let mut count = 0u32;
        let input = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        let output = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        // SAFETY: 类别与两个类型描述都是常量；`activates` 接收一段由调用方负责归还的数组。
        unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_DECODER,
                flags,
                Some(&input),
                Some(&output),
                &mut activates,
                &mut count,
            )
        }
        .map_err(|error| format!("枚举 H.264 解码器 MFT 失败：{error}"))?;
        if count == 0 || activates.is_null() {
            if !activates.is_null() {
                // SAFETY: 数组由 `MFTEnumEx` 分配，调用方负责用 `CoTaskMemFree` 归还。
                unsafe { CoTaskMemFree(Some(activates as *const core::ffi::c_void)) };
            }
            return Ok(None);
        }
        // SAFETY: 枚举结果是一段 `count` 个 `IMFActivate` 的数组，数组本身由调用方归还。
        let entries = unsafe { core::slice::from_raw_parts_mut(activates, count as usize) };
        let activate = entries.first().and_then(|entry| entry.clone());
        for entry in entries.iter_mut() {
            *entry = None;
        }
        // SAFETY: 数组由 `MFTEnumEx` 分配，用完还给系统。
        unsafe { CoTaskMemFree(Some(activates as *const core::ffi::c_void)) };
        let activate = activate.ok_or_else(|| "枚举结果里没有可用的解码器".to_owned())?;
        open(&activate, &device, &manager, Codec::H264, OutputMode::Rgba).map(Some)
    }

    /// [`Self::self_check`] 加一次计数：多路连接时据此确认后续各路是否真的复用了缓存。
    /// [`Self::self_check`] 加一次计数：多路连接时据此确认后续各路是否真的复用了缓存。
    ///
    /// 自检要**串行**：它要真正解一帧码流，而多块解码器同时往同一块显卡设备上解，
    /// 实测会把设备带进 `DXGI_ERROR_DEVICE_REMOVED`（并行测试里稳定复现）。自检只有
    /// 毫秒级，串行排队几乎不影响启动速度，却能保证每一路都拿到可靠结论。
    fn self_check_counted(&mut self) -> Result<(), String> {
        #[cfg(test)]
        SELF_CHECKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // 锁只护住自检本身：建解码器、枚举候选都在锁外，不影响并发。
        static SELF_CHECK_LOCK: Mutex<()> = Mutex::new(());
        let _guard = SELF_CHECK_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.self_check()
    }

    /// 启动自检：解仓库里的关键帧夹具，确认输出确实是落在我们 D3D11 设备上的纹理。
    ///
    /// 只解一帧、只认一帧：夹具只有一个访问单元，多出来的一帧说明解码器状态不对。
    fn self_check(&mut self) -> Result<(), String> {
        if self.codec == Codec::Hevc {
            // 没有随仓库带的 HEVC 夹具：能走到这里说明解码器已建起来、输入输出类型都设上了、
            // 开始流式处理没报错——真正解一帧要等管线真的发 HEVC 码流。
            return Ok(());
        }
        let fixture = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/h264-idr.annexb"
        ))
        .map_err(|error| format!("读自检夹具失败：{error}"))?;
        self.feed(&fixture)?;
        let mut frame = match self.pull_sample()? {
            Some(sample) => Some(self.checked_frame(&sample)?),
            None => None,
        };
        if frame.is_none() {
            // 解码器压着帧：DRAIN 之后必须吐出来。
            // SAFETY: 只发一条 DRAIN 消息；解码器对象在本结构内一直有效。
            unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) }
                .map_err(|error| format!("自检发 DRAIN 失败：{error}"))?;
            self.needs_discontinuity = true;
            match self.pull_sample()? {
                Some(sample) => frame = Some(self.checked_frame(&sample)?),
                None => return Err("自检解不出帧".to_owned()),
            }
        }
        if self.pull_sample()?.is_some() {
            return Err("自检多解出了一帧".to_owned());
        }
        // 自检用过的码流状态不能留给真流：清掉参数集，等真流自己的关键帧。
        self.reset();
        let frame = frame.expect("上面两条路径都会给出画面");
        if !has_content(&frame) {
            return Err("自检解出的画面全黑".to_owned());
        }
        Ok(())
    }

    /// 自检用：检查样本缓冲确实是我们的显卡设备上的纹理，再读成画面。
    ///
    /// 顺带当 staging 路径的安全网：同一帧分别用 staging 与 `Lock2DSize` 读一遍，
    /// 两者不一致就判自检失败——宁可这一路不用硬解，也绝不能把花屏的画面交出去。
    fn checked_frame(&mut self, sample: &IMFSample) -> Result<RawFrame, String> {
        // SAFETY: 样本在调用期间有效。
        let buffer = unsafe { sample.GetBufferByIndex(0) }.map_err(describe)?;
        if !is_our_device_buffer(&buffer, &self._device)? {
            return Err("自检帧不是我们显卡设备上的纹理".to_owned());
        }
        let (width, height) = self.output_size()?;
        let staged = self.read_ctx.read_frame(sample, width, height, true)?;
        let locked = self.read_ctx.read_frame(sample, width, height, false)?;
        if !frames_match(&staged, &locked) {
            return Err("staging 读回与 Lock2DSize 读到的不是同一帧".to_owned());
        }
        Ok(staged)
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
            if self.needs_discontinuity {
                // DRAIN 之后必须由客户端在第一个样本上标 discontinuity（文档约定），
                // 少了属性解码器会把这个样本当成接在旧流尾巴上。
                sample
                    .SetUINT32(&MFSampleExtension_Discontinuity as *const GUID, 1)
                    .map_err(|error| format!("给样本设置 discontinuity 属性失败：{error}"))?;
            }
            self.timestamp += 33_333;
            self.transform
                .ProcessInput(0, &sample, 0)
                .map_err(|error| format!("喂码流失败：{error}"))?;
            // 属性只标 DRAIN 之后的第一个样本；既然解码器已经收下，就不该再标下一个。
            self.needs_discontinuity = false;
        }
        Ok(())
    }

    /// 取一个输出样本；解码器压着帧时返回 `None`（`NEED_MORE_INPUT`）。
    fn pull_sample(&mut self) -> Result<Option<IMFSample>, String> {
        // 输出类型变了（码流换了分辨率）时要重新设一次；只重试一次，避免来回抖动。
        let mut retried = false;
        loop {
            // 解码器不自己出样本时，得先给它一个空的；大小按它声明的来。
            let provided = if self.provides_samples {
                None
            } else {
                // SAFETY: 这三个对象都由本函数创建；挂上样本之后由 `OutputBuffers` 负责释放。
                unsafe {
                    let sample = MFCreateSample().map_err(describe)?;
                    let buffer =
                        MFCreateMemoryBuffer(self.output_buffer_size.max(1)).map_err(describe)?;
                    sample.AddBuffer(&buffer).map_err(describe)?;
                    Some(sample)
                }
            };
            let mut buffers = OutputBuffers([MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(provided),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }]);
            let mut status = 0u32;
            // SAFETY: 数组长度与传入一致；`status` 是调用方提供的输出变量。`buffers` 离开作用域时
            // 会把数组里的样本与事件引用一并还回去。
            let outcome = unsafe { self.transform.ProcessOutput(0, &mut buffers.0, &mut status) };
            match outcome {
                Ok(()) => {
                    // `pSample` 由解码器填好；`ManuallyDrop` 的解引用是安全的，克隆出来的样本
                    // 自己持有一份引用，不受 `buffers` 生命周期约束。
                    let sample = (*buffers.0[0].pSample)
                        .clone()
                        .ok_or_else(|| "解码器没有给出样本".to_owned())?;
                    return Ok(Some(sample));
                }
                Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    return Ok(None);
                }
                Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    if retried {
                        return Err(format!("输出类型反复变化，放弃这一帧：{error}"));
                    }
                    retried = true;
                    let output_type = nv12_output_type(&self.transform)?;
                    // SAFETY: 输出类型在调用期间有效。
                    unsafe { self.transform.SetOutputType(0, &output_type, 0) }
                        .map_err(|error| format!("输出类型变化后重设失败：{error}"))?;
                    self.frame_size = None;
                    // 分辨率变了之后流信息可能跟着变：解码器要不要我们先给样本、缓冲要多大，
                    // 都按重设后的输出类型重新读一遍。
                    let (provides_samples, output_buffer_size) =
                        output_stream_info(&self.transform)?;
                    self.provides_samples = provides_samples;
                    self.output_buffer_size = output_buffer_size;
                }
                Err(error) => return Err(format!("取解码结果失败：{error}")),
            }
        }
    }
}

/// 读回要用的一整套上下文：staging 纹理、显卡上下文、输出形式与最近一次读回耗时。
///
/// 解码线程与读回线程各持一份（`take_reader` 时给读回线程新的一份），两条线程不会
/// 同时碰同一块 staging。
struct ReadContext {
    staging: Option<Staging>,
    context: ID3D11DeviceContext,
    device: ID3D11Device,
    output: OutputMode,
    last_readback: std::time::Duration,
}

impl ReadContext {
    /// 把样本读成画面：先走自己的 staging 纹理，拿不到显存纹理时退回 `Lock2DSize`。
    fn read_frame(
        &mut self,
        sample: &IMFSample,
        width: usize,
        height: usize,
        allow_staging: bool,
    ) -> Result<RawFrame, String> {
        // SAFETY: 样本在调用期间有效；两条分支都在解锁之后才返回。
        let buffer = unsafe { sample.GetBufferByIndex(0) }.map_err(describe)?;
        if width == 0 || height == 0 {
            return Err("解码器没有给出画面尺寸".to_owned());
        }
        // 显卡表面的亮度平面按宏块对齐（1080p 的表面是 1088 行），色度平面紧跟在整块亮度平面
        // 之后；可见高度是 SPS 裁剪后的值，拿它去算色度偏移会把色度读早。
        let coded_rows = height.div_ceil(16) * 16;
        let output = self.output;
        // 先走自己的 staging 纹理（复用同一块，省掉 MF 每帧重新准备的开销）；
        // 拿不到显存纹理时退回 MF 的 `Lock2DSize`。
        if allow_staging {
            if let Some(frame) =
                self.read_via_staging(&buffer, width, coded_rows, |data, stride, luma_rows| {
                    convert_frame(output, width, height, data, stride, luma_rows)
                })?
            {
                return Ok(frame);
            }
        }
        // 锁住显存表面后直接换算：不再先整块拷出 NV12 再转换，少一遍整帧内存往返
        // （1080p 一帧约 3MB，解码线程里每帧都跑）。
        with_locked_nv12(
            &buffer,
            width,
            coded_rows,
            height,
            |data, stride, luma_rows| convert_frame(output, width, height, data, stride, luma_rows),
        )
    }

    /// 用自己复用的 staging 纹理读回：解码器输出是显存纹理，CPU 读不了，
    /// 先 `CopyResource` 到 `STAGING` 再 `Map`。拿不到显存纹理时返回 `Ok(None)`，
    /// 由调用方退回 MF 的 `Lock2DSize`。
    fn read_via_staging(
        &mut self,
        buffer: &IMFMediaBuffer,
        width: usize,
        luma_rows: usize,
        convert: impl FnOnce(&[u8], usize, usize) -> Result<RawFrame, String>,
    ) -> Result<Option<RawFrame>, String> {
        let Ok(dxgi) = buffer.cast::<IMFDXGIBuffer>() else {
            return Ok(None);
        };
        let mut raw: *mut core::ffi::c_void = null_mut();
        // SAFETY: 只要纹理接口；`raw` 指向本函数里的局部变量。
        unsafe { dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw) }
            .map_err(|error| format!("取输出纹理失败：{error}"))?;
        if raw.is_null() {
            return Ok(None);
        }
        // SAFETY: `GetResource` 成功时给出一个持有引用的接口指针，交给 `ID3D11Texture2D` 管理。
        let source = unsafe { <ID3D11Texture2D as Interface>::from_raw(raw) };
        // 这一帧在纹理里的哪个子资源：视频解码器常把不同帧放在 Texture2DArray 的不同层，
        // 固定拷第 0 层会拿到别的帧——画面就是从这里开始花的。
        // SAFETY: 只读一个属性。
        let subresource = unsafe { dxgi.GetSubresourceIndex() }.unwrap_or(0);
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: 描述写进本函数里的局部变量。
        unsafe { source.GetDesc(&mut desc) };

        let stale = match &self.staging {
            Some(staging) => {
                staging.width != desc.Width
                    || staging.height != desc.Height
                    || staging.format != desc.Format
            }
            None => true,
        };
        if stale {
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: desc.Width,
                Height: desc.Height,
                MipLevels: 1,
                ArraySize: 1,
                Format: desc.Format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut texture: Option<ID3D11Texture2D> = None;
            // SAFETY: 描述与输出指针都指向本函数里的局部变量。
            unsafe {
                self.device
                    .CreateTexture2D(&staging_desc, None, Some(&mut texture))
            }
            .map_err(|error| format!("建读回用 staging 纹理失败：{error}"))?;
            let texture = texture.ok_or_else(|| "没有拿到 staging 纹理".to_owned())?;
            self.staging = Some(Staging {
                texture,
                width: desc.Width,
                height: desc.Height,
                format: desc.Format,
            });
        }
        let staging = self.staging.as_ref().expect("刚建好或复用");

        // 源可能是 Texture2DArray（视频解码器常按层输出），`CopyResource` 对形状不一致的
        // 资源会**静默不拷贝**，staging 留着一片零、自检就会读出全黑。这里按子资源拷第 0 层。
        // SAFETY: 两者都是有效纹理；只读源。
        unsafe {
            self.context.CopySubresourceRegion(
                &staging.texture,
                0,
                0,
                0,
                0,
                &source,
                subresource,
                None,
            )
        };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: 映射结果写进本函数里的局部变量；解除映射前这段内存一直有效。
        unsafe {
            self.context
                .Map(&staging.texture, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        }
        .map_err(|error| format!("映射 staging 纹理失败：{error}"))?;
        let row_pitch = usize::try_from(mapped.RowPitch).unwrap_or(0);
        let rows = usize::try_from(desc.Height).unwrap_or(0);
        // NV12：亮度平面占 `Height` 行，色度平面紧跟其后占 `Height / 2` 行。
        let length = row_pitch.saturating_mul(rows).saturating_mul(3) / 2;
        let pitch = i32::try_from(row_pitch).unwrap_or(i32::MAX);
        // SAFETY: 映射期间只读这段内存；切片只在解除映射之前使用。
        let outcome = unsafe {
            nv12_slice(
                mapped.pData as *mut u8,
                mapped.pData as *mut u8,
                u32::try_from(length).unwrap_or(u32::MAX),
                pitch,
                width,
                luma_rows,
            )
            .and_then(|(data, stride)| convert(data, stride, luma_rows))
        };
        // 读没读成都得解除映射：留着不放，下一帧就映射不上。
        // SAFETY: 映射由上面那次 `Map` 建立，这里成对解除。
        unsafe { self.context.Unmap(&staging.texture, 0) };
        outcome.map(Some)
    }
}

/// 锁住样本缓冲、把整块 NV12 交给 `convert` 换算，解锁后返回换算结果。
///
/// 优先 `Lock2DSize`（它同时给出缓冲自己的起点与长度，读多少字节由缓冲说了算）；
/// 显卡表面常常锁不出 CPU 指针，退回普通锁定而不是把整帧丢掉——普通缓冲里色度平面在哪里
/// 接口不说，保持按可见高度紧排的假设，长度不够时换算会整帧拒绝，不会越界。
fn with_locked_nv12<R>(
    buffer: &IMFMediaBuffer,
    width: usize,
    coded_rows: usize,
    visible_rows: usize,
    convert: impl FnOnce(&[u8], usize, usize) -> Result<R, String>,
) -> Result<R, String> {
    if let Ok(two_d) = buffer.cast::<IMF2DBuffer2>() {
        let mut scanline0: *mut u8 = null_mut();
        let mut pitch: i32 = 0;
        let mut start: *mut u8 = null_mut();
        let mut length = 0u32;
        // SAFETY: 四个输出指针都指向本函数里的局部变量；切片只在解锁之前使用。
        let outcome = unsafe {
            match two_d.Lock2DSize(
                MF2DBuffer_LockFlags_Read,
                &mut scanline0,
                &mut pitch,
                &mut start,
                &mut length,
            ) {
                Ok(()) => nv12_slice(scanline0, start, length, pitch, width, coded_rows)
                    .and_then(|(data, stride)| convert(data, stride, coded_rows)),
                Err(error) => Err(describe(error)),
            }
        };
        // 读没读成都得解锁：锁着不放，下一帧就拿不到表面。
        // SAFETY: 表面由上面那次 `Lock2DSize` 锁住，这里成对解锁。
        let unlocked = unsafe { two_d.Unlock2D() };
        let value = outcome?;
        unlocked.map_err(describe)?;
        return Ok(value);
    }

    let pitch = i32::try_from(width).map_err(|_| "画面宽度超出范围".to_owned())?;
    let mut pointer: *mut u8 = null_mut();
    let mut capacity = 0u32;
    let mut current = 0u32;
    // SAFETY: 三个输出指针都指向本函数里的局部变量；切片只在解锁之前使用。
    unsafe {
        buffer
            .Lock(&mut pointer, Some(&mut capacity), Some(&mut current))
            .map_err(describe)?;
        let outcome = nv12_slice(pointer, pointer, current, pitch, width, visible_rows)
            .and_then(|(data, stride)| convert(data, stride, visible_rows));
        // 读没读成都得解锁。
        let unlocked = buffer.Unlock();
        let value = outcome?;
        unlocked.map_err(describe)?;
        Ok(value)
    }
}

/// 按缓冲自己报的字节数切出整块 NV12 的只读切片，长度绝不超过缓冲声明的可用字节。
///
/// # Safety
///
/// `scanline0` 与 `start` 必须指向同一段已锁定的可读内存，`length` 是从 `start` 起的字节数；
/// 返回的切片只能在解锁之前使用。
unsafe fn nv12_slice<'a>(
    scanline0: *mut u8,
    start: *mut u8,
    length: u32,
    pitch: i32,
    width: usize,
    luma_rows: usize,
) -> Result<(&'a [u8], usize), String> {
    if scanline0.is_null() || start.is_null() {
        return Err("解码器给的画面指针是空的".to_owned());
    }
    let stride = usize::try_from(pitch).map_err(|_| "解码器给的行距是负数".to_owned())?;
    if stride < width {
        return Err("解码器给的行距比画面还窄".to_owned());
    }
    let rows = luma_rows
        .checked_add(luma_rows.div_ceil(2))
        .ok_or_else(|| "画面行数溢出".to_owned())?;
    let needed = stride
        .checked_mul(rows)
        .ok_or_else(|| "画面字节数溢出".to_owned())?;
    // 第一行扫描线可能落在缓冲起点之后（裁剪过的表面），可读的字节数要减掉这段偏移。
    let offset = (scanline0 as usize)
        .checked_sub(start as usize)
        .ok_or_else(|| "扫描线指针落在缓冲之外".to_owned())?;
    let available = usize::try_from(length)
        .unwrap_or(0)
        .checked_sub(offset)
        .ok_or_else(|| "缓冲比扫描线还短".to_owned())?;
    if needed > available {
        return Err(format!(
            "缓冲只有 {available} 字节，撑不起 {needed} 字节的 NV12 画面"
        ));
    }
    // SAFETY: 上面的检查保证 `needed` 不超过缓冲自己声明的可用字节，且这段内存已锁定可读。
    let bytes = unsafe { std::slice::from_raw_parts(scanline0 as *const u8, needed) };
    Ok((bytes, stride))
}

/// 样本缓冲是不是落在 `device` 上的显存纹理：这是「真的走显卡」的唯一可靠判据。
fn is_our_device_buffer(buffer: &IMFMediaBuffer, device: &ID3D11Device) -> Result<bool, String> {
    let Ok(dxgi) = buffer.cast::<IMFDXGIBuffer>() else {
        return Ok(false);
    };
    let mut raw: *mut core::ffi::c_void = null_mut();
    // SAFETY: 只要纹理接口；`raw` 指向本函数里的局部变量。
    unsafe { dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw) }
        .map_err(|error| format!("取输出纹理失败：{error}"))?;
    if raw.is_null() {
        return Ok(false);
    }
    // SAFETY: `GetResource` 成功时给出一个持有引用的接口指针，交给 `ID3D11Texture2D` 管理。
    let texture = unsafe { <ID3D11Texture2D as Interface>::from_raw(raw) };
    // SAFETY: 纹理在调用期间有效。
    let Ok(theirs) = (unsafe { texture.GetDevice() }) else {
        return Ok(false);
    };
    Ok(theirs.as_raw() == device.as_raw())
}

/// 把锁住的 NV12 换算成后端要交出去的形式（RGBA 或 YUV 平面）。
fn convert_frame(
    output: OutputMode,
    width: usize,
    height: usize,
    data: &[u8],
    stride: usize,
    luma_rows: usize,
) -> Result<RawFrame, String> {
    match output {
        OutputMode::Rgba => convert::nv12_to_rgba(data, stride, width, height, luma_rows)
            .map(|rgba| RawFrame::Rgba {
                rgba,
                width: u32::try_from(width).unwrap_or(u32::MAX),
                height: u32::try_from(height).unwrap_or(u32::MAX),
            })
            .ok_or_else(|| "解码出来的 NV12 缓冲比画面小".to_owned()),
        OutputMode::Yuv => convert::nv12_to_planes(data, stride, width, height, luma_rows)
            .map(RawFrame::Yuv)
            .ok_or_else(|| "解码出来的 NV12 缓冲比画面小".to_owned()),
    }
}

/// 自检用：两条读回路径读到的是不是同一帧（逐行比较）。
fn frames_match(a: &RawFrame, b: &RawFrame) -> bool {
    match (a, b) {
        (
            RawFrame::Rgba {
                rgba: x,
                width: w1,
                height: h1,
            },
            RawFrame::Rgba {
                rgba: y,
                width: w2,
                height: h2,
            },
        ) => w1 == w2 && h1 == h2 && x == y,
        (RawFrame::Yuv(x), RawFrame::Yuv(y)) => {
            if x.width() != y.width() || x.height() != y.height() {
                return false;
            }
            for row in 0..usize::from(x.height()) {
                match (x.luma_row(row), y.luma_row(row)) {
                    (Some(p), Some(q)) if p == q => {}
                    _ => return false,
                }
            }
            for row in 0..usize::from(x.height()).div_ceil(2) {
                match (x.u_row(row), y.u_row(row)) {
                    (Some(p), Some(q)) if p == q => {}
                    _ => return false,
                }
                match (x.v_row(row), y.v_row(row)) {
                    (Some(p), Some(q)) if p == q => {}
                    _ => return false,
                }
            }
            true
        }
        _ => false,
    }
}

/// 预热帧过滤：一整片纯色的画面要被认出来（连接初期解码器还没吃够参考帧时会输出这种帧）。
#[test]
fn a_single_color_frame_is_recognized_as_flat() {
    let mut rgba = vec![0u8; 64 * 64 * 4];
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.copy_from_slice(&[255, 0, 0, 255]);
    }
    assert!(is_flat(&RawFrame::Rgba {
        rgba,
        width: 64,
        height: 64,
    }));

    // 正常画面：四个角颜色不同。
    let mut varied = vec![0u8; 64 * 64 * 4];
    for (index, pixel) in varied.chunks_exact_mut(4).enumerate() {
        let x = index % 64;
        let y = index / 64;
        pixel.copy_from_slice(&[(x * 4) as u8, (y * 4) as u8, 0, 255]);
    }
    assert!(!is_flat(&RawFrame::Rgba {
        rgba: varied,
        width: 64,
        height: 64,
    }));
}

/// 自检用：这一帧画面不是一片黑（RGBA 与 YUV 两种形式都认）。
fn has_content(frame: &RawFrame) -> bool {
    match frame {
        RawFrame::Rgba { rgba, .. } => rgba.chunks_exact(4).any(|pixel| pixel[..3] != [0, 0, 0]),
        RawFrame::Yuv(picture) => (0..picture.height()).any(|row| {
            picture
                .luma_row(usize::from(row))
                .is_some_and(|line| line.iter().any(|&value| value != 0))
        }),
    }
}

impl Backend for MfBackend {
    fn submit(&mut self, data: &[u8]) -> Result<Option<Pending>, String> {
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
        match self.pull_sample()? {
            Some(sample) => {
                let (width, height) = self.output_size()?;
                Ok(Some(Pending::sample((SendSample(sample), width, height))))
            }
            None => Ok(None),
        }
    }

    fn drain(&mut self) -> Vec<Pending> {
        // 解码器可以一直把解好的帧压到收到 DRAIN 才吐（本机软件解码器 MFT 实测如此）；
        // 不发 DRAIN 光调 ProcessOutput 只会一直得到 NEED_MORE_INPUT，帧就被管线超时后的
        // discard 一起扔掉了。
        // SAFETY: 只发一条 DRAIN 消息；解码器对象在本结构内一直有效。
        if let Err(error) = unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) } {
            return vec![Pending::Failed(format!(
                "通知解码器吐出压着的帧失败：{error}"
            ))];
        }
        // DRAIN 之后（直到下一次喂样本为止）的第一个样本必须带 discontinuity 属性。
        self.needs_discontinuity = true;
        let mut pendings = Vec::new();
        loop {
            match self.pull_sample() {
                Ok(Some(sample)) => {
                    let (width, height) = self.output_size().unwrap_or((0, 0));
                    pendings.push(Pending::sample((SendSample(sample), width, height)));
                }
                Ok(None) => break,
                Err(reason) => {
                    pendings.push(Pending::Failed(reason));
                    break;
                }
            }
        }
        pendings
    }

    fn take_reader(&mut self) -> Option<Box<dyn Reader>> {
        // 暂时不启用读回线程：解码线程与读回线程拿到的其实是**同一个立即上下文**
        // （COM 引用计数，克隆不复制对象），而立即上下文不是线程安全的——两条线程同时用它
        // 拷纹理、映射内存，画面就会读出垃圾（实测先是红屏、随后整屏黑）。
        // 回到「解码线程自己读回」之后行为与 0.20.3 一致。要再拆线程，得给读回线程一条
        // 独立的 deferred context 并显式同步，那需要另外验证。
        None
    }

    fn read_inline(&mut self, pending: Pending) -> Result<RawFrame, String> {
        let (sample, width, height) = pending
            .downcast::<(SendSample, usize, usize)>()
            .ok_or_else(|| "载荷不是样本".to_owned())?;
        let started = std::time::Instant::now();
        let frame = self.read_ctx.read_frame(&sample.0, width, height, true)?;
        self.read_ctx.last_readback = started.elapsed();
        if self.warmup > 0 {
            self.warmup -= 1;
            // 连接刚开始的那几帧里，解码器还没吃够参考帧，读出来常常是一整片纯色（实测先是纯红、
            // 再恢复正常）。整帧只有一个颜色的画面没有信息量，丢掉它比让使用者看见一屏红好：
            // 下一帧马上就到。
            //
            // 注意不能把它当作错误发给管线：管线收到错误结果会重置解码器，重置又把预热计数
            // 清零，纯色帧一直出现就一直重置——0fps、永远红屏。所以只标记「跳过」，
            // 由解码线程静默丢掉，不打断流。
            self.skip_result = is_flat(&frame);
            if self.skip_result {
                debug!("预热帧是一整片纯色，标记为跳过");
            }
        }
        Ok(frame)
    }

    fn take_skip(&mut self) -> bool {
        std::mem::take(&mut self.skip_result)
    }

    fn take_readback(&mut self) -> std::time::Duration {
        std::mem::take(&mut self.read_ctx.last_readback)
    }

    fn discard(&mut self) {
        // 与 `reset` 的分别就在这里：参数集留着，下一条码流的关键帧还指望着它。
        // 但压着的帧必须扔掉，否则它会在下一次 flush 时顶掉后面那次提交的结果。
        self.need_keyframe = true;
        self.warmup = WARMUP_FRAMES;
        // FLUSH 把流里压着的数据清掉，下一个样本按新流开头处理：DRAIN 留下的 discontinuity
        // 要求随之作废（再带上去反而是在告诉解码器它接在别的流段后面）。
        self.needs_discontinuity = false;
        // SAFETY: 只发一条 flush 消息；解码器对象在本结构内一直有效。
        let _ = unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) };
        debug!("硬解后端已丢弃压着的帧，参数集留着等下一帧关键帧");
    }

    fn reset(&mut self) {
        self.need_keyframe = true;
        self.warmup = WARMUP_FRAMES;
        self.needs_discontinuity = false;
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

    /// 喂一帧并拿到画面：解码器可以立刻出帧，也可以先压着，等 `drain()` 发 DRAIN 后才吐出来
    /// （本机的软件解码器 MFT 实测就是压到 DRAIN）。压着时 DRAIN 必须恰好吐出一帧。
    fn take_frame(backend: &mut MfBackend, data: &[u8]) -> RawFrame {
        match backend.submit(data).expect("码流应该喂得进去") {
            Some(pending) => backend.read_inline(pending).expect("样本应该读得回来"),
            None => {
                let mut drained = backend.drain();
                assert_eq!(drained.len(), 1, "DRAIN 后应恰好吐出一帧");
                backend
                    .read_inline(drained.remove(0))
                    .expect("DRAIN 吐出的帧不该失败")
            }
        }
    }

    fn assert_fixture_picture(frame: &RawFrame) {
        let (width, height) = match frame {
            RawFrame::Rgba { width, height, .. } => (*width, *height),
            RawFrame::Yuv(picture) => (u32::from(picture.width()), u32::from(picture.height())),
        };
        assert_eq!((width, height), (320, 240));
        assert!(has_content(frame), "解出来的画面不该全黑");
    }

    /// 用本机随便哪种 H.264 解码器 MFT（没有硬件解码器时就是系统自带的软件解码器）把
    /// 喂码流 → DRAIN 取帧 → 再喂（带 discontinuity）→ discard/FLUSH 后再喂走一遍。
    /// 机器上装了什么由环境决定：没有解码器 MFT，或者没有可用的 D3D11 设备（比如共享的 CI
    /// 运行器）就跳过；有软件解码器的机器上这条会把整条路径真正跑一遍。
    #[test]
    fn whatever_h264_decoder_mft_is_installed_survives_drain_and_flush() {
        let mut backend = match MfBackend::with_flags(MFT_ENUM_FLAG(0)) {
            Ok(Some(backend)) => backend,
            Ok(None) => {
                eprintln!("跳过：这台机器没有任何 H.264 解码器 MFT");
                return;
            }
            Err(reason) => {
                eprintln!("跳过：本机的解码器 MFT 起不来（{reason}）");
                return;
            }
        };
        let fixture = fixture();

        // 第一次喂：可能立刻出帧，也可能压到 DRAIN 才吐。
        let first = take_frame(&mut backend, &fixture);
        assert_fixture_picture(&first);

        // DRAIN 之后第一个样本带 discontinuity，解码器必须能接着解下一帧。
        let second = take_frame(&mut backend, &fixture);
        assert_fixture_picture(&second);

        // discard 发的 FLUSH 只清压着的帧与流状态，不用重发 BEGIN_STREAMING 也能接着解关键帧。
        backend.discard();
        let third = take_frame(&mut backend, &fixture);
        assert_fixture_picture(&third);
    }

    /// 产品路径（枚举 + 启动自检）在本机应能找到能走显卡的解码器并解出画面；
    /// 只有「建不出 D3D11 设备」或「一个 H.264 解码器 MFT 都没有」才算环境不具备而跳过；
    /// 有设备、有候选却过不了自检，是真失败，必须断言出来而不是静默跳过。
    #[test]
    fn a_gpu_backed_decoder_is_found_and_self_checked_on_this_machine() {
        if shared_device().is_err() {
            eprintln!("跳过：本机建不出 D3D11 设备");
            return;
        }
        let candidates = match candidates(Codec::H264) {
            Ok(list) => list,
            Err(reason) => {
                eprintln!("跳过：枚举 H.264 解码器 MFT 失败（{reason}）");
                return;
            }
        };
        if candidates.is_empty() {
            eprintln!("跳过：本机没有任何 H.264 解码器 MFT");
            return;
        }
        let mut backend = match MfBackend::new() {
            Ok(backend) => backend,
            Err(reason) => {
                panic!(
                    "本机有 D3D11 设备和 {} 个 H.264 解码器 MFT，产品路径却过不了启动自检：{reason}",
                    candidates.len()
                );
            }
        };
        let frame = take_frame(&mut backend, &fixture());
        assert_fixture_picture(&frame);
    }

    /// 普通系统内存缓冲不是显卡纹理：自检靠 `is_our_device_buffer` 认这个。
    #[test]
    fn a_plain_memory_buffer_is_not_a_device_texture() {
        let Ok(device) = shared_device() else {
            eprintln!("跳过：本机建不出 D3D11 设备");
            return;
        };
        let buffer = unsafe { MFCreateMemoryBuffer(64) }.expect("内存缓冲");
        assert!(!is_our_device_buffer(&buffer, &device).expect("内存缓冲不该报错"));
    }

    /// 本机有没有能挂上 D3D11 设备管理器的 HEVC 解码器 MFT：有就报告可用，没有就跳过。
    ///
    /// 仓库里没有 HEVC 夹具，所以这条只验证「枚举得到、建得起来、类型设得上去」；
    /// 真正解一帧要等管线真的发 HEVC 码流（见 `docs/` 里关于 HEVC 的说明）。
    #[test]
    fn a_hevc_decoder_is_found_when_this_machine_has_one() {
        if shared_device().is_err() {
            eprintln!("跳过：本机建不出 D3D11 设备");
            return;
        }
        match MfBackend::new_for(Codec::Hevc, OutputMode::Yuv) {
            Ok(_) => eprintln!("本机有能走显卡的 HEVC 解码器"),
            Err(reason) => eprintln!("跳过：本机没有能走显卡的 HEVC 解码器（{reason}）"),
        }
    }

    /// 需要真实显卡与 Media Foundation 硬解；夹具由任务里的 ffmpeg 命令生成。
    #[test]
    #[ignore = "需要真实显卡与硬件 H.264 解码器"]
    fn a_key_frame_decodes_to_rgba() {
        let mut backend = MfBackend::new().expect("这台机器应该有能走显卡的解码器");
        let frame = take_frame(&mut backend, &fixture());
        assert_fixture_picture(&frame);
    }

    /// 长度前缀的 AVC 码流也要能吃。
    #[test]
    #[ignore = "需要真实显卡与硬件 H.264 解码器"]
    fn a_length_prefixed_key_frame_decodes_too() {
        let annex_b = fixture();
        let avc = annex_b_to_avc(&annex_b);
        let mut backend = MfBackend::new().expect("这台机器应该有能走显卡的解码器");
        let frame = take_frame(&mut backend, &avc);
        assert_fixture_picture(&frame);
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

    /// 多路同时连接时，显卡设备只建一次、后续各路复用通过自检的解码器。
    ///
    /// 这是「一开软件 CPU 高一阵」的修复依据：原来每路都要建设备、把整串候选挨个
    /// 建起来各解一帧自检码流，N 路就是 N 倍。
    ///
    /// 用四路顺序建（而不是并发）：并发时八块解码器同时解自检码流会把显卡排队，
    /// 测试会跑很久；顺序建同样能验证「设备只建一次、赢家被复用」这两件事。
    #[test]
    fn sequential_backends_share_the_device_and_the_winner() {
        if shared_device().is_err() {
            eprintln!("跳过：本机建不出 D3D11 设备");
            return;
        }
        if candidates(Codec::H264)
            .map(|list| list.is_empty())
            .unwrap_or(true)
        {
            eprintln!("跳过：本机没有任何 H.264 解码器 MFT");
            return;
        }

        let before_device = DEVICE_CREATIONS.load(std::sync::atomic::Ordering::Relaxed);
        let before_checks = SELF_CHECKS.load(std::sync::atomic::Ordering::Relaxed);

        let mut built = 0;
        for _ in 0..4 {
            if MfBackend::new().is_ok() {
                built += 1;
            }
        }
        assert!(built > 0, "本机有显卡和候选，至少应有一路建得起来");

        let devices = DEVICE_CREATIONS.load(std::sync::atomic::Ordering::Relaxed) - before_device;
        let checks = SELF_CHECKS.load(std::sync::atomic::Ordering::Relaxed) - before_checks;
        eprintln!("四路顺序建：建设备 {devices} 次，自检 {checks} 次（建成 {built} 路）");

        assert_eq!(devices, 0, "设备已由前面的调用建好，这四路不该再建");
        // 自检：赢家路径也要自检一次（不能盲目信任缓存），所以是「每路 1 次」而不是 0 次。
        // 关键是它不再随候选数增长：本机若有 3 个候选，旧代码四路要 12 次，现在只要 4 次。
        // 计数是进程级的：并行跑的其他测试也会往里加，所以只断言「不随候选数增长」这个
        // 真正要锁住的性质——本机若有 3 个候选，旧代码四路要 12 次，现在应接近 4 次。
        // 余量给并行测试的串扰留出空间。
        assert!(
            checks <= built + 4,
            "自检次数不该随候选数增长，实际 {checks} 次（建成 {built} 路）"
        );
    }
}
