//! 动真剪贴板的集成测试。默认 `#[ignore]`：用例会改写运行测试这台机器的剪贴板。
//!
//! 运行：`cargo test -p rdp_wall_rdp --lib live_tests -- --ignored --test-threads=1`
//!
//! 每个用例开始时把剪贴板上每一种「全局内存」格式原样拷一份，结束时放回去。位图、图元文件这类
//! 句柄型格式拷不了，遇到就中止用例，不动用户的剪贴板。

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use ironrdp::cliprdr::backend::{ClipboardMessage, CliprdrBackend};
use ironrdp::cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardFormatName, ClipboardGeneralCapabilityFlags,
    FileContentsFlags, FileContentsRequest, FormatDataResponse,
};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData, GetClipboardOwner,
    OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
use windows::core::w;

use super::SessionClipboard;
use super::fileclip::{Action, publish_files_to_clipboard};

/// Windows 标准剪贴板格式编号：文本、文件列表。
const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;

/// 不是全局内存的标准格式：位图、图元文件、调色板、OwnerDisplay。
const HANDLE_FORMATS: [u32; 8] = [2, 3, 9, 14, 0x0080, 0x0082, 0x0083, 0x008E];

/// 测试扮演远端时回应的内容。
const REMOTE_TEXT: &str = "来自远端的文字";
const REMOTE_HTML_BODY: &[u8] = b"<b>from remote</b>";

/// 真剪贴板同一时刻只能有一个用例在用。
static SERIAL: Mutex<()> = Mutex::new(());

/// 真剪贴板的一份快照，Drop 时放回去。
struct Snapshot {
    saved: Vec<(u32, Vec<u8>)>,
}

impl Snapshot {
    fn take() -> Self {
        open_with_retry("为快照打开剪贴板").expect("打开剪贴板做快照");
        // SAFETY: 调用方持有打开的剪贴板；每个句柄按全局内存读出一份副本，读完即解锁。
        unsafe {
            let mut wanted = Vec::new();
            let mut raw = EnumClipboardFormats(0);
            while raw != 0 {
                assert!(
                    !HANDLE_FORMATS.contains(&raw),
                    "剪贴板上有位图 / 图元文件这类句柄格式（{raw}），快照不了，中止用例（剪贴板未改动）"
                );
                wanted.push(raw);
                raw = EnumClipboardFormats(raw);
            }

            let mut saved = Vec::new();
            for format in wanted {
                let Ok(data) = GetClipboardData(format) else {
                    continue;
                };
                let memory = HGLOBAL(data.0);
                let size = GlobalSize(memory);
                if size == 0 {
                    continue;
                }
                let locked = GlobalLock(memory);
                assert!(!locked.is_null(), "格式 {format} 加锁失败");
                let bytes = std::slice::from_raw_parts(locked.cast::<u8>(), size).to_vec();
                let _ = GlobalUnlock(memory);
                saved.push((format, bytes));
            }
            let _ = CloseClipboard();
            Self { saved }
        }
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        if open_with_retry("为还原打开剪贴板").is_err() {
            eprintln!(
                "还原剪贴板失败：打不开剪贴板，原有 {} 种格式没能放回去",
                self.saved.len()
            );
            return;
        }
        // SAFETY: 调用方持有打开的剪贴板；每块内存在交给系统之前完成写入，交给系统之后不再触碰。
        unsafe {
            let _ = EmptyClipboard();
            for (format, bytes) in &self.saved {
                let Ok(memory) = GlobalAlloc(GMEM_MOVEABLE, bytes.len()) else {
                    continue;
                };
                let locked = GlobalLock(memory);
                if locked.is_null() {
                    let _ = GlobalFree(Some(memory));
                    continue;
                }
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), locked.cast::<u8>(), bytes.len());
                let _ = GlobalUnlock(memory);
                if SetClipboardData(*format, Some(HANDLE(memory.0))).is_err() {
                    let _ = GlobalFree(Some(memory));
                }
            }
            let _ = CloseClipboard();
        }
    }
}

/// 打开剪贴板，被占着时稍等重试（最多五秒）；返回最后一次的错误。
fn open_with_retry(why: &str) -> Result<(), windows::core::Error> {
    for attempt in 0..1_000 {
        // SAFETY: 失败时剪贴板没有被打开，无需关闭。
        if let Err(error) = unsafe { OpenClipboard(None) } {
            if attempt == 999 {
                eprintln!("{why}失败：{error}");
                return Err(error);
            }
            std::thread::sleep(Duration::from_millis(5));
        } else {
            return Ok(());
        }
    }
    unreachable!("循环只会从 return 退出")
}

/// 此刻剪贴板上的格式清单；被占着打不开时为 `None`。
fn formats_now() -> Option<Vec<u32>> {
    // SAFETY: Open/Close 成对，只枚举格式编号。
    unsafe {
        OpenClipboard(None).ok()?;
        let mut formats = Vec::new();
        let mut raw = EnumClipboardFormats(0);
        while raw != 0 {
            formats.push(raw);
            raw = EnumClipboardFormats(raw);
        }
        let _ = CloseClipboard();
        Some(formats)
    }
}

/// 此刻剪贴板属主窗口所在的线程；剪贴板没有属主时为 `None`。
fn owner_thread() -> Option<u32> {
    // SAFETY: 两个调用都只是查询。
    unsafe {
        GetClipboardOwner()
            .ok()
            .map(|owner| GetWindowThreadProcessId(owner, None))
    }
}

/// 「HTML Format」在本机的格式编号。
fn html_format() -> u32 {
    // SAFETY: 只是登记 / 查询一个格式名，没有前置条件。
    unsafe { RegisterClipboardFormatW(w!("HTML Format")) }
}

/// 此刻剪贴板 CF_HDROP 里的文件清单。调用方必须已经打开剪贴板。
fn dropped_paths() -> Vec<PathBuf> {
    // SAFETY: 调用方持有打开的剪贴板；HDROP 在关闭前有效，路径在返回前已拷出。
    unsafe {
        let data = GetClipboardData(CF_HDROP).expect("读取 CF_HDROP");
        let hdrop = HDROP(data.0);
        let count = DragQueryFileW(hdrop, u32::MAX, None);
        (0..count)
            .filter_map(|index| {
                let needed = DragQueryFileW(hdrop, index, None) as usize;
                let mut buffer = vec![0u16; needed + 1];
                let written = DragQueryFileW(hdrop, index, Some(&mut buffer)) as usize;
                (written > 0).then(|| PathBuf::from(String::from_utf16_lossy(&buffer[..written])))
            })
            .collect()
    }
}

/// 此刻剪贴板上的文本。`Err` 是打不开剪贴板（被别的程序占着）；`Ok(None)` 是剪贴板上没有
/// 可读的文本。
///
/// 数据是延迟渲染时，这一次调用会一直阻塞到属主把它渲染出来——这正是「别的程序来粘贴」时发生的事。
fn read_unicode_text() -> Result<Option<String>, windows::core::Error> {
    // SAFETY: Open/Close 成对；文本在关闭前已拷出。
    unsafe {
        OpenClipboard(None)?;
        let data = match GetClipboardData(CF_UNICODETEXT) {
            Ok(data) => data,
            Err(_) => {
                let _ = CloseClipboard();
                return Ok(None);
            }
        };
        let memory = HGLOBAL(data.0);
        let locked = GlobalLock(memory);
        assert!(!locked.is_null(), "文本加锁失败");
        let units = std::slice::from_raw_parts(locked.cast::<u16>(), GlobalSize(memory) / 2);
        let end = units
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(units.len());
        let text = String::from_utf16_lossy(&units[..end]);
        let _ = GlobalUnlock(memory);
        let _ = CloseClipboard();
        Ok(Some(text))
    }
}

fn scratch_file(name: &str, content: &[u8]) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/rdp-clip-scratch");
    std::fs::create_dir_all(&root).expect("建暂存目录");
    let path = root.join(format!("rdp_clip_live_{name}"));
    std::fs::write(&path, content).expect("写入测试文件");
    path
}

/// 扮演「会话循环 + 远端」：把剪贴板线程发来的取数请求逐条答掉。
///
/// 取数请求之外的任何消息都算失败——后端的报错会在这里现形。
fn answer_paste_requests(clipboard: &mut SessionClipboard, backend: &mut dyn CliprdrBackend) {
    while let Ok(message) = clipboard.messages.try_recv() {
        let ClipboardMessage::SendInitiatePaste(format) = message else {
            panic!("剪贴板线程发来了取数请求之外的消息：{message:?}");
        };
        // 文本按协议约定以 ` ` 结尾（和真实远端发来的一样）。
        let response = if format == ClipboardFormatId::CF_UNICODETEXT {
            FormatDataResponse::new_unicode_string(REMOTE_TEXT)
        } else if format.value() == html_format() {
            FormatDataResponse::new_data(REMOTE_HTML_BODY)
        } else {
            panic!("远端没有通告过的格式：{format:?}");
        };
        backend.on_format_data_response(response);
    }
}

/// 一边回答取数请求，一边等条件成立（最多五秒）。
///
/// 本机只要有程序盯着剪贴板（输入法、剪贴板历史……），内容一变它就会来取；来取的时候剪贴板
/// 被它占着，别的线程打不开。所以读剪贴板的条件必须和回答取数请求交替进行。
fn settle(
    what: &str,
    clipboard: &mut SessionClipboard,
    backend: &mut dyn CliprdrBackend,
    mut ready: impl FnMut(&mut SessionClipboard) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        answer_paste_requests(clipboard, backend);
        if ready(clipboard) {
            return;
        }
        assert!(Instant::now() < deadline, "等不到：{what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 等到条件成立，最多三秒。
fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !ready() {
        if Instant::now() > deadline {
            panic!("等不到：{what}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 用例里的剪贴板线程。
///
/// 无论用例怎么结束（包括断言失败），都先让线程收尾退出，再轮到外层的 [`Snapshot`] 还原剪贴板：
/// 线程还活着的时候，本机剪贴板上的远端内容会让来取的程序卡住，还原就打不开剪贴板。
struct Watch(Option<SessionClipboard>);

impl Watch {
    fn start() -> Self {
        Self(Some(SessionClipboard::new().expect("起剪贴板线程")))
    }
}

impl std::ops::Deref for Watch {
    type Target = SessionClipboard;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("线程已经收尾")
    }
}

impl std::ops::DerefMut for Watch {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut().expect("线程已经收尾")
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        if let Some(clipboard) = self.0.take() {
            clipboard.stop_and_join();
        }
    }
}

/// 把协商与握手走到「可以通告」：远端支持文件流，并确认了第一份格式清单。
fn ready_for_files(backend: &mut dyn CliprdrBackend) {
    backend.on_process_negotiated_capabilities(
        ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED,
    );
    backend.on_ready();
}

/// 「按快捷键死机」的根因在 threading：远端内容在本机剪贴板上是延迟渲染，谁来取，隐藏窗口所在的
/// 线程就得停下来等会话循环去远端取数。
///
/// 这里扮演远端，断言三件事：清单里的每一种格式都登记上了延迟渲染；取数请求立刻到达会话这一头，
/// 远端一回数据，来取的程序就拿到内容；会话结束后，本机剪贴板上的远端内容被放开。
#[test]
#[ignore = "会改写本机剪贴板"]
fn remote_content_is_served_across_threads_and_released_afterwards() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let _snapshot = Snapshot::take();
    let mut clipboard = Watch::start();
    let mut backend = clipboard.build_backend();
    let html = html_format();

    // 远端发来格式清单（文字 + 网页）：native 后端把它装成本机剪贴板上的延迟渲染格式。
    backend.on_remote_copy(&[
        ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT),
        ClipboardFormat::new(ClipboardFormatId::new(0xC0DF))
            .with_name(ClipboardFormatName::new("HTML Format".to_owned())),
    ]);

    // 0.9.3 及之前隐藏窗口和会话循环在同一条线程上，取数请求永远到不了会话循环，
    // 来取的程序被卡满 10 秒。清单里排在后面的格式也必须都登记上（见 dispatch_pending）。
    settle(
        "远端内容装上本机剪贴板",
        &mut clipboard,
        backend.as_mut(),
        |_| {
            formats_now()
                .is_some_and(|formats| formats.contains(&CF_UNICODETEXT) && formats.contains(&html))
        },
    );
    assert_eq!(
        owner_thread(),
        Some(clipboard.clipboard_thread),
        "延迟渲染的格式以剪贴板线程上的隐藏窗口为属主"
    );

    // 远端内容的镜像不通告回远端。
    clipboard.clip.mark_ready();
    let mut action = Action::Locked;
    settle(
        "读到本机剪贴板",
        &mut clipboard,
        backend.as_mut(),
        |clipboard| {
            action = clipboard.clip.announce(false);
            action != Action::Locked
        },
    );
    assert_eq!(action, Action::Nothing, "远端内容的镜像不通告回远端");

    // 再从「别的程序」的线程上粘贴一次：数据已经渲染过就直接拿到；没有渲染过，取数请求照样
    // 经会话循环往返一次。无论哪种，都不该等后端那个 10 秒的超时。
    let (finished, done) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let started = Instant::now();
        // 本机只要有程序盯着剪贴板，它占着的那一瞬就打不开：打不开就隔一会儿再读。
        let text = loop {
            match read_unicode_text() {
                Ok(text) => break text,
                Err(error) => {
                    assert!(
                        started.elapsed() < Duration::from_secs(2),
                        "本机程序一直打不开剪贴板：{error}"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        };
        let _ = finished.send((text, started.elapsed()));
    });
    let mut pasted = None;
    settle(
        "本机程序取到远端的文字",
        &mut clipboard,
        backend.as_mut(),
        |_| {
            pasted = done.try_recv().ok();
            pasted.is_some()
        },
    );
    reader.join().expect("取数的线程不该 panic");
    let (text, elapsed) = pasted.expect("取数的线程要报回结果");
    assert_eq!(
        text.as_deref(),
        Some(REMOTE_TEXT),
        "本机程序读到的不是远端的文字"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "取数应在一瞬间完成（后端的超时是 10 秒），实际用了 {elapsed:?}"
    );

    // 会话结束：本机剪贴板上的远端内容要放开，否则别的程序一粘贴又要等超时。
    clipboard.0.take().expect("线程还在").stop_and_join();
    wait_until("会话结束后剪贴板被清空", || {
        formats_now().is_some_and(|formats| formats.is_empty())
    });
}

/// 「拖拽没复制成功」的两段：文件确实写进了本机剪贴板，并且被通告成远端能粘贴的文件组。
#[test]
#[ignore = "会改写本机剪贴板"]
fn dropped_files_are_published_and_announced_as_a_file_group() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let _snapshot = Snapshot::take();
    let path = scratch_file("拖拽.txt", b"hello wall");
    let mut clipboard = Watch::start();
    let mut backend = clipboard.build_backend();
    ready_for_files(backend.as_mut());

    publish_files_to_clipboard(std::slice::from_ref(&path)).expect("把拖入的文件写进剪贴板");

    settle(
        "文件出现在本机剪贴板上",
        &mut clipboard,
        backend.as_mut(),
        |_| formats_now().is_some_and(|formats| formats.contains(&CF_HDROP)),
    );
    open_with_retry("读取文件清单").expect("打开剪贴板");
    // SAFETY: 上面已经打开了剪贴板，读完随手关。
    let paths = unsafe {
        let paths = dropped_paths();
        let _ = CloseClipboard();
        paths
    };
    assert_eq!(paths, vec![path]);

    let mut action = Action::Locked;
    settle(
        "通告拖入的文件",
        &mut clipboard,
        backend.as_mut(),
        |clipboard| {
            action = clipboard.clip.announce(false);
            action != Action::Locked
        },
    );
    let Action::Files(files) = action else {
        panic!("拖入的文件应被通告为文件组，实际是 {action:?}");
    };
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].name, "rdp_clip_live_拖拽.txt");
    assert_eq!(files[0].file_size, Some(10));
    assert_eq!(
        clipboard.clip.announce(false),
        Action::Nothing,
        "同一版剪贴板不重复通告"
    );

    // 远端按下标要文件大小。
    let size = clipboard.clip.chunk(&FileContentsRequest {
        stream_id: 1,
        index: 0,
        flags: FileContentsFlags::SIZE,
        position: 0,
        requested_size: 8,
        data_id: None,
    });
    assert_eq!(size.data_as_size().expect("大小响应"), 10);
}
