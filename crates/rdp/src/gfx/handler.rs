//! 图形管线处理器：只记日志。能力集用默认实现，画面由管线自己合成进解码图。

use ironrdp_egfx::client::{GraphicsPipelineHandler, Surface};
use ironrdp_egfx::pdu::CapabilitySet;
use tracing::{debug, info};

/// 这一路会话的处理器。回调都在会话线程上跑。
pub(crate) struct GfxHandler {
    host_id: String,
}

impl GfxHandler {
    pub(crate) fn new(host_id: &str) -> Self {
        Self {
            host_id: host_id.to_owned(),
        }
    }
}

impl GraphicsPipelineHandler for GfxHandler {
    fn on_capabilities_confirmed(&mut self, caps: &CapabilitySet) {
        info!(host_id = %self.host_id, ?caps, "图形管线能力集已确认");
    }

    fn on_reset_graphics(&mut self, width: u32, height: u32) {
        debug!(host_id = %self.host_id, width, height, "服务端重置图形输出");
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
    use super::*;

    #[test]
    fn the_handler_advertises_the_default_capability_sets() {
        let caps = GraphicsPipelineHandler::capabilities(&GfxHandler::new("win10-1"));
        assert!(!caps.is_empty());
    }
}
