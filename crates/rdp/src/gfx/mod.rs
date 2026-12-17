//! 图形管线（MS-RDPEGFX）：客户端装配。
//!
//! 解码器在独立的线程里跑（见 `decoder`），管线在有结果待取时由会话主循环定期取回。
//! 后端是 Media Foundation 显卡解码（见 `mf`）：硬件解码器 MFT 优先，其次能挂 D3D11 设备
//! 管理器的自带解码器 MFT，自检通过才宣告 AVC；它起不来时管线不宣告任何 AVC 能力集，
//! 服务端退回 ClearCodec / progressive，行为与没有解码器时一致。

pub(crate) mod budget;
pub(crate) mod convert;
pub(crate) mod decoder;
pub(crate) mod handler;
pub(crate) mod mf;

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use ironrdp_egfx::client::GraphicsPipelineClient;
use ironrdp_egfx::decode::DecoderFactory;

use crate::stats::SharedTiming;

use self::decoder::{Backend, BackendFactory};
use self::mf::{Codec, OutputMode};

/// 图形管线要服务端用哪种 H.264 编码——也就是解码器交什么形式。
///
/// 直接决定读回量：AVC444 每个画面是**两个** 4:2:0 视图（主 + 色度），AVC420 只有一个。
/// 读回（显卡表面 → 内存）是硬解里最贵的一步，1080p 一帧实测 7–10ms，AVC420 能省一半。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GraphicsCodec {
    /// AVC444：两路 H.264 合成 4:4:4。**Windows 的 RDP 服务端只在客户端宣告它时才启用
    /// H.264 硬件编码**，所以这是默认档。
    #[default]
    Avc444,
    /// AVC420：单路 H.264、4:2:0。读回量减半，但 Windows 10 服务端多半仍会退回 ClearCodec。
    Avc420,
}

/// 本机硬解是否真的建起来、服务端是否确认了图形管线能力集、图形输出是否被重置。
///
/// 三个信号都由 `Arc<AtomicBool>` 跨线程带回会话线程，再随指标送到界面：
/// 「图形管线已开启」只表示本机请求了，不能当成服务端同意的证据。
#[derive(Clone, Default)]
pub(crate) struct GfxStatus {
    /// 服务端重置过图形输出：帧缓冲要降级成「未确认画满」。
    pub reset: Arc<AtomicBool>,
    /// 服务端是否回过图形管线能力集。
    pub remote_confirmed: Arc<AtomicBool>,
    /// 本机是否成功建出硬件 H.264 解码器（这一路至少用过一次）。
    pub local_h264: Arc<AtomicBool>,
    /// 建不出来时后端给的原因：桌面程序不接 tracing，得把它带到界面上。
    pub local_reason: Arc<Mutex<Option<String>>>,
    /// 解码线程一有结果就 `notify_one`：会话循环用它立刻取回结果，不必等轮询节拍。
    pub decode_ready: Arc<tokio::sync::Notify>,
}

impl GfxStatus {
    pub fn remote_confirmed(&self) -> bool {
        self.remote_confirmed.load(Ordering::SeqCst)
    }

    pub fn local_h264(&self) -> bool {
        self.local_h264.load(Ordering::SeqCst)
    }

    pub fn local_reason(&self) -> Option<String> {
        self.local_reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// 每条码流各建一个硬解后端；建成功时点亮 `local_h264`，失败时记下原因给界面看。
fn backend_factory(
    local_h264: Arc<AtomicBool>,
    local_reason: Arc<Mutex<Option<String>>>,
    yuv_output: bool,
) -> BackendFactory {
    // 交 YUV 4:2:0 平面：管线据此宣告 AVC444，Windows 服务端才会启用 H.264 硬件编码；
    // 交 RGBA 则只宣告 AVC420（读回量减半，见 `GraphicsCodec`）。
    let output = if yuv_output {
        OutputMode::Yuv
    } else {
        OutputMode::Rgba
    };
    Arc::new(move || match mf::MfBackend::new_for(Codec::H264, output) {
        Ok(backend) => {
            local_h264.store(true, Ordering::SeqCst);
            Ok(Box::new(backend) as Box<dyn Backend>)
        }
        Err(reason) => {
            let mut slot = local_reason
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if slot.is_none() {
                *slot = Some(reason.clone());
            }
            Err(reason)
        }
    })
}

/// 这一路会话的图形管线客户端，以及三个供界面显示的信号。
///
/// 共享解码器之外再挂一个工厂：服务端给每个表面各编一路码流时，各表面各拿一个解码器，
/// 硬解名额按实例计。
pub(crate) fn client(
    host_id: &str,
    timing: Arc<SharedTiming>,
    limit: usize,
    codec: GraphicsCodec,
) -> (GraphicsPipelineClient, GfxStatus) {
    let budget = budget::global();
    let (handler, reset, remote_confirmed) = handler::GfxHandler::with_reset(host_id);
    let local_h264 = Arc::new(AtomicBool::new(false));
    let local_reason = Arc::new(Mutex::new(None));
    let decode_ready = Arc::new(tokio::sync::Notify::new());
    let yuv_output = codec == GraphicsCodec::Avc444;
    let factory_backend = backend_factory(
        Arc::clone(&local_h264),
        Arc::clone(&local_reason),
        yuv_output,
    );
    let shared = decoder::spawn_with_wake(
        Arc::clone(&factory_backend),
        Arc::clone(&timing),
        &budget,
        limit,
        Arc::clone(&decode_ready),
        yuv_output,
    );
    let factory_wake = Arc::clone(&decode_ready);
    let factory: DecoderFactory = Box::new(move || {
        Some(Box::new(decoder::spawn_with_wake(
            Arc::clone(&factory_backend),
            Arc::clone(&timing),
            &budget,
            limit,
            Arc::clone(&factory_wake),
            yuv_output,
        )))
    });
    (
        GraphicsPipelineClient::new(Box::new(handler), Some(Box::new(shared)))
            .with_h264_decoder_factory(factory),
        GfxStatus {
            reset,
            remote_confirmed,
            local_h264,
            local_reason,
            decode_ready,
        },
    )
}
