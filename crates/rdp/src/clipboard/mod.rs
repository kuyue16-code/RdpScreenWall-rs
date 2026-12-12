//! 剪贴板转发（MS-RDPECLIP）：本地 Windows 剪贴板与远端剪贴板之间架一条通道。
//!
//! 协议状态机在 `ironrdp-cliprdr` 里，本地剪贴板读写在 `ironrdp-cliprdr-native` 里，本模块只做三件
//! 本工程特有的事：
//!
//! 1. 把 native 后端抛回来的 [`ClipboardMessage`] 用通道送进会话循环（见 [`ChannelClipboardProxy`]）；
//! 2. 每个会话一个隐藏窗口，因此创建要串行化（见 [`SessionClipboard::new`]）；
//! 3. 在会话线程上泵 Windows 消息——native 后端的事件循环挂在这个隐藏窗口的子类化过程里，线程不取
//!    消息它就永远收不到 `WM_CLIPBOARDUPDATE`。
//!
//! 文本与图片走标准格式；文件走 `fileclip` 装饰器：native 后端不碰 CF_HDROP，
//! 由我们补通告与读盘供数，本地复制文件后可以直接在远端 Ctrl+V。

pub mod fileclip;

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use ironrdp::cliprdr::backend::{ClipboardMessage, ClipboardMessageProxy, CliprdrBackendFactory};
use ironrdp::cliprdr::{CliprdrClient, CliprdrSvcMessages};
use ironrdp::session::{ActiveStage, ActiveStageOutput};
use tokio::sync::mpsc;
use tracing::{debug, warn};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
};

use fileclip::{FileClip, FileClipFactory};

/// 创建剪贴板隐藏窗口的串行锁。
///
/// native 后端先 `GetClassInfoA` 判断窗口类在不在、不在就 `RegisterClassA`，这两步之间没有原子性；
/// 「全部连接」时多个会话线程同时创建，会有一个建窗失败。
static CREATE_LOCK: Mutex<()> = Mutex::new(());

/// 消息泵间隔，也就是「本地复制完到远端能粘贴」的最长额外延迟。100ms 人感觉不出来，
/// 空闲会话每秒也只有十次唤醒。
pub(crate) const MESSAGE_PUMP_INTERVAL: Duration = Duration::from_millis(100);

/// 剪贴板锁的超时清理间隔。协议侧的超时本身是几十秒级，慢一点清理不影响正确性。
pub(crate) const TIMEOUT_CLEANUP_INTERVAL: Duration = Duration::from_secs(5);

/// native 后端 → 会话循环的消息通道。后端在自己的回调线程里调用 `send_clipboard_message`，
/// 会话循环在 `select!` 里收，因此通道必须无界：本地连续复制几次也不能把后端堵在发送上。
#[derive(Debug, Clone)]
pub(crate) struct ChannelClipboardProxy {
    sender: mpsc::UnboundedSender<ClipboardMessage>,
}

impl ClipboardMessageProxy for ChannelClipboardProxy {
    fn send_clipboard_message(&self, message: ClipboardMessage) {
        // 会话已经结束时接收端先被丢掉，此时后端可能还有一次回调在路上，丢弃即可。
        let _ = self.sender.send(message);
    }
}

/// 一路会话的本地剪贴板监听。
pub(crate) struct SessionClipboard {
    /// 必须活到会话结束：它一 Drop 就摘掉剪贴板监听窗口，转发随之失效。
    _watch: ironrdp_cliprdr_native::WinClipboard,
    messages: mpsc::UnboundedReceiver<ClipboardMessage>,
    /// 文件组转发的共享状态（见 [`fileclip`]）：工厂产出的后端与消息泵节拍共用。
    clip: Arc<FileClip>,
}

impl SessionClipboard {
    /// 建立本地剪贴板监听。失败只影响剪贴板，不影响画面与键鼠，因此返回 `None` 让调用方继续连接。
    pub(crate) fn new() -> Option<Self> {
        let (sender, messages) = mpsc::unbounded_channel();
        let proxy = ChannelClipboardProxy {
            sender: sender.clone(),
        };
        let _guard = create_lock();
        match ironrdp_cliprdr_native::WinClipboard::new(ChannelClipboardProxy { sender }) {
            Ok(watch) => Some(Self {
                clip: Arc::new(FileClip::new(proxy)),
                _watch: watch,
                messages,
            }),
            Err(source) => {
                warn!(error = %source, "本地剪贴板不可用，本次会话不转发剪贴板");
                None
            }
        }
    }

    /// 交给 `CLIPRDR` 静态通道的后端工厂。每连一次都要一个新的后端实例，所以工厂要留着。
    /// native 后端套一层 [`FileClipFactory`]：文本照旧，文件请求归会话共享的 [`FileClip`]。
    pub(crate) fn backend_factory(&self) -> Box<dyn CliprdrBackendFactory + Send> {
        Box::new(FileClipFactory::new(
            self._watch.backend_factory(),
            Arc::clone(&self.clip),
        ))
    }

    /// 消息泵节拍上查一次本地文件复制（见 [`FileClip::poll`]）。
    pub(crate) fn poll_files(&self) {
        self.clip.poll();
    }

    /// 等后端下一条消息；`None` 表示通道已关闭。没有本地监听时永远等待，用来把 `select!` 里的
    /// 剪贴板分支整条关掉。
    ///
    /// 这里刻意只取消息、不碰 [`ActiveStage`]：`select!` 里未中选分支的借用会活到选中分支执行完，
    /// 若在 future 里就借走 `stage`，收包分支和指令分支都编译不过。
    pub(crate) async fn next_message(clipboard: &mut Option<Self>) -> Option<ClipboardMessage> {
        match clipboard {
            Some(clipboard) => clipboard.messages.recv().await,
            None => std::future::pending().await,
        }
    }
}

/// 把后端消息翻译成要发给服务端的帧。任何一步失败都只记日志：剪贴板坏了不该让画面断掉。
pub(crate) fn outputs_for(
    stage: &mut ActiveStage,
    message: ClipboardMessage,
) -> Vec<ActiveStageOutput> {
    let encoded = {
        let Some(client) = stage.get_svc_processor_mut::<CliprdrClient>() else {
            debug!("会话没有剪贴板通道，忽略后端消息");
            return Vec::new();
        };
        match message {
            ClipboardMessage::SendInitiateCopy(formats) => client.initiate_copy(&formats),
            ClipboardMessage::SendInitiateFileCopy(files) => client.initiate_file_copy(files),
            ClipboardMessage::SendFormatData(response) => client.submit_format_data(response),
            ClipboardMessage::SendInitiatePaste(format) => client.initiate_paste(format),
            ClipboardMessage::SendFileContentsRequest(request) => {
                client.request_file_contents(request)
            }
            ClipboardMessage::SendFileContentsResponse(response) => {
                client.submit_file_contents(response)
            }
            ClipboardMessage::Error(source) => {
                warn!(error = %source, "本地剪贴板后端报错");
                return Vec::new();
            }
        }
    };

    let messages = match encoded {
        Ok(messages) => messages,
        Err(source) => {
            warn!(error = %source, "剪贴板请求无法编码");
            return Vec::new();
        }
    };

    encode(stage, messages)
}

/// 定期清理超时的剪贴板锁；不做这一步，远端中途消失时锁会一直挂着。
pub(crate) fn drive_timeouts(stage: &mut ActiveStage) -> Vec<ActiveStageOutput> {
    let Some(client) = stage.get_svc_processor_mut::<CliprdrClient>() else {
        return Vec::new();
    };
    match client.drive_timeouts() {
        Ok(messages) => encode(stage, messages),
        Err(source) => {
            warn!(error = %source, "剪贴板超时清理失败");
            Vec::new()
        }
    }
}

/// 把 SVC 消息编码成一帧。空帧不发，避免在连接上写一个零长度包。
fn encode(
    stage: &mut ActiveStage,
    messages: CliprdrSvcMessages<ironrdp::cliprdr::Client>,
) -> Vec<ActiveStageOutput> {
    match stage.process_svc_processor_messages(messages) {
        Ok(frame) if !frame.is_empty() => vec![ActiveStageOutput::ResponseFrame(frame)],
        Ok(_) => Vec::new(),
        Err(source) => {
            warn!(error = %source, "剪贴板帧编码失败");
            Vec::new()
        }
    }
}

/// 取空本线程的消息队列。
///
/// native 后端把事件处理挂在隐藏窗口的子类化过程里（`WM_CLIPBOARDUPDATE` / `WM_RENDERFORMAT`），
/// 会话线程跑的是 tokio，不主动取消息这些事件就永远躺在队列里。
pub(crate) fn pump_messages() {
    let mut message = MSG::default();
    // SAFETY: 只处理本线程自己创建的隐藏窗口；`PeekMessageW` 不阻塞，`DispatchMessageW` 处理完即返回。
    unsafe {
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

/// 拿创建锁；别的会话线程 panic 过也不该把剪贴板锁死。
fn create_lock() -> MutexGuard<'static, ()> {
    CREATE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp::cliprdr::pdu::ClipboardFormatId;

    /// 后端每抛一条消息，会话循环那一头就必须收到一条，顺序也要一致。
    #[test]
    fn proxy_forwards_every_message_in_order() {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let proxy = ChannelClipboardProxy {
            sender: sender.clone(),
        };

        ClipboardMessageProxy::send_clipboard_message(
            &proxy,
            ClipboardMessage::SendInitiatePaste(ClipboardFormatId::CF_UNICODETEXT),
        );
        ClipboardMessageProxy::send_clipboard_message(
            &proxy,
            ClipboardMessage::SendInitiatePaste(ClipboardFormatId::CF_BITMAP),
        );

        let first = receiver.try_recv().expect("第一条消息要能取到");
        let second = receiver.try_recv().expect("第二条消息要能取到");
        match first {
            ClipboardMessage::SendInitiatePaste(id) => {
                assert_eq!(id, ClipboardFormatId::CF_UNICODETEXT)
            }
            other => panic!("消息内容不符：{other:?}"),
        }
        match second {
            ClipboardMessage::SendInitiatePaste(id) => assert_eq!(id, ClipboardFormatId::CF_BITMAP),
            other => panic!("消息内容不符：{other:?}"),
        }
    }

    /// 会话结束后接收端被丢掉，后端再抛消息只能被静默丢弃，不能让后端 panic。
    #[test]
    fn proxy_drops_messages_once_the_session_is_gone() {
        let (sender, receiver) = mpsc::unbounded_channel();
        let proxy = ChannelClipboardProxy { sender };
        drop(receiver);

        ClipboardMessageProxy::send_clipboard_message(
            &proxy,
            ClipboardMessage::SendInitiatePaste(ClipboardFormatId::CF_TEXT),
        );
    }
}
