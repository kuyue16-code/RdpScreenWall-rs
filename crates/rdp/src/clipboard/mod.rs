//! 剪贴板转发（MS-RDPECLIP）：本机 Windows 剪贴板与远端剪贴板之间架一条通道。
//!
//! 协议状态机在 `ironrdp-cliprdr` 里，本机剪贴板的读写与监听在 `ironrdp-cliprdr-native` 里，
//! 本模块把它们接到会话上，并定下「谁在哪条线程上跑」：
//!
//! - **剪贴板线程**（每路会话一条，见 [`clipboard_thread`]）：native 后端的隐藏窗口建在这条线程上，
//!   消息循环也在这里跑。远端内容在本机剪贴板上是「延迟渲染」——别的程序（含本程序的界面线程）
//!   来取时，系统给这个窗口发 `WM_RENDERFORMAT`，后端把取数请求交给会话循环，然后**原地等回音**
//!   （最长 10 秒）。等回音的线程必须不是会话循环：会话循环若也停在这一步，就没有谁去远端取数，
//!   必卡满 10 秒。0.9.3 及之前隐藏窗口建在会话线程上、由会话循环代为取消息，只要本机剪贴板上是
//!   远端的内容，程序里一按 Ctrl+V 整个界面就冻结 10 秒——「按快捷键死机」的根因。
//! - **会话线程**：跑 RDP 收发。把后端抛回来的 [`ClipboardMessage`] 翻译成协议帧
//!   （见 [`SessionClipboard::translate`]），并按节拍检查本机剪贴板有没有变，变了就通告远端
//!   （见 [`SessionClipboard::announce`]）。
//!
//! 文本与图片的取数由 native 后端完成；文件走 `fileclip`：native 后端不碰 CF_HDROP，
//! 通告与读盘供数由我们补上，本机复制文件后可以直接在远端 Ctrl+V。

pub mod fileclip;

#[cfg(test)]
mod live_tests;

use std::sync::Arc;
use std::sync::{Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ironrdp::cliprdr::backend::{
    ClipboardError, ClipboardMessage, ClipboardMessageProxy, CliprdrBackend, CliprdrBackendFactory,
};
use ironrdp::cliprdr::{CliprdrClient, CliprdrSvcMessages};
use ironrdp::session::{ActiveStage, ActiveStageOutput};
use tokio::sync::mpsc;
use tracing::{debug, warn};
use windows::Win32::Foundation::{LPARAM, SetLastError, WAIT_FAILED, WIN32_ERROR, WPARAM};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardOwner, OpenClipboard,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetWindowThreadProcessId, MSG, MWMO_INPUTAVAILABLE,
    MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, PostThreadMessageW, QS_ALLINPUT,
    TranslateMessage, WM_APP,
};

use fileclip::{Action, FileClip};

/// 创建剪贴板隐藏窗口的串行锁。
///
/// native 后端先 `GetClassInfoA` 判断窗口类在不在、不在就 `RegisterClassA`，这两步之间没有原子性；
/// 「全部连接」时多个会话同时创建，会有一个建窗失败。
static CREATE_LOCK: Mutex<()> = Mutex::new(());

/// 检查本机剪贴板有没有变化的间隔，也就是「本机复制完到远端能粘贴」的最长额外延迟。
/// 100ms 人感觉不出来，空闲会话每秒也只有十次唤醒。
pub(crate) const ANNOUNCE_INTERVAL: Duration = Duration::from_millis(100);

/// 剪贴板锁的超时清理间隔。协议侧的超时本身是几十秒级，慢一点清理不影响正确性。
pub(crate) const TIMEOUT_CLEANUP_INTERVAL: Duration = Duration::from_secs(5);

/// 会话结束时投给剪贴板线程的停止消息：只走线程消息队列，不经过任何窗口。
const WM_CLIPBOARD_THREAD_STOP: u32 = WM_APP + 1;
/// 远端迟迟不回数据之后，让剪贴板线程放开本机剪贴板上的远端内容（见 [`release_remote_clipboard`]）。
const WM_CLIPBOARD_THREAD_RELEASE: u32 = WM_APP + 2;

/// native 后端 → 会话循环的消息通道。后端在自己的回调线程里调用 `send_clipboard_message`，
/// 会话循环在 `select!` 里收，因此通道必须无界：本机连续复制几次也不能把后端堵在发送上。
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

/// 一路会话的剪贴板：本机监听（住在剪贴板线程上）、消息通道、通告状态。
pub(crate) struct SessionClipboard {
    /// native 后端（住在剪贴板线程上）的出口：每次连接都要一个新的后端实例，所以留工厂。
    native: Box<dyn CliprdrBackendFactory + Send>,
    messages: mpsc::UnboundedReceiver<ClipboardMessage>,
    /// 本机剪贴板通告的共享状态（见 [`fileclip`]）：后端与会话线程的节拍共用。
    clip: Arc<FileClip>,
    /// 剪贴板线程的线程号：会话结束时往它的消息队列投一条停止消息。
    clipboard_thread: u32,
    /// 线程本体。正式运行时只投停止消息、不等它退出（它可能正等远端的回音）；
    /// 测试要等它收尾完再动真剪贴板，见 [`SessionClipboard::stop_and_join`]。
    thread: Option<JoinHandle<()>>,
}

impl SessionClipboard {
    /// 建立本机剪贴板监听。失败只影响剪贴板，不影响画面与键鼠，因此返回 `None` 让调用方继续连接。
    pub(crate) fn new() -> Option<Self> {
        let (sender, messages) = mpsc::unbounded_channel();
        let proxy = ChannelClipboardProxy { sender };
        let (ready, started) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("rdp-clipboard".to_owned())
            .spawn(move || clipboard_thread(proxy, ready));
        let thread = match spawned {
            Ok(thread) => thread,
            Err(source) => {
                warn!(error = %source, "起不了剪贴板线程，本次会话不转发剪贴板");
                return None;
            }
        };
        // 等线程把隐藏窗口建好再回来：连接序列随即要挂上剪贴板后端。
        // 线程建窗失败时已经自己退出：这一路会话不带剪贴板。
        let Started {
            native,
            clip,
            thread_id: clipboard_thread,
        } = started.recv().ok().flatten()?;
        Some(Self {
            native,
            messages,
            clip,
            clipboard_thread,
            thread: Some(thread),
        })
    }

    /// 建一个交给 `CLIPRDR` 静态通道的后端：native 后端套一层 [`FilePasteBackend`]，文本照旧，
    /// 文件请求归会话共享的 [`FileClip`]。
    pub(crate) fn build_backend(&self) -> Box<dyn CliprdrBackend> {
        fileclip::file_backend(self.native.build_cliprdr_backend(), Arc::clone(&self.clip))
    }

    /// 会话线程的节拍：本机剪贴板变了就通告远端（见 [`FileClip::announce`]）。
    pub(crate) fn announce(&self, stage: &mut ActiveStage) -> Vec<ActiveStageOutput> {
        encode_announcement(stage, self.clip.announce(false))
    }

    /// 把后端的一条消息翻译成要发给远端的帧。任何一步失败都只记日志：剪贴板坏了不该让画面断掉。
    pub(crate) fn translate(
        &self,
        stage: &mut ActiveStage,
        message: ClipboardMessage,
    ) -> Vec<ActiveStageOutput> {
        // 握手完成之后，本机剪贴板的通告统一由 FileClip::announce 生成：有文件要报文件组，
        // 否则报全部格式。native 后端这时候递来的通用清单只当「再通告一次」的信号——
        // 它不带文件组，照发出去会把刚报给远端的文件清单盖掉。
        // 握手还没完成（第一份清单），或本机剪贴板此刻正被别的程序锁着，仍按后端递来的原样发。
        if let ClipboardMessage::SendInitiateCopy(_) = message {
            if self.clip.is_ready() {
                match self.clip.announce(true) {
                    Action::Locked => {}
                    action => return encode_announcement(stage, action),
                }
            }
        }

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
                    // 取数等满 10 秒也没有远端的回音：本机剪贴板上那份远端内容已经贴不出来。
                    // 留着它，别的程序每来取一次就要再卡 10 秒——让剪贴板线程把它放开。
                    if is_render_timeout(source.as_ref()) {
                        self.post_to_thread(WM_CLIPBOARD_THREAD_RELEASE);
                    }
                    warn!(error = %source, "本机剪贴板后端报错");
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

    /// 等后端下一条消息；`None` 表示通道已关闭。没有本机监听时永远等待，用来把 `select!` 里的
    /// 剪贴板分支整条关掉。
    ///
    /// 通道关闭说明剪贴板线程已经没了：这时顺手把监听整条关掉，否则这一支永远「就绪」，
    /// 会话循环会空转。
    ///
    /// 这里刻意只取消息、不碰 [`ActiveStage`]：`select!` 里未中选分支的借用会活到选中分支执行完，
    /// 若在 future 里就借走 `stage`，收包分支和指令分支都编译不过。
    pub(crate) async fn next_message(clipboard: &mut Option<Self>) -> Option<ClipboardMessage> {
        let message = match clipboard {
            Some(clipboard) => clipboard.messages.recv().await,
            None => std::future::pending().await,
        };
        if message.is_none() {
            warn!("剪贴板线程已退出，本路会话不再转发剪贴板");
            *clipboard = None;
        }
        message
    }

    /// 测试用：投停止消息并等剪贴板线程收尾退出。
    #[cfg(test)]
    fn stop_and_join(mut self) {
        self.post_to_thread(WM_CLIPBOARD_THREAD_STOP);
        // 先把线程句柄取走再丢掉其余字段：Drop 看到句柄没了，不会再投一次。
        let thread = self.thread.take();
        drop(self);
        if let Some(thread) = thread {
            let _ = thread.join();
        }
    }

    /// 往剪贴板线程的消息队列投一条控制消息。线程已经退出（建窗失败后自己收尾）就不投：
    /// 线程号之后可能分给别的线程。
    fn post_to_thread(&self, message: u32) {
        if self.thread.as_ref().is_none_or(JoinHandle::is_finished) {
            return;
        }
        // SAFETY: 只往指定线程的消息队列投递；投不进去（线程正在退出）也无需处理。
        let _ = unsafe { PostThreadMessageW(self.clipboard_thread, message, WPARAM(0), LPARAM(0)) };
    }
}

impl Drop for SessionClipboard {
    fn drop(&mut self) {
        // 会话结束：通知剪贴板线程收尾退出。它若正等在一次取数的回音上，要等那一次超时
        // （10 秒）之后才会看到停止消息，所以这里不等它。
        self.post_to_thread(WM_CLIPBOARD_THREAD_STOP);
    }
}

/// 剪贴板线程建好隐藏窗口后交回来的东西。
struct Started {
    native: Box<dyn CliprdrBackendFactory + Send>,
    clip: Arc<FileClip>,
    thread_id: u32,
}

/// 剪贴板线程：建隐藏窗口，跑消息循环，直到收到停止消息。
///
/// native 后端的事件处理全挂在这个隐藏窗口的子类化过程里（`WM_CLIPBOARDUPDATE`、
/// `WM_RENDERFORMAT`、重试用的 `WM_TIMER`），这条线程必须一直取消息它们才会发生。
fn clipboard_thread(proxy: ChannelClipboardProxy, ready: std::sync::mpsc::Sender<Option<Started>>) {
    let watch = {
        let _guard = create_lock();
        match ironrdp_cliprdr_native::WinClipboard::new(proxy.clone()) {
            Ok(watch) => watch,
            Err(source) => {
                warn!(error = %source, "本机剪贴板不可用，本次会话不转发剪贴板");
                let _ = ready.send(None);
                return;
            }
        }
    };
    // FileClip 要在隐藏窗口所在的线程上建：它靠「本机剪贴板的属主是不是这条线程」识别远端镜像。
    let clip = Arc::new(FileClip::new(proxy));
    let started = Started {
        native: watch.backend_factory(),
        clip,
        thread_id: thread_id(),
    };
    if ready.send(Some(started)).is_err() {
        // 会话这一头已经不要了：直接收尾退出。
        drop(watch);
        return;
    }

    loop {
        // SAFETY: 不带句柄、无限等待：只在「队列里有消息」时返回；本线程没有消息队列时返回 WAIT_FAILED。
        let woken = unsafe {
            MsgWaitForMultipleObjectsEx(None, u32::MAX, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
        };
        if woken == WAIT_FAILED {
            break;
        }
        // 会话线程投来的控制消息优先于队列里的其它消息。
        // SAFETY: 只查看本线程队列里这两种消息；取到即丢（它们不派发给任何窗口）。
        let mut message = MSG::default();
        let control = unsafe {
            PeekMessageW(
                &mut message,
                None,
                WM_CLIPBOARD_THREAD_STOP,
                WM_CLIPBOARD_THREAD_RELEASE,
                PM_REMOVE,
            )
            .as_bool()
        };
        match (control, message.message) {
            (true, WM_CLIPBOARD_THREAD_STOP) => break,
            (true, WM_CLIPBOARD_THREAD_RELEASE) => release_remote_clipboard(),
            _ => {}
        }
        if !dispatch_pending() {
            break;
        }
    }

    drop(watch);
    release_remote_clipboard();
}

/// 当前线程的线程号。
fn thread_id() -> u32 {
    // SAFETY: 只读取当前线程的线程号。
    unsafe { GetCurrentThreadId() }
}

/// 取空本线程的消息队列。返回 `false` 表示途中收到了停止消息：剩下的消息不再派发。
fn dispatch_pending() -> bool {
    let mut message = MSG::default();
    // SAFETY: 只处理本线程自己的隐藏窗口与线程消息；`PeekMessageW` 不阻塞，`DispatchMessageW` 处理完即返回。
    unsafe {
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            // native 后端靠线程的「最后错误」判断成败：延迟渲染登记成功时函数照样返回空句柄，
            // 只有错误码非零才算失败。而线程上更早的调用会留下陈旧的错误码（实测是
            // ERROR_INVALID_HANDLE），成功的登记被当成失败，同一份清单里排在后面的格式就不再登记。
            // 每派发一条消息之前先把错误码清零。
            SetLastError(WIN32_ERROR(0));
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);

            // 一条消息的处理可能要停下来等远端的回音（最长 10 秒）。这期间排上队的取数请求不再处理：
            // 如果会话已经结束，等下去只是让来取数的程序多卡几次。
            // SAFETY: 只查看本线程队列里的停止消息，取到即丢。
            if PeekMessageW(
                &mut message,
                None,
                WM_CLIPBOARD_THREAD_STOP,
                WM_CLIPBOARD_THREAD_STOP,
                PM_REMOVE,
            )
            .as_bool()
            {
                return false;
            }
        }
    }
    true
}

/// 放开本机剪贴板上的远端内容时，剪贴板被别的程序占着最多等这么久。
const RELEASE_PATIENCE: Duration = Duration::from_millis(1_000);
/// 上面等着的时候，隔多久再看一眼剪贴板。
const RELEASE_RETRY: Duration = Duration::from_millis(10);

/// 放开本机剪贴板上的远端内容：如果它还挂着「远端内容的延迟渲染」（属主是本线程的隐藏窗口），
/// 就清空。会话结束时，以及远端迟迟不回数据之后调用。
///
/// 这些格式再没有谁能（及时）渲染出来。留着它们，别的程序一粘贴就要等到超时；
/// 清空之后粘贴只是没内容，不会卡。
///
/// 本机只要有程序盯着剪贴板（输入法、剪贴板历史……），内容一变它就来读，读的时候占着剪贴板。
/// 只试一次的话，正好撞上就永远放不开了，所以等一等、多试几次。
fn release_remote_clipboard() {
    let deadline = Instant::now() + RELEASE_PATIENCE;
    loop {
        // SAFETY: 这两个调用都只是查询属主与线程号，没有前置条件。
        let mirror_is_ours = unsafe {
            GetClipboardOwner()
                .is_ok_and(|owner| GetWindowThreadProcessId(owner, None) == GetCurrentThreadId())
        };
        if !mirror_is_ours {
            // 属主已经换了人：内容被别的程序整个换掉了，没有要放开的东西。
            return;
        }
        // SAFETY: Open/Empty/Close 成对。
        match unsafe { OpenClipboard(None) } {
            Ok(()) => {
                // SAFETY: 上面刚打开的剪贴板。
                unsafe {
                    let _ = EmptyClipboard();
                    let _ = CloseClipboard();
                }
                debug!("已放开本机剪贴板上的远端内容");
                return;
            }
            Err(_) if Instant::now() < deadline => std::thread::sleep(RELEASE_RETRY),
            Err(error) => {
                warn!(%error, "本机剪贴板一直被别的程序占着，远端内容的镜像没能放开");
                return;
            }
        }
    }
}

/// 把 [`FileClip::announce`] 的结论变成要发给远端的帧。
fn encode_announcement(stage: &mut ActiveStage, action: Action) -> Vec<ActiveStageOutput> {
    let Some(client) = stage.get_svc_processor_mut::<CliprdrClient>() else {
        return Vec::new();
    };
    let encoded = match action {
        Action::Files(files) => client.initiate_file_copy(files),
        Action::Formats(formats) => client.initiate_copy(&formats),
        Action::Nothing | Action::Locked => return Vec::new(),
    };
    match encoded {
        Ok(messages) => encode(stage, messages),
        Err(source) => {
            warn!(error = %source, "剪贴板格式清单无法编码");
            Vec::new()
        }
    }
}

/// 这条后端报错是不是「等远端数据超时」。
fn is_render_timeout(source: &dyn ClipboardError) -> bool {
    // 后端把错误类型擦掉了，也没有留下向下转型的入口，只能按变体名比对。
    format!("{source:?}") == "DataReceiveTimeout"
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
        let proxy = ChannelClipboardProxy { sender };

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

    /// 只有「等远端数据超时」才放开本机剪贴板上的远端内容：别的错误（比如剪贴板一时被占）
    /// 过去之后，那份内容仍然贴得出来。
    #[test]
    fn only_a_render_timeout_releases_the_remote_clipboard() {
        use ironrdp_cliprdr_native::WinCliprdrError;

        assert!(is_render_timeout(&WinCliprdrError::DataReceiveTimeout));
        assert!(!is_render_timeout(&WinCliprdrError::ClipboardOpen));
        assert!(!is_render_timeout(&WinCliprdrError::Alloc));
    }
}
