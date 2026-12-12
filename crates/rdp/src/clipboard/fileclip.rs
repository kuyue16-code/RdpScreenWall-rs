//! 文件剪贴板转发（MS-RDPECLIP 文件组）：本地复制文件 → 远端 Ctrl+V 直接粘贴。
//!
//! 方向是「本地 → 远端」：用户在本机桌面 Ctrl+C 文件，切到放大视图 Ctrl+V，远端资源管理器
//! 从我们这里把文件逐块读走。协议状态机（FileGroupDescriptorW 通告、Preferred DropEffect、
//! 描述符的延迟渲染、Lock 快照）都在 `ironrdp-cliprdr` 里；native 后端只做了文本/图片，
//! 文件相关的回调全是空壳，所以在这里套一层装饰器：
//!
//! - 通告：本地剪贴板的变化发生在应用外，native 的监听只会宣布文本格式。会话线程按节拍查
//!   `GetClipboardSequenceNumber`，序列号变了且剪贴板上有 CF_HDROP，就把清单经同一条消息
//!   通道发 `SendInitiateFileCopy`——排在 native 刚发的文本 FormatList 之后，远端最终看到
//!   的就是文件列表；
//! - 供数：远端 rdpclip 请求 `FileContentsRequest`（SIZE 要大小、RANGE 要分片）时按
//!   「列表下标 ↔ 本地路径」读盘回包；
//! - 通告前把目录、超长名等协议层会丢弃的条目先过滤掉，下标对齐由我们自己保证。
//!
//! v1 只转发普通文件：复制文件夹不进通告（混选时只公告其中的文件），远端 → 本地的文件
//! 下载也不做（文本方向已经覆盖日常需要）。

use std::io::{self, Read, Seek as _, SeekFrom};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::UNIX_EPOCH;

use ironrdp::cliprdr::backend::{
    ClipboardMessage, ClipboardMessageProxy, CliprdrBackend, CliprdrBackendFactory,
};
use ironrdp::cliprdr::pdu::{
    ClipboardFileAttributes, ClipboardFormat, ClipboardGeneralCapabilityFlags, FileContentsFlags,
    FileContentsRequest, FileContentsResponse, FileDescriptor, FormatDataRequest,
    FormatDataResponse, LockDataId,
};
use ironrdp::core::impl_as_any;
use tracing::{debug, warn};
use windows::Win32::Foundation::{GlobalFree, HANDLE};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber, OpenClipboard,
    SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalUnlock,
};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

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

/// 会话期间共享的文件剪贴板状态：通告出去的清单（路径与描述符同序）＋ 协商结果。
#[derive(Debug)]
pub(crate) struct FileClip {
    proxy: ChannelClipboardProxy,
    /// 通告顺序即 FileContentsRequest 的 lindex；剪贴板再变化时整体替换。
    paths: Mutex<Vec<PathBuf>>,
    /// 上次看到的剪贴板序列号；0 表示还没成功读到过。
    last_sequence: AtomicU32,
    /// 能力协商给了 STREAM_FILECLIP 才通告；server 不支持时这条路整条静默。
    stream_fileclip: AtomicBool,
}

impl FileClip {
    pub(crate) fn new(proxy: ChannelClipboardProxy) -> Self {
        Self {
            proxy,
            paths: Mutex::new(Vec::new()),
            last_sequence: AtomicU32::new(0),
            stream_fileclip: AtomicBool::new(false),
        }
    }

    /// 每个消息泵节拍调用一次（会话线程上）。
    pub(crate) fn poll(&self) {
        if !self.stream_fileclip.load(Ordering::Relaxed) {
            return;
        }
        // SAFETY: user32 纯查询，无所有权语义；返回 0 表示剪贴板正被别的进程占用，下一拍再看。
        let sequence = unsafe { GetClipboardSequenceNumber() };
        if sequence == 0 || self.last_sequence.load(Ordering::Relaxed) == sequence {
            return;
        }

        let drop_list = read_drop_list();
        let candidates = drop_list
            .as_deref()
            .map(|paths| copy_candidates(paths.to_vec()))
            .unwrap_or_default();
        match poll_action(
            self.last_sequence.load(Ordering::Relaxed),
            sequence,
            drop_list.as_deref(),
            candidates.len(),
        ) {
            // 序列号读不出来或没变化：无事可做。
            PollAction::Nothing => return,
            // 剪贴板被别的进程锁住：不推进序列号，下一拍重试。旧实现在这里先记下序列号
            // 再读，读失败就把这次复制永远吞掉了——「本地 Ctrl+C 文件远端收不到」的根因。
            PollAction::Retry => return,
            // 读到了但没有任何可转发的文件（多半是纯文本复制）：记下即可。
            PollAction::MarkSeen => {
                self.last_sequence.store(sequence, Ordering::Relaxed);
                return;
            }
            PollAction::Announce => self.last_sequence.store(sequence, Ordering::Relaxed),
        }

        let (paths, descriptors): (Vec<PathBuf>, Vec<FileDescriptor>) = candidates
            .into_iter()
            .map(|file| (file.path, file.descriptor))
            .unzip();
        *self.lock_paths() = paths;
        debug!(
            count = descriptors.len(),
            "本地剪贴板复制了文件，向远端通告文件组格式"
        );
        self.proxy
            .send_clipboard_message(ClipboardMessage::SendInitiateFileCopy(descriptors));
    }

    /// 远端请求文件内容：读盘并按协议回包。任何一步失败都回错误响应——远端粘贴框会报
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

/// [`poll_action`] 的结论：这一拍该干什么。
#[derive(Debug, PartialEq, Eq)]
enum PollAction {
    /// 序列号读不出来或没有变化：什么都不做。
    Nothing,
    /// 剪贴板被别的进程锁住：序列号不推进，下一拍重试。
    Retry,
    /// 读到了清单但没有任何可转发的文件：推进序列号，不通告。
    MarkSeen,
    /// 有可转发的文件：推进序列号并向远端通告文件组。
    Announce,
}

/// `FileClip::poll` 每一拍的判定，拆出来才能单测——「复制丢了」的根因就是
/// 读失败也把序列号推进了，之后再没有变化可等。
fn poll_action(
    last_sequence: u32,
    sequence: u32,
    drop_list: Option<&[PathBuf]>,
    candidates: usize,
) -> PollAction {
    if sequence == 0 || last_sequence == sequence {
        return PollAction::Nothing;
    }
    match drop_list {
        None => PollAction::Retry,
        Some(_) if candidates == 0 => PollAction::MarkSeen,
        Some(_) => PollAction::Announce,
    }
}

/// 把 native 后端与文件能力拼成一个后端工厂：产出的后端文本部分照旧，文件请求归 [`FileClip`]。
pub(crate) struct FileClipFactory {
    inner: Box<dyn CliprdrBackendFactory + Send>,
    clip: Arc<FileClip>,
}

impl FileClipFactory {
    pub(crate) fn new(inner: Box<dyn CliprdrBackendFactory + Send>, clip: Arc<FileClip>) -> Self {
        Self { inner, clip }
    }
}

impl CliprdrBackendFactory for FileClipFactory {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        Box::new(FilePasteBackend {
            inner: self.inner.build_cliprdr_backend(),
            clip: Arc::clone(&self.clip),
        })
    }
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
    assert_send::<FileClipFactory>();
    assert_send::<FilePasteBackend>();
};

/// 把一批文件放进本地剪贴板（CF_HDROP）：屏幕拖拽落格后由界面调用，之后的通告与供数
/// 完全走 [`FileClip::poll`] 的既有通路，再补一个 Ctrl+V 就等价于「本地复制 → 远端粘贴」。
/// 写成功后内存归系统所有；下一次 Ctrl+C 自然覆盖它。
///
/// 不在单测里跑真剪贴板：那会动到用户机器上正在用的剪贴板内容。
pub fn publish_files_to_clipboard(paths: &[PathBuf]) -> io::Result<()> {
    if paths.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "文件清单为空"));
    }
    let payload = hdrop_payload(paths);
    // SAFETY: Open/Empty/Set/Close 成对；Set 成功前内存归我们（失败路径 GlobalFree），
    // 成功后所有权移交系统，绝不能再碰。写入发生在 GlobalLock 与 GlobalUnlock 之间。
    unsafe {
        OpenClipboard(None).map_err(clipboard_error)?;
        let result = (|| -> io::Result<()> {
            EmptyClipboard().map_err(clipboard_error)?;
            let memory = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, payload.len())
                .map_err(clipboard_error)?;
            let locked = GlobalLock(memory);
            if locked.is_null() {
                let _ = GlobalFree(Some(memory));
                return Err(io::Error::last_os_error());
            }
            std::ptr::copy_nonoverlapping(payload.as_ptr(), locked.cast::<u8>(), payload.len());
            GlobalUnlock(memory).map_err(clipboard_error)?;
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

/// 读剪贴板上的 CF_HDROP 文件路径清单。剪贴板被别人锁住时返回 `None`，下一拍重试。
fn read_drop_list() -> Option<Vec<PathBuf>> {
    // SAFETY: Open/Close 成对；清单里的字符串在 Close 前已从内存拷出。
    unsafe {
        OpenClipboard(None).ok()?;
        let paths = query_hdrop();
        let _ = CloseClipboard();
        Some(paths)
    }
}

// SAFETY: 调用方持有打开的剪贴板句柄；HDROP 在剪贴板关闭前有效，路径在返回前已拷出。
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

    #[test]
    fn size_request_returns_file_length() {
        let path = scratch_file("size.txt", b"hello world");
        let clip = clip_with_paths(vec![path]);
        let request = FileContentsRequest {
            stream_id: 7,
            index: 0,
            flags: FileContentsFlags::SIZE,
            position: 0,
            requested_size: 8,
            data_id: None,
        };
        let response = clip.chunk(&request);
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
            let request = FileContentsRequest {
                stream_id: 2,
                index,
                flags: FileContentsFlags::RANGE,
                position: 0,
                requested_size: 16,
                data_id: None,
            };
            assert!(clip.chunk(&request).is_error(), "index {index} 要回错误");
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

    /// v0.8.0 的 bug：剪贴板打不开也把序列号推进了，之后再也等不到「变化」。
    /// 现在读失败只重试，读到才记账——复制不会被静默吞掉。
    #[test]
    fn a_locked_clipboard_retries_instead_of_swallowing_the_copy() {
        // 剪贴板被锁（drop_list 为 None）：不推进，下一拍重试。
        assert_eq!(poll_action(41, 42, None, 0), PollAction::Retry);
        // 重试成功后有文件：通告。
        let files = [PathBuf::from("a.txt")];
        assert_eq!(
            poll_action(41, 42, Some(&files), 1),
            PollAction::Announce,
            "读到文件要通告"
        );
        // 纯文本复制（清单为空 / 文件全被过滤）：记下这一版，不通告。
        assert_eq!(poll_action(41, 42, Some(&[]), 0), PollAction::MarkSeen);
        assert_eq!(poll_action(41, 42, Some(&files), 0), PollAction::MarkSeen);
        // 没有变化、或序列号读不出来：什么都不做。
        assert_eq!(poll_action(42, 42, Some(&files), 1), PollAction::Nothing);
        assert_eq!(poll_action(42, 0, None, 0), PollAction::Nothing);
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
}
