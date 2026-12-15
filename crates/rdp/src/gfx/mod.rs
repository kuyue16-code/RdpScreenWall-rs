//! 图形管线（MS-RDPEGFX）：客户端装配。
//!
//! 解码器在任务 2 接入；这里先给管线一个没有解码器的客户端——管线会自动把含 AVC 的能力集
//! 过滤掉，服务端退回 ClearCodec / progressive。

pub(crate) mod handler;

use ironrdp_egfx::client::GraphicsPipelineClient;

/// 这一路会话的图形管线客户端。
pub(crate) fn client(host_id: &str) -> GraphicsPipelineClient {
    GraphicsPipelineClient::new(Box::new(handler::GfxHandler::new(host_id)), None)
}
