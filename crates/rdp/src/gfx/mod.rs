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
use std::sync::atomic::AtomicBool;

use ironrdp_egfx::client::GraphicsPipelineClient;
use ironrdp_egfx::decode::DecoderFactory;

use crate::stats::SharedTiming;

use self::decoder::{Backend, BackendFactory};

/// 每条码流各建一个硬解后端。
fn backend_factory() -> BackendFactory {
    Arc::new(|| mf::MfBackend::new().map(|backend| Box::new(backend) as Box<dyn Backend>))
}

/// 这一路会话的图形管线客户端，以及「服务端重置过图形输出」的那个信号。
///
/// 共享解码器之外再挂一个工厂：服务端给每个表面各编一路码流时，各表面各拿一个解码器，
/// 硬解名额按实例计。
pub(crate) fn client(
    host_id: &str,
    timing: Arc<SharedTiming>,
    limit: usize,
) -> (GraphicsPipelineClient, Arc<AtomicBool>) {
    let budget = budget::global();
    let (handler, reset) = handler::GfxHandler::with_reset(host_id);
    let shared = decoder::spawn(backend_factory(), Arc::clone(&timing), &budget, limit);
    let factory: DecoderFactory = Box::new(move || {
        Some(Box::new(decoder::spawn(
            backend_factory(),
            Arc::clone(&timing),
            &budget,
            limit,
        )))
    });
    (
        GraphicsPipelineClient::new(Box::new(handler), Some(Box::new(shared)))
            .with_h264_decoder_factory(factory),
        reset,
    )
}
