//! 图形管线（MS-RDPEGFX）：客户端装配。
//!
//! 解码器在独立的线程里跑（见 `decoder`），管线在有结果待取时由会话主循环定期取回。
//! 后端是 Media Foundation 硬解（见 `mf`）；它起不来时管线不宣告任何 AVC 能力集，
//! 服务端退回 ClearCodec / progressive，行为与没有解码器时一致。

pub(crate) mod budget;
pub(crate) mod convert;
pub(crate) mod decoder;
pub(crate) mod handler;
pub(crate) mod mf;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ironrdp_egfx::client::GraphicsPipelineClient;
use ironrdp_egfx::decode::DecoderFactory;

use crate::stats::SharedTiming;

use self::decoder::{Backend, BackendFactory};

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
}

impl GfxStatus {
    pub fn remote_confirmed(&self) -> bool {
        self.remote_confirmed.load(Ordering::SeqCst)
    }

    pub fn local_h264(&self) -> bool {
        self.local_h264.load(Ordering::SeqCst)
    }
}

/// 每条码流各建一个硬解后端；建成功时点亮 `local_h264`，让界面知道本机到底支不支持。
fn backend_factory(local_h264: Arc<AtomicBool>) -> BackendFactory {
    Arc::new(move || {
        let backend = mf::MfBackend::new()?;
        local_h264.store(true, Ordering::SeqCst);
        Ok(Box::new(backend) as Box<dyn Backend>)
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
) -> (GraphicsPipelineClient, GfxStatus) {
    let budget = budget::global();
    let (handler, reset, remote_confirmed) = handler::GfxHandler::with_reset(host_id);
    let local_h264 = Arc::new(AtomicBool::new(false));
    let factory_backend = backend_factory(Arc::clone(&local_h264));
    let shared = decoder::spawn(
        Arc::clone(&factory_backend),
        Arc::clone(&timing),
        &budget,
        limit,
    );
    let factory: DecoderFactory = Box::new(move || {
        Some(Box::new(decoder::spawn(
            Arc::clone(&factory_backend),
            Arc::clone(&timing),
            &budget,
            limit,
        )))
    });
    (
        GraphicsPipelineClient::new(Box::new(handler), Some(Box::new(shared)))
            .with_h264_decoder_factory(factory),
        GfxStatus {
            reset,
            remote_confirmed,
            local_h264,
        },
    )
}
