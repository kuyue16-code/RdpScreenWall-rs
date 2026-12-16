//! 图形管线处理器：只记日志，外加一个「图形输出被重置」的信号。
//!
//! `ActiveStage` 在合成时就把管线的重置标志消费掉了，会话侧看不到；这里自己留一个，
//! 会话循环读到后把帧缓冲降级成「未确认画满」。它只护住重置到第一条图形更新之间的空档：
//! 上游 `ironrdp-session` 0.14 的 `widen_to_full_refresh` 会把重置后的第一条 `GraphicsUpdate`
//! 扩成整屏并换掉真实 damage 区域，那条更新一到帧缓冲照旧会被标成已画满，重置清空过的画布
//! 可能把还没重绘的地方刷成黑块（风险与真机确认项见设计 §8 与更新记录；复现之前不改
//! `frame.rs` 的同步语义）。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ironrdp_egfx::client::{GraphicsPipelineHandler, Surface};
use ironrdp_egfx::pdu::CapabilitySet;
use tracing::{debug, info, warn};

/// 这一路会话的处理器。回调都在会话线程上跑。
pub(crate) struct GfxHandler {
    host_id: String,
    reset: Arc<AtomicBool>,
    /// 服务端是否真的回过图形管线能力集：界面据此区分「本机要了」与「远端同意了」。
    confirmed: Arc<AtomicBool>,
}

impl GfxHandler {
    pub(crate) fn with_reset(host_id: &str) -> (Self, Arc<AtomicBool>, Arc<AtomicBool>) {
        let reset = Arc::new(AtomicBool::new(false));
        let confirmed = Arc::new(AtomicBool::new(false));
        (
            Self {
                host_id: host_id.to_owned(),
                reset: Arc::clone(&reset),
                confirmed: Arc::clone(&confirmed),
            },
            reset,
            confirmed,
        )
    }
}

impl GraphicsPipelineHandler for GfxHandler {
    fn on_capabilities_confirmed(&mut self, caps: &CapabilitySet) {
        info!(host_id = %self.host_id, ?caps, "图形管线能力集已确认");
        self.confirmed.store(true, Ordering::SeqCst);
    }

    fn on_reset_graphics(&mut self, width: u32, height: u32) {
        warn!(host_id = %self.host_id, width, height, "服务端重置图形输出：解码图已清空");
        self.reset.store(true, Ordering::SeqCst);
    }

    fn on_reset_graphics_rejected(&mut self, width: u32, height: u32) {
        debug!(host_id = %self.host_id, width, height, "服务端拒绝了这个图形输出尺寸");
    }

    fn on_surface_created(&mut self, surface: &Surface) {
        debug!(host_id = %self.host_id, ?surface, "图形管线新建表面");
    }

    fn on_surface_deleted(&mut self, surface_id: u16) {
        debug!(host_id = %self.host_id, surface_id, "图形管线删除表面");
    }

    fn on_surface_mapped(&mut self, surface_id: u16, origin_x: u32, origin_y: u32) {
        debug!(host_id = %self.host_id, surface_id, origin_x, origin_y, "图形管线表面映射到画面");
    }

    fn on_frame_complete(&mut self, frame_id: u32) {
        debug!(host_id = %self.host_id, frame_id, "图形管线一帧结束");
    }

    fn on_close(&mut self) {
        debug!(host_id = %self.host_id, "图形管线通道关闭");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::*;

    #[test]
    fn the_handler_advertises_the_default_capability_sets() {
        let caps = GraphicsPipelineHandler::capabilities(&GfxHandler::with_reset("win10-1").0);
        assert!(!caps.is_empty());
    }

    /// 服务端重置图形输出时要留下信号：会话侧据此把帧缓冲降级成「未确认画满」。
    #[test]
    fn a_graphics_reset_raises_the_signal_once() {
        let (mut handler, reset, _) = GfxHandler::with_reset("win10-1");
        assert!(!reset.swap(false, Ordering::SeqCst));
        handler.on_reset_graphics(1920, 1080);
        assert!(reset.swap(false, Ordering::SeqCst));
        assert!(!reset.swap(false, Ordering::SeqCst), "信号读一次就清掉");
    }

    /// 服务端确认能力集后界面才能显示「远端已支持」。
    #[test]
    fn a_confirmed_capability_set_raises_the_remote_support_signal() {
        let (mut handler, _, confirmed) = GfxHandler::with_reset("win10-1");
        assert!(!confirmed.load(Ordering::SeqCst));
        let caps = GraphicsPipelineHandler::capabilities(&handler)
            .into_iter()
            .next()
            .expect("至少有一组能力集");
        handler.on_capabilities_confirmed(&caps);
        assert!(confirmed.load(Ordering::SeqCst));
    }
}
