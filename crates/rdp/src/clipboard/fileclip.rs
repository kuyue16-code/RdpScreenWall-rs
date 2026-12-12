//! 本机剪贴板的「通告远端」与「文件供数」（MS-RDPECLIP）。
//!
//! 这一层做三件事：
//!
//! - **通告本机剪贴板**：会话线程按节拍查 `GetClipboardSequenceNumber`，变了就把当前内容告诉远端。
//!   剪贴板上有可转发的普通文件时通告文件组（`FileGroupDescriptorW`，远端按文件粘贴）；否则通告
//!   剪贴板上的全部格式（文本 / 图片）。两条路并成一条，远端看到的永远是本机剪贴板的完整现状——
//!   native 后端的通用清单不带文件组，两份各发各的会互相覆盖。
//! - **文件供数**：远端 rdpclip 请求 `FileContentsRequest`（SIZE 要大小、RANGE 要分片）时按
//!   「列表下标 ↔ 本地路径」读盘回包；
//! - **写剪贴板**：界面把拖进窗口的文件放进本机剪贴板（CF_HDROP），之后的通告与供数同上。
//!
//! native 后端（`ironrdp-cliprdr-native`）负责另外两件事：把远端内容装到本机剪贴板上（延迟渲染）、
//! 远端来取文本 / 图片数据。文件相关的回调在它那里是空壳，所以外面套一层装饰器
//! （[`FilePasteBackend`]）：补上能力位，把文件请求接到这里。
//!
//! v1 只转发普通文件：复制文件夹不进通告（混选时只公告其中的文件），远端 → 本地的文件
//! 下载也不做（文本方向已经覆盖日常需要）。

use std::io::{self, Read, Seek as _, SeekFrom};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use ironrdp::cliprdr::backend::{ClipboardMessage, ClipboardMessageProxy, CliprdrBackend};
use ironrdp::cliprdr::pdu::{
    ClipboardFileAttributes, ClipboardFormat, ClipboardFormatId, ClipboardFormatName,
    ClipboardGeneralCapabilityFlags, FileContentsFlags, FileContentsRequest, FileContentsResponse,
    FileDescriptor, FormatDataRequest, FormatDataResponse, LockDataId,
};
use ironrdp::core::impl_as_any;
use tracing::{debug, warn};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
    GetClipboardFormatNameW, GetClipboardOwner, GetClipboardSequenceNumber, OpenClipboard,
    SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalUnlock,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
use windows::core::HRESULT;

use super::ChannelClipboardProxy;

/// Windows 标准剪贴板格式 CF_HDROP 的固定编号（文件列表的句柄格式）。
const CF_HDROP: u32 = 15;

/// 单次通告的文件数上限，与协议层 MAX_FILE_COUNT 同量级即可，真实场景远小于它。
const MAX_FILES: usize = 2_000;

/// [MS-RDPECLIP 2.2.5.2.3.1] cFileName 为 260 个 UTF-16 码元（含 null）。协议层会跳过
/// 超长条目，但那会让「远端请求的下标 ↔ 本地路径」错位，所以通告前自己先滤掉。
/// Windows 文件系统本身的单段上限（255）更严，这条属于纵深防御。
const MAX_NAME_CHARS: usize = 259;

/// 远端单次请求的分片上限。正常 rdpclip 在 8 MiB 以下；更大的值是异常请求，直接拒绝，
/// 免得被当作内存放大攻击的面。
const MAX_CHUNK: u32 = 64 * 1024 * 1024;

/// 会话期间共享的剪贴板通告状态：通告出去的文件清单（路径与描述符同序）＋ 协商进度。
///
/// 建在剪贴板线程上（[`FileClip::new`] 记下当时的线程号），会话线程通过 [`FileClip::announce`]
/// 与 [`FileClip::chunk`] 使用它。
#[derive(Debug)]
pub(crate) struct FileClip {
    proxy: ChannelClipboardProxy,
    /// 最近一次通告的文件清单，顺序即 FileContentsRequest 的 lindex；剪贴板再变化时整体替换。
    paths: Mutex<Vec<PathBuf>>,
    /// 上次读清楚剪贴板时看到的序列号。
    last_sequence: AtomicU32,
    /// 能力协商给了 STREAM_FILECLIP 才通告文件组；server 不支持时文件这条路整条静默。
    stream_fileclip: AtomicBool,
    /// 剪贴板通道握手完成（远端确认了第一份格式清单）。握手有自己的报文顺序，之前不通告。
    ready: AtomicBool,
    /// 剪贴板线程的线程号：native 后端的隐藏窗口只可能住在这条线程上，
    /// 本机剪贴板的属主是不是它，就是「上面是不是远端内容的镜像」的判据。
    clipboard_thread: u32,
}

impl FileClip {
    /// 必须在剪贴板线程上调用：这里记下的线程号就是隐藏窗口所在的线程。
    pub(crate) fn new(proxy: ChannelClipboardProxy) -> Self {
        // SAFETY: 只读取当前线程的线程号。
        let clipboard_thread = unsafe { GetCurrentThreadId() };
        Self {
            proxy,
            paths: Mutex::new(Vec::new()),
            last_sequence: AtomicU32::new(0),
            stream_fileclip: AtomicBool::new(false),
            ready: AtomicBool::new(false),
            clipboard_thread,
        }
    }

    /// 剪贴板通道握手完成：从这一刻起，本机剪贴板的通告由这里统一负责。
    pub(crate) fn mark_ready(&self) {
        self.ready.store(true, Ordering::Relaxed);
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Relaxed)
    }

    /// 看一眼本机剪贴板，有变化就给出要通告给远端的内容。会话线程每个节拍调用一次。
    ///
    /// `force` 为真时不看序列号，把现在这一份再通告一遍——native 后端报告本机剪贴板变了
    /// （或远端要求重发清单）时用。
    pub(crate) fn announce(&self, force: bool) -> Action {
        if !self.is_ready() {
            return Action::Nothing;
        }
        // SAFETY: user32 纯查询，无所有权语义。
        let sequence = unsafe { GetClipboardSequenceNumber() };
        // 先不读内容：没变化就不必去开剪贴板（每路会话每拍都会走到这里）。
        if sequence == 0 || (!force && self.last_sequence.load(Ordering::Relaxed) == sequence) {
            return Action::Nothing;
        }

        let Some(snapshot) = read_local_clipboard(self.clipboard_thread) else {
            // 剪贴板被别的进程锁着：序列号不推进，下一拍重试。读失败也记账的话，这次复制就
            // 永远等不到下一次「变化」——「本机 Ctrl+C 文件，远端贴不出来」的根因之一。
            return Action::Locked;
        };
        self.last_sequence.store(sequence, Ordering::Relaxed);

        match announce_contents(
            Some(&snapshot),
            self.stream_fileclip.load(Ordering::Relaxed),
        ) {
            Action::Files(files) => {
                debug!(count = files.len(), "本机剪贴板里有文件，向远端通告文件组");
                // 清单与通告同序替换：远端按下标来要文件时，拿到的就是它刚看到的那一个。
                *self.lock_paths() = snapshot.files.into_iter().map(|file| file.path).collect();
                Action::Files(files)
            }
            Action::Formats(formats) => {
                debug!(count = formats.len(), "本机剪贴板变化，向远端通告格式清单");
                // 这一份不含可转发的文件：旧清单作废，远端再按旧下标来要文件时回错误，
                // 而不是给它别的文件。
                *self.lock_paths() = Vec::new();
                Action::Formats(formats)
            }
            other => other,
        }
    }

    /// 远端请求文件内容：读盘并回包。任何一步失败都回错误响应——远端粘贴框会报
    /// 失败，但会话不受影响。
    pub(crate) fn serve(&self, request: FileContentsRequest) {
        let response = self.chunk(&request);
        self.proxy
            .send_clipboard_message(ClipboardMessage::SendFileContentsResponse(response));
    }

    /// 响应一条 FileContentsRequest（拆出来便于单测，不碰代理）。
    pub(crate) fn chunk(&self, request: &FileContentsRequest) -> FileContentsResponse<'static> {
        let Some(path) = self.path_of(request.index) else {
            warn!(index = request.index, "远端请求的文件不在通告清单里");
            return FileContentsResponse::new_error(request.stream_id);
        };
        if request.flags.contains(FileContentsFlags::SIZE) {
            return match std::fs::metadata(&path) {
                Ok(metadata) => {
                    FileContentsResponse::new_size_response(request.stream_id, metadata.len())
                }
                Err(source) => {
                    warn!(path = %path.display(), error = %source, "读文件大小失败");
                    FileContentsResponse::new_error(request.stream_id)
                }
            };
        }
        match read_range(&path, request.position, request.requested_size) {
            Ok(data) => FileContentsResponse::new_data_response(request.stream_id, data),
            Err(source) => {
                warn!(path = %path.display(), error = %source, "读文件分片失败");
                FileContentsResponse::new_error(request.stream_id)
            }
        }
    }

    fn path_of(&self, index: i32) -> Option<PathBuf> {
        let index = usize::try_from(index).ok()?;
        self.lock_paths().get(index).cloned()
    }

    /// 锁被 panic 污染也照常取用：路径清单坏了最多让一次粘贴失败，不该卡住会话。
    fn lock_paths(&self) -> std::sync::MutexGuard<'_, Vec<PathBuf>> {
        self.paths
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// [`FileClip::announce`] 的结论：这一拍把什么通告给远端。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Action {
    /// 没有要通告的：剪贴板没变，或者上面是远端内容的镜像。
    Nothing,
    /// 剪贴板被别的程序锁着，读不到内容：这一拍作罢，下一拍重来。
    Locked,
    /// 有可转发的文件：通告文件组，远端按文件粘贴。
    Files(Vec<FileDescriptor>),
    /// 文本 / 图片，或文件里没有可转发的普通文件：通告剪贴板上的全部格式。
    Formats(Vec<ClipboardFormat>),
}

/// 本机剪贴板此刻的内容 → 要通告给远端的内容。
///
/// `local` 为 `None` 表示剪贴板被锁着、读不到。
fn announce_contents(local: Option<&LocalClipboard>, file_streams: bool) -> Action {
    let Some(local) = local else {
        return Action::Locked;
    };
    // 属主是剪贴板线程上的窗口 = 远端内容的延迟渲染镜像（native 后端装上去的）。
    // 把它通告回远端，远端会把自己刚复制的东西再当成我们发来的清单处理一遍。
    if local.mirrors_remote {
        return Action::Nothing;
    }
    if file_streams && !local.files.is_empty() {
        return Action::Files(
            local
                .files
                .iter()
                .map(|file| file.descriptor.clone())
                .collect(),
        );
    }
    // 文字、图片，以及没有可转发普通文件的文件列表（只有文件夹，或远端不支持文件流）：
    // 一律通告剪贴板上的全部格式。
    Action::Formats(local.formats.clone())
}

/// 本机剪贴板某一刻的内容。
struct LocalClipboard {
    /// CF_HDROP 里可转发的普通文件，顺序即通告顺序。
    files: Vec<CopiedFile>,
    /// 剪贴板上的全部格式（有 CF_UNICODETEXT 时去掉两种 ANSI 文本）。
    formats: Vec<ClipboardFormat>,
    /// 属主是剪贴板线程上的窗口：这是 native 后端为远端内容装的延迟渲染镜像。
    mirrors_remote: bool,
}

/// 读一份本机剪贴板的现状。剪贴板被别人锁着时返回 `None`，调用方下一拍重试。
fn read_local_clipboard(mirror_thread: u32) -> Option<LocalClipboard> {
    // 剪贴板只在一瞬间打开：路径清单、格式名拷出来就关，查文件属性放到关闭之后——
    // 开着的时候别的程序（含界面线程）都打不开剪贴板。
    // SAFETY: Open/Close 成对；清单里的字符串与格式名在 Close 前已拷出。属主查询只读窗口归属。
    unsafe {
        OpenClipboard(None).ok()?;
        let paths = query_hdrop();
        let formats = local_formats();
        let mirrors_remote = GetClipboardOwner()
            .is_ok_and(|owner| GetWindowThreadProcessId(owner, None) == mirror_thread);
        let _ = CloseClipboard();
        Some(LocalClipboard {
            files: copy_candidates(paths),
            formats,
            mirrors_remote,
        })
    }
}

// 剪贴板上的全部格式。非标准格式带上名字（`FileGroupDescriptorW`、`PNG` 这类靠名字对上）。
///
/// 调用方必须已经打开剪贴板。
fn local_formats() -> Vec<ClipboardFormat> {
    let mut formats = Vec::new();
    let mut name = [0u16; 256];
    // SAFETY: 调用方持有打开的剪贴板；传给 Win32 的缓冲区长度就是切片长度；格式名在返回前已拷出。
    unsafe {
        let mut raw = EnumClipboardFormats(0);
        while raw != 0 {
            let id = ClipboardFormatId::new(raw);
            let mut format = ClipboardFormat::new(id);
            if !id.is_standard() {
                // 返回值是不含 null 的码元数，0 表示取不到名字。
                let read = GetClipboardFormatNameW(raw, &mut name).max(0) as usize;
                if read != 0 {
                    format = format.with_name(ClipboardFormatName::new(String::from_utf16_lossy(
                        &name[..read],
                    )));
                }
            }
            formats.push(format);
            raw = EnumClipboardFormats(raw);
        }
    }
    prefer_unicode_text(formats)
}

/// 有 CF_UNICODETEXT 时去掉 CF_TEXT / CF_OEMTEXT（与 native 后端同一规则）：远端若挑中 ANSI
/// 文本，取回去的是系统转码的版本，中文会变成问号。
fn prefer_unicode_text(formats: Vec<ClipboardFormat>) -> Vec<ClipboardFormat> {
    let has_unicode = formats
        .iter()
        .any(|format| format.id() == ClipboardFormatId::CF_UNICODETEXT);
    if !has_unicode {
        return formats;
    }
    formats
        .into_iter()
        .filter(|format| {
            !matches!(
                format.id(),
                ClipboardFormatId::CF_TEXT | ClipboardFormatId::CF_OEMTEXT
            )
        })
        .collect()
}

/// 给 native 后端套上文件能力：文本部分照旧，文件请求归会话共享的 [`FileClip`]。
pub(crate) fn file_backend(
    native: Box<dyn CliprdrBackend>,
    clip: Arc<FileClip>,
) -> Box<dyn CliprdrBackend> {
    Box::new(FilePasteBackend {
        inner: native,
        clip,
    })
}

#[derive(Debug)]
struct FilePasteBackend {
    inner: Box<dyn CliprdrBackend>,
    clip: Arc<FileClip>,
}

impl_as_any!(FilePasteBackend);

impl CliprdrBackend for FilePasteBackend {
    fn temporary_directory(&self) -> &str {
        self.inner.temporary_directory()
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        // 文件流 + 锁 + 大文件支持：这是远端 rdpclip 肯走文件粘贴通道的前提，
        // native 报的是空能力，在这里补上。FILECLIP_NO_FILE_PATHS 刻意不开——我们要带文件名。
        self.inner.client_capabilities()
            | ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
            | ClipboardGeneralCapabilityFlags::CAN_LOCK_CLIPDATA
            | ClipboardGeneralCapabilityFlags::HUGE_FILE_SUPPORT_ENABLED
    }

    fn on_ready(&mut self) {
        self.clip.mark_ready();
        self.inner.on_ready();
    }

    fn on_request_format_list(&mut self) {
        self.inner.on_request_format_list();
    }

    fn on_process_negotiated_capabilities(
        &mut self,
        capabilities: ClipboardGeneralCapabilityFlags,
    ) {
        self.clip.stream_fileclip.store(
            capabilities.contains(ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED),
            Ordering::Relaxed,
        );
        self.inner.on_process_negotiated_capabilities(capabilities);
    }

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        self.inner.on_remote_copy(available_formats);
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        self.inner.on_format_data_request(request);
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        self.inner.on_format_data_response(response);
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        // native 的实现是空壳，这一条归我们：读盘 + 回包。
        self.clip.serve(request);
    }

    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        self.inner.on_file_contents_response(response);
    }

    fn on_lock(&mut self, data_id: LockDataId) {
        self.inner.on_lock(data_id);
    }

    fn on_unlock(&mut self, data_id: LockDataId) {
        self.inner.on_unlock(data_id);
    }
}

/// 静态断言：后端要跨线程送到会话里用。
const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<FilePasteBackend>();
};

/// 把一批文件放进本地剪贴板（CF_HDROP）：屏幕拖拽落格后由界面调用，之后的通告与供数
/// 完全走 [`FileClip::announce`] 的既有通路，再补一个 Ctrl+V 就等价于「本地复制 → 远端粘贴」。
/// 写成功后内存归系统所有；下一次 Ctrl+C 自然覆盖它。
///
/// 不在单测里跑真剪贴板：那会动到用户机器上正在用的剪贴板内容。
pub fn publish_files_to_clipboard(paths: &[PathBuf]) -> io::Result<()> {
    if paths.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "文件清单为空"));
    }
    let payload = hdrop_payload(paths);
    // SAFETY: Open/Empty/Set/Close 成对；Set 成功前内存归我们（失败路径 GlobalFree），
    // 成功后所有权移交系统，绝不能再碰。写入发生在 GlobalLock 与 unlock 之间。
    unsafe {
        open_clipboard()?;
        let result = (|| -> io::Result<()> {
            EmptyClipboard().map_err(clipboard_error)?;
            let memory = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, payload.len())
                .map_err(clipboard_error)?;
            let written = (|| -> io::Result<()> {
                let locked = GlobalLock(memory);
                if locked.is_null() {
                    return Err(io::Error::last_os_error());
                }
                std::ptr::copy_nonoverlapping(payload.as_ptr(), locked.cast::<u8>(), payload.len());
                unlock(memory)
            })();
            if let Err(error) = written {
                let _ = GlobalFree(Some(memory));
                return Err(error);
            }
            match SetClipboardData(CF_HDROP, Some(HANDLE(memory.0))) {
                Ok(_) => Ok(()),
                Err(error) => {
                    let _ = GlobalFree(Some(memory));
                    Err(clipboard_error(error))
                }
            }
        })();
        let _ = CloseClipboard();
        result
    }
}

/// 打开剪贴板；被别的线程或进程占着时稍等重试。
///
/// 剪贴板同一时刻只允许一个持有者，而每路会话都在按节拍读它。拖拽落格只此一次机会，
/// 撞上那几微秒不能算失败。
fn open_clipboard() -> io::Result<()> {
    const ATTEMPTS: u32 = 20;
    const WAIT: Duration = Duration::from_millis(5);
    for attempt in 0..ATTEMPTS {
        // SAFETY: 与调用方的 CloseClipboard 成对。
        if unsafe { OpenClipboard(None) }.is_ok() {
            return Ok(());
        }
        if attempt + 1 < ATTEMPTS {
            std::thread::sleep(WAIT);
        }
    }
    // 再开一次只为取到准确的错误信息。
    // SAFETY: 同上；失败时剪贴板没有被打开，无需关闭。
    unsafe { OpenClipboard(None) }.map_err(clipboard_error)
}

/// 解锁 `GlobalAlloc` 出来的内存块。
///
/// `windows` 库把「返回 0」一律折成 `Err`，而 `GlobalUnlock` 在加锁计数**减到 0（也就是解锁
/// 成功）**时恰恰返回 0，此时 `GetLastError` 是 0；只有错误码非零才是真失败。0.9.3 及之前把
/// 这一步的「成功」当成了失败：拖拽落格后内存刚写完就提前退出，剪贴板被清空却什么也没写进去。
fn unlock(memory: HGLOBAL) -> io::Result<()> {
    // SAFETY: 调用方持有这块内存的锁。
    match unsafe { GlobalUnlock(memory) } {
        Ok(()) => Ok(()),
        Err(error) if error.code() == HRESULT(0) => Ok(()),
        Err(error) => Err(clipboard_error(error)),
    }
}

/// HDROP 的内存镜像：20 字节 DROPFILES 头 + 每条路径以 \0 结尾的 UTF-16 + 列表终止 \0。
/// 手写布局而不是绑定的结构体：这段格式的权威是 Win32 文档，与 crates 版本无关。
fn hdrop_payload(paths: &[PathBuf]) -> Vec<u8> {
    let mut payload = [
        20u32.to_le_bytes(), // dwOffset：文件表从第 20 字节开始
        0i32.to_le_bytes(),  // pt.x
        0i32.to_le_bytes(),  // pt.y
        0i32.to_le_bytes(),  // fNC：屏幕坐标无关
        1i32.to_le_bytes(),  // fWide：UTF-16 清单
    ]
    .concat();
    for path in paths {
        for unit in path.to_string_lossy().encode_utf16() {
            payload.extend_from_slice(&unit.to_le_bytes());
        }
        payload.extend_from_slice(&0u16.to_le_bytes());
    }
    payload.extend_from_slice(&0u16.to_le_bytes()); // 多一个 \0 收尾整个列表
    payload
}

/// Win32 错误 → io::Error：文案原样带出，界面上要能看懂是哪一步坏了。
fn clipboard_error(error: windows::core::Error) -> io::Error {
    io::Error::other(error.to_string())
}

/// SAFETY: 调用方持有打开的剪贴板句柄；HDROP 在剪贴板关闭前有效，路径在返回前已拷出。
unsafe fn query_hdrop() -> Vec<PathBuf> {
    unsafe {
        let Ok(handle) = GetClipboardData(CF_HDROP) else {
            return Vec::new();
        };
        if handle.is_invalid() {
            return Vec::new();
        }
        let hdrop = HDROP(handle.0);
        // 传 None 查数量：u32::MAX 是「数一数」的约定值。
        let count = DragQueryFileW(hdrop, u32::MAX, None);
        if count == 0 || count == u32::MAX {
            return Vec::new();
        }
        let mut paths = Vec::with_capacity(count as usize);
        for index in 0..count {
            // 传 None 查长度：返回不含 null 终止符的码元数。
            let needed = DragQueryFileW(hdrop, index, None) as usize;
            if needed == 0 {
                continue;
            }
            let mut buffer = vec![0u16; needed + 1];
            let written = DragQueryFileW(hdrop, index, Some(&mut buffer)) as usize;
            if written == 0 || written > needed {
                continue;
            }
            paths.push(PathBuf::from(String::from_utf16_lossy(&buffer[..written])));
        }
        paths
    }
}

struct CopiedFile {
    path: PathBuf,
    descriptor: FileDescriptor,
}

/// 过滤出可转发的普通文件并生成描述符；返回顺序即通告顺序，也是回包时的下标语义。
fn copy_candidates(paths: Vec<PathBuf>) -> Vec<CopiedFile> {
    let mut files = Vec::new();
    for path in paths {
        if files.len() >= MAX_FILES {
            warn!("剪贴板文件数超过上限，只转发前 {MAX_FILES} 个");
            break;
        }
        let Ok(metadata) = path.metadata() else {
            continue;
        };
        if metadata.is_dir() {
            // v1 不做目录：远端对目录描述符还要求子流协议，等有人需要再补。
            debug!(path = %path.display(), "复制内容含文件夹，暂不转发");
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !name_within_wire_limit(name) {
            warn!(path = %path.display(), "文件名超出协议上限，跳过");
            continue;
        }
        let descriptor = FileDescriptor::new(name.to_owned())
            .with_attributes(ClipboardFileAttributes::from_bits_retain(win_attributes(
                &metadata,
            )))
            .with_file_size(metadata.len())
            .with_last_write_time(win_filetime(&metadata));
        files.push(CopiedFile { path, descriptor });
    }
    files
}

/// 文件名能否进通告：非空且不超协议码元上限。
fn name_within_wire_limit(name: &str) -> bool {
    !name.is_empty() && name.chars().count() <= MAX_NAME_CHARS
}

/// FILE_ATTRIBUTE_* 位：std 的元数据只暴露只读，其余按 NORMAL 报。
fn win_attributes(metadata: &std::fs::Metadata) -> u32 {
    const FILE_ATTRIBUTE_READONLY: u32 = 0x0000_0001;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
    let mut bits = 0;
    if metadata.permissions().readonly() {
        bits |= FILE_ATTRIBUTE_READONLY;
    }
    if bits == 0 {
        bits |= FILE_ATTRIBUTE_NORMAL;
    }
    bits
}

/// FILETIME：自 1601-01-01 起的 100ns 数；UNIX_EPOCH 与它的偏移是常数。
fn win_filetime(metadata: &std::fs::Metadata) -> u64 {
    const UNIX_TO_WIN_EPOCH: u64 = 116_444_736_000_000_000;
    let Ok(modified) = metadata.modified() else {
        return 0;
    };
    match modified.duration_since(UNIX_EPOCH) {
        Ok(span) => UNIX_TO_WIN_EPOCH + span.as_nanos() as u64 / 100,
        Err(err) => UNIX_TO_WIN_EPOCH.saturating_sub(err.duration().as_nanos() as u64 / 100),
    }
}

/// 从 `position` 起读至多 `size` 字节；超出上限视为异常请求。
fn read_range(path: &std::path::Path, position: u64, size: u32) -> io::Result<Vec<u8>> {
    if size > MAX_CHUNK {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "single chunk exceeds 64 MiB limit",
        ));
    }
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(position))?;
    let mut buffer = Vec::new();
    file.take(u64::from(size)).read_to_end(&mut buffer)?;
    Ok(buffer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use tokio::sync::mpsc;

    /// 测试暂存目录：workspace 的 target（gitignore 内、构建必可写）。
    /// 部分受限执行环境里 %TEMP% 对测试进程不可写，这里不用它。
    fn scratch_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/rdp-clip-scratch")
    }

    /// 在暂存目录写一个测试文件，返回路径。
    fn scratch_file(name: &str, content: &[u8]) -> PathBuf {
        let root = scratch_root();
        std::fs::create_dir_all(&root).expect("建暂存目录");
        let path = root.join(format!("rdp_clip_test_{name}"));
        std::fs::write(&path, content).expect("写入测试文件");
        path
    }

    fn clip_with_paths(paths: Vec<PathBuf>) -> FileClip {
        // 代理的接收端就地丢弃：这些用例只验证 chunk() 的纯读盘逻辑。
        let (sender, _receiver) = mpsc::unbounded_channel();
        let clip = FileClip::new(ChannelClipboardProxy { sender });
        *clip.lock_paths() = paths;
        clip
    }

    fn size_request(index: i32) -> FileContentsRequest {
        FileContentsRequest {
            stream_id: 7,
            index,
            flags: FileContentsFlags::SIZE,
            position: 0,
            requested_size: 8,
            data_id: None,
        }
    }

    #[test]
    fn size_request_returns_file_length() {
        let path = scratch_file("size.txt", b"hello world");
        let clip = clip_with_paths(vec![path]);
        let response = clip.chunk(&size_request(0));
        assert!(!response.is_error());
        assert_eq!(response.data_as_size().unwrap(), 11);
    }

    #[test]
    fn range_request_returns_the_byte_slice() {
        let path = scratch_file("range.bin", b"0123456789ABCDEF");
        let clip = clip_with_paths(vec![path]);
        let request = FileContentsRequest {
            stream_id: 1,
            index: 0,
            flags: FileContentsFlags::RANGE,
            position: 10,
            requested_size: 6,
            data_id: None,
        };
        let response = clip.chunk(&request);
        assert!(!response.is_error());
        assert_eq!(response.data(), b"ABCDEF");
    }

    #[test]
    fn index_out_of_the_announced_list_is_an_error() {
        // 越界/负数下标都回错误而不是 panic：清单是通告时的快照，远端可能拿到旧列表。
        let clip = clip_with_paths(vec![PathBuf::from("不存在的文件")]);
        for index in [1, i32::MAX] {
            assert!(
                clip.chunk(&size_request(index)).is_error(),
                "index {index} 要回错误"
            );
        }
    }

    #[test]
    fn oversized_chunk_request_is_rejected_without_reading() {
        let path = scratch_file("oversize.bin", &[7u8; 8]);
        let clip = clip_with_paths(vec![path.clone()]);
        let request = FileContentsRequest {
            stream_id: 3,
            index: 0,
            flags: FileContentsFlags::RANGE,
            position: 0,
            requested_size: MAX_CHUNK + 1,
            data_id: None,
        };
        assert!(clip.chunk(&request).is_error());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn candidates_keep_regular_files_in_order_and_skip_the_rest() {
        let base = scratch_root().join(format!("group_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("a.txt"), b"a").unwrap();
        std::fs::create_dir(base.join("sub")).unwrap();

        let candidates = copy_candidates(vec![
            base.join("sub"),
            base.join("a.txt"),
            base.join("gone.bin"), // 不存在 → metadata 失败跳过
        ]);

        let names: Vec<_> = candidates
            .iter()
            .map(|file| file.descriptor.name.clone())
            .collect();
        assert_eq!(names, vec!["a.txt".to_owned()]);
        let first = &candidates[0].descriptor;
        assert_eq!(first.file_size, Some(1));
        assert!(first.attributes.is_some());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn wire_name_limit_rejects_empty_and_overlong() {
        // Windows 文件系统比协议更早挡住超长名（单段 255），这条滤网是纵深防御，单独测。
        assert!(name_within_wire_limit("a.txt"));
        assert!(name_within_wire_limit(&"x".repeat(MAX_NAME_CHARS)));
        assert!(!name_within_wire_limit(&"x".repeat(MAX_NAME_CHARS + 1)));
        assert!(!name_within_wire_limit(""));
    }

    #[test]
    fn hdrop_payload_is_a_utf16_list_behind_a_20_byte_header() {
        let paths = vec![PathBuf::from("a.txt"), PathBuf::from("报告.txt")];
        let payload = hdrop_payload(&paths);
        assert_eq!(&payload[0..4], &20u32.to_le_bytes(), "dwOffset");
        assert_eq!(&payload[4..16], &[0u8; 12], "pt 与 fNC 都是 0");
        assert_eq!(&payload[16..20], &1i32.to_le_bytes(), "fWide=1");
        let units: Vec<u16> = payload[20..]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        let text = String::from_utf16(&units).expect("合法 UTF-16");
        let mut parts = text.split('\0');
        assert_eq!(parts.next(), Some("a.txt"));
        assert_eq!(parts.next(), Some("报告.txt"));
        assert_eq!(parts.next(), Some(""), "列表以多一个 \\0 收尾");
        // 48 = 20 字节头 + (5 + 6 + 2) 个码元 × 2 字节；多一格就说明写重复了。
        assert_eq!(payload.len(), 48, "整块内存不多不少");
    }

    fn unicode_text() -> ClipboardFormat {
        ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)
    }

    fn text_only() -> LocalClipboard {
        LocalClipboard {
            files: Vec::new(),
            formats: vec![unicode_text()],
            mirrors_remote: false,
        }
    }

    fn with_files() -> LocalClipboard {
        LocalClipboard {
            files: vec![CopiedFile {
                path: PathBuf::from("a.txt"),
                descriptor: FileDescriptor::new("a.txt".to_owned()),
            }],
            ..text_only()
        }
    }

    /// 拖拽落格、本地 Ctrl+C 之后：有可转发的文件就通告文件组——带的是文件描述符，
    /// 远端据此显示文件名与大小。
    #[test]
    fn copied_files_are_announced_as_a_file_group() {
        assert_eq!(
            announce_contents(Some(&with_files()), true),
            Action::Files(vec![FileDescriptor::new("a.txt".to_owned())])
        );
    }

    /// 0.9.3 及之前文字和图片没有可靠的通告路径。现在文本、图片、只有文件夹的文件列表，
    /// 一律通告剪贴板上的全部格式；远端不支持文件流时文件也退回这条路。
    #[test]
    fn text_images_and_folder_only_lists_announce_every_format() {
        assert_eq!(
            announce_contents(Some(&text_only()), true),
            Action::Formats(vec![unicode_text()])
        );
        assert_eq!(
            announce_contents(Some(&with_files()), false),
            Action::Formats(vec![unicode_text()]),
            "远端没协商出文件流：退回普通格式清单"
        );
    }

    /// 剪贴板被锁（v0.8.0 的 bug：读失败也把序列号推进了，之后再也等不到「变化」）。
    /// 读不到内容只是这一拍作罢，调用方不会把它当成「通告过了」。
    #[test]
    fn a_locked_clipboard_is_reported_as_locked() {
        assert_eq!(announce_contents(None, true), Action::Locked);
        assert_eq!(announce_contents(None, false), Action::Locked);
    }

    /// 属主是剪贴板线程上的窗口 = 远端内容的延迟渲染镜像（native 装上去的）。把它通告回远端，
    /// 远端会把自己刚复制的东西再当成我们发来的清单处理一遍。
    #[test]
    fn a_mirror_of_the_remote_clipboard_is_not_announced_back() {
        let mut mirror = text_only();
        mirror.mirrors_remote = true;
        assert_eq!(announce_contents(Some(&mirror), true), Action::Nothing);
        let mut mirror = with_files();
        mirror.mirrors_remote = true;
        assert_eq!(announce_contents(Some(&mirror), true), Action::Nothing);
    }

    /// 握手没完成之前不通告：第一份格式清单必须和 Capabilities、临时目录按顺序一起发。
    #[test]
    fn nothing_is_announced_before_the_channel_is_ready() {
        let (sender, _receiver) = mpsc::unbounded_channel();
        let clip = FileClip::new(ChannelClipboardProxy { sender });
        assert_eq!(clip.announce(false), Action::Nothing);
        assert_eq!(clip.announce(true), Action::Nothing);
        clip.mark_ready();
        assert!(clip.is_ready());
    }

    #[test]
    fn unicode_text_replaces_the_ansi_variants() {
        let formats = vec![
            ClipboardFormat::new(ClipboardFormatId::CF_OEMTEXT),
            ClipboardFormat::new(ClipboardFormatId::CF_TEXT),
            ClipboardFormat::new(ClipboardFormatId::CF_BITMAP),
            ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT),
        ];
        let kept: Vec<_> = prefer_unicode_text(formats)
            .into_iter()
            .map(|format| format.id())
            .collect();
        assert_eq!(
            kept,
            vec![
                ClipboardFormatId::CF_BITMAP,
                ClipboardFormatId::CF_UNICODETEXT
            ]
        );
    }

    /// 只有 ANSI 文本时原样保留：没有更好的选择。
    #[test]
    fn ansi_only_text_is_kept() {
        let formats = vec![
            ClipboardFormat::new(ClipboardFormatId::CF_TEXT),
            ClipboardFormat::new(ClipboardFormatId::CF_OEMTEXT),
        ];
        assert_eq!(prefer_unicode_text(formats).len(), 2);
    }

    /// 0.9.0 – 0.9.3「拖拽没复制成功」的根因：`GlobalUnlock` 把加锁计数减到 0 时返回 0，
    /// `windows` 库把它折成一个错误码为 0 的 `Err`（「操作成功完成。」），写剪贴板的流程在这里提前退出。
    #[test]
    fn unlocking_a_freshly_locked_block_is_a_success() {
        // SAFETY: 分配、加锁、解锁、释放成对，只动这一块自己分配的内存。
        unsafe {
            let memory = GlobalAlloc(GMEM_MOVEABLE, 16).expect("分配全局内存");
            assert!(!GlobalLock(memory).is_null());
            unlock(memory).expect("把加锁计数减到 0 的解锁是成功，不是失败");
            let _ = GlobalFree(Some(memory));
        }
    }
}
