//! 会话帧缓冲。
//!
//! IronRDP 把图形更新直接解码进它自己的 `DecodedImage`，并随每次更新报告被改写的矩形。
//! 这里维护一块整帧缓冲：每次发布只把变化的区域从解码画面抄进来，并记下这一帧相对上一帧
//! 变了哪里，界面据此只上传那一块。
//!
//! 缓冲只有一块，会话线程写、界面线程读，靠一把短时持有的锁错开：界面在锁内只抄走变化的
//! 区域，随后就放开，不会让会话线程等整帧拷贝。
//! 只通知「最新一帧」：界面跟不上时旧的通知会被覆盖，会话任务不会因为界面而堆积。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// 帧缓冲的「代际号」计数器。
///
/// 一次重新激活（动态分辨率）会重建 [`FrameBuffer`]，它的帧号从 0 重新开始，而界面记着的却是
/// 上一代的帧号。若只比帧号，界面会以为「这个我见过」或「比我记的还旧」，于是跳过更新——
/// 表现为画面冻住。给每一代配一个号，界面发现代际变了就丢掉旧纹理整幅重建。
static NEXT_EPOCH: AtomicU64 = AtomicU64::new(1);

fn next_epoch() -> u64 {
    NEXT_EPOCH.fetch_add(1, Ordering::Relaxed)
}

/// 整帧同步的最长间隔。
///
/// 变化区域来自协议库的报告。万一哪一次报告不全，漏掉的像素最多这么久就会被整幅画面
/// 重新对齐一遍，这一帧也会按「整幅都变了」告诉界面。
pub const FULL_SYNC_PERIOD: Duration = Duration::from_secs(10);

/// 一帧的 [`Picture::recent`] 覆盖多少帧（含它自己）。
pub const RECENT_FRAMES: usize = 8;

/// 画面里的一块矩形区域，单位是像素；右、下边界不在区域内。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub left: u32,
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
}

impl Region {
    pub const fn new(left: u32, top: u32, right: u32, bottom: u32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    /// 覆盖整个画面的区域。
    pub const fn full(width: u32, height: u32) -> Self {
        Self::new(0, 0, width, height)
    }

    pub const fn width(self) -> u32 {
        self.right.saturating_sub(self.left)
    }

    pub const fn height(self) -> u32 {
        self.bottom.saturating_sub(self.top)
    }

    /// 同时盖住两块区域的最小矩形。
    pub fn union(self, other: Self) -> Self {
        Self::new(
            self.left.min(other.left),
            self.top.min(other.top),
            self.right.max(other.right),
            self.bottom.max(other.bottom),
        )
    }

    /// 裁到 `width` × `height` 的画面之内；裁完什么都不剩时返回 `None`。
    pub fn clip(self, width: u32, height: u32) -> Option<Self> {
        let clipped = Self::new(
            self.left.min(width),
            self.top.min(height),
            self.right.min(width),
            self.bottom.min(height),
        );
        (clipped.width() > 0 && clipped.height() > 0).then_some(clipped)
    }

    /// 是否盖住了整个画面。
    pub fn is_full(self, width: u32, height: u32) -> bool {
        self == Self::full(width, height)
    }

    /// 这个区域的像素在行距为 `stride` 的缓冲里占多少字节宽。
    pub(crate) const fn stride_bytes(self) -> usize {
        self.width() as usize * 4
    }
}

/// 累计的变化区域：`None` 表示还没有任何变化。
pub type Dirty = Option<Region>;

/// 把一块区域并进累计值。
pub fn grow(dirty: &mut Dirty, region: Region) {
    *dirty = Some(dirty.map_or(region, |so_far| so_far.union(region)));
}

/// 一帧远程画面的内容：RGBA32，按行紧密排列，起点是左上角。
///
/// 它住在 [`Frame`] 里，由会话线程改写。界面不要长时间持有它：抄走需要的部分就放开。
#[derive(Debug)]
pub struct Picture {
    width: u16,
    height: u16,
    pixels: Vec<u8>,
    /// 这一块缓冲属于第几代（重建 [`FrameBuffer`] 就换一代）。帧号每代都从 0 起算，
    /// 界面要连它一起比，才知道眼前这帧是不是「自己记着的那一帧」。
    epoch: u64,
    /// 从会话启动开始递增的帧号，界面用它判断有没有新画面。
    seq: u64,
    /// 这一帧相对上一帧（帧号减一）变化的区域。第一帧是整幅。
    dirty: Region,
    /// 最近 [`RECENT_FRAMES`] 帧（含本帧）各自的帧号与变化区域。界面跳过了中间几帧时，据此
    /// 算出该补哪一块。
    history: VecDeque<(u64, Region)>,
}

impl Picture {
    /// 画面尺寸。
    pub fn size(&self) -> (u16, u16) {
        (self.width, self.height)
    }

    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// 这一块缓冲的「代际号」：重建缓冲（重新激活）后就会变。
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// 这一帧相对上一帧变化的区域。
    pub fn dirty(&self) -> Region {
        self.dirty
    }

    /// 界面上一次抄走的是帧号为 `seen` 的画面：从那之后到现在，画面上一共变过哪些地方。
    ///
    /// 返回 `None` 表示没有新画面。中间的帧被跳过时，返回它们与最新一帧变化区域的并集；
    /// 跳过的太多、记录已经不够用时返回整幅——宁可多传一次，不能漏掉一块。
    pub fn changes_since(&self, seen: u64) -> Option<Region> {
        if seen >= self.seq {
            return None;
        }
        let full = Region::full(u32::from(self.width), u32::from(self.height));
        // 历史记录只留最近几帧。`seen` 的下一帧已经不在记录里，无从知道中间变过哪里。
        let Some(&(oldest, _)) = self.history.front() else {
            return Some(full);
        };
        if seen + 1 < oldest {
            return Some(full);
        }
        self.history
            .iter()
            .filter(|(seq, _)| *seq > seen)
            .map(|(_, region)| *region)
            // 上面已经保证 `seen` 小于本帧的帧号，所以至少有本帧这一条。
            .reduce(Region::union)
    }

    /// 整幅画面的像素，行距是 `宽度 × 4`。
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    /// 把 `region` 里的像素按行紧密排列抄进 `out`（先清空），返回区域的宽、高。
    ///
    /// 请在持有 [`Frame::picture`] 返回的锁期间调用，抄完立刻放开锁。
    pub fn copy_region_to(&self, region: Region, out: &mut Vec<u8>) -> (u32, u32) {
        out.clear();
        let stride = usize::from(self.width) * 4;
        let row_bytes = region.stride_bytes();
        if row_bytes == stride {
            // 整行宽：这一块在缓冲里是连着的，一次抄完。
            let first = region.top as usize * stride;
            out.extend_from_slice(
                &self.pixels[first..first + row_bytes * region.height() as usize],
            );
        } else {
            for y in region.top..region.bottom {
                let at = y as usize * stride + region.left as usize * 4;
                out.extend_from_slice(&self.pixels[at..at + row_bytes]);
            }
        }
        (region.width(), region.height())
    }
}

/// 共享的帧缓冲：会话线程写，界面线程读。
pub struct Frame {
    picture: Mutex<Picture>,
}

impl Frame {
    fn new(width: u16, height: u16) -> Self {
        Self {
            picture: Mutex::new(Picture {
                width,
                height,
                pixels: Vec::new(),
                epoch: next_epoch(),
                seq: 0,
                dirty: Region::full(u32::from(width), u32::from(height)),
                history: VecDeque::new(),
            }),
        }
    }

    /// 读这一帧。拿到的只是一把短锁：用完立刻放开，不要跨 `.await` 持有。
    ///
    /// 锁只会因为别的线程在持锁时崩溃而「中毒」；那之后内容照常可读，比整条会话跟着崩掉好。
    pub fn picture(&self) -> MutexGuard<'_, Picture> {
        self.picture.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl std::fmt::Debug for Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let picture = self.picture();
        f.debug_struct("Frame")
            .field("width", &picture.width)
            .field("height", &picture.height)
            .field("seq", &picture.seq)
            .finish()
    }
}

/// 把一段 RGBA 画面用最近邻缩放到新尺寸。
///
/// 重新激活换尺寸时，服务端不保证把整屏重画过来；先把上一帧放大垫在新画布上，用户看到的
/// 是「略糊但完整」的旧画面，而不是大片纯黑，随后到达的真实像素再把对应区域盖掉。
/// 最近邻够用：它只当临时底图，几百毫秒后就被真实内容替换。
pub fn scale_nearest(src: &[u8], src_w: u16, src_h: u16, dst_w: u16, dst_h: u16) -> Vec<u8> {
    let (sw, sh) = (usize::from(src_w), usize::from(src_h));
    let (dw, dh) = (usize::from(dst_w), usize::from(dst_h));
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 || src.len() < sw * sh * 4 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(dw * dh * 4);
    for y in 0..dh {
        // 目标行对应的源行（向下取整；放大时每个源行铺满若干目标行）。
        let sy = (y * sh / dh).min(sh - 1);
        let row = sy * sw * 4;
        for x in 0..dw {
            let sx = (x * sw / dw).min(sw - 1);
            let at = row + sx * 4;
            out.extend_from_slice(&src[at..at + 4]);
        }
    }
    out
}

#[derive(Debug, PartialEq, Eq)]
pub enum FrameError {
    SizeMismatch {
        width: u16,
        height: u16,
        expected: usize,
        actual: usize,
    },
}

/// 状态栏要直接显示这句话，所以是中文句子而不是 Debug 结构体。
impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FrameError::SizeMismatch {
                width,
                height,
                expected,
                actual,
            } => write!(
                f,
                "像素长度不符：期望 {expected} 字节，实际 {actual} 字节（画面 {width}×{height}）"
            ),
        }
    }
}

/// 会话任务侧的帧缓冲：收下变化区域，按节拍发布。
pub struct FrameBuffer {
    width: u16,
    height: u16,
    seq: u64,
    frame: Arc<Frame>,
    /// 自上一次发布以来记下的变化区域。
    pending: Dirty,
    /// 上一次整帧同步的时刻。
    last_full: Option<Instant>,
    /// 当前这一代里，服务端是否**真的**报过一整屏的改动。
    ///
    /// 周期性整帧同步要拿解码图当权威来抄整幅；只有确认服务端画满过整屏，解码图才是完整的。
    /// 重新激活后解码图是清零的新画布，此时若做整帧同步，就会把还没被重绘的区域刷成黑色
    /// （真机「大片黑块」的由来）。所以没画满之前，只做局部同步。
    covered: bool,
}

impl FrameBuffer {
    pub fn new(width: u16, height: u16) -> Self {
        Self {
            width,
            height,
            seq: 0,
            frame: Arc::new(Frame::new(width, height)),
            pending: None,
            last_full: None,
            covered: false,
        }
    }

    pub fn width(&self) -> u16 {
        self.width
    }

    pub fn height(&self) -> u16 {
        self.height
    }

    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// 这一路会话共用的那一帧；整个会话期间是同一个句柄。
    pub fn shared(&self) -> Arc<Frame> {
        Arc::clone(&self.frame)
    }

    /// 记下画面上刚被改写的区域；发布时只把这些地方抄进缓冲。
    pub fn note_dirty(&mut self, region: Region) {
        // 服务端报来的「整屏」才算数：这一刻解码图对整幅画面才是权威的。
        if region.is_full(u32::from(self.width), u32::from(self.height)) {
            self.covered = true;
        }
        grow(&mut self.pending, region);
    }

    /// 重新激活把解码图清零了：像素不可信，但缓冲里的旧像素还能先用着。
    ///
    /// 尺寸没变时调用它：保留已画好的内容（界面上不会闪黑），只把「解码图是否权威」拉回
    /// 未确认，等下一次真正的整屏重绘再恢复周期性整帧同步。
    pub fn invalidate(&mut self) {
        self.covered = false;
        self.pending = None;
    }

    /// 拷出当前整帧像素，供换尺寸时放大垫底；还没有画面时返回 `None`。
    pub fn snapshot_pixels(&self) -> Option<(u16, u16, Vec<u8>)> {
        let picture = self.frame.picture();
        if picture.pixels.is_empty() {
            return None;
        }
        Some((picture.width, picture.height, picture.pixels.clone()))
    }

    /// 用上一帧（缩放后）给新画布垫底。
    ///
    /// 只在换尺寸后调用：新缓冲是黑的，而服务端可能只补局部。垫上缩放的旧画面能让界面立刻
    /// 有内容可显示；帧号置 1、并把这一帧当作「已同步」，后续真实像素按局部增量覆盖上来。
    pub fn seed_scaled(&mut self, src: &[u8], src_width: u16, src_height: u16, now: Instant) {
        let expected = usize::from(self.width) * usize::from(self.height) * 4;
        let scaled = scale_nearest(src, src_width, src_height, self.width, self.height);
        if scaled.len() != expected {
            return;
        }
        {
            let mut picture = self.frame.picture();
            picture.pixels = scaled;
            picture.seq = 1;
            let full = Region::full(u32::from(self.width), u32::from(self.height));
            picture.dirty = full;
            picture.history.clear();
            picture.history.push_back((1, full));
        }
        self.seq = 1;
        // 置 `last_full` 为现在：下一次真实更新按「局部」走，不去覆盖刚垫好的底图。
        self.last_full = Some(now);
        self.covered = false;
        self.pending = None;
    }

    /// 当前帧的共享句柄：垫底之后要让界面立刻拿到这张图。
    pub fn shared_frame(&self) -> Arc<Frame> {
        Arc::clone(&self.frame)
    }

    /// 是否已确认服务端画满过整屏。是的话周期性整帧同步才可用，也就不必再催刷新了。
    pub fn is_covered(&self) -> bool {
        self.covered
    }

    /// 有记下但还没发布的改动。
    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// 待发布的改动只有左上角那一个像素。
    ///
    /// 协议库用「左上角 1×1」表示这次更新没有改动画面（例如只带帧结束标记的包）。
    /// 这种更新不值得为它惊动界面：留着，随下一帧一起发。
    pub fn pending_is_trivial(&self) -> bool {
        self.pending == Some(Region::new(0, 0, 1, 1))
    }

    /// 把记下的改动抄进缓冲，返回这一帧的句柄；没有待发布的改动时返回 `None`。
    ///
    /// `rgba` 是解码后的整幅画面（行距 `width × 4`）。尺寸变了（动态分辨率）、或者距上次
    /// 整帧同步超过 [`FULL_SYNC_PERIOD`] 时，这一帧按整幅同步。
    pub fn publish(
        &mut self,
        width: u16,
        height: u16,
        rgba: &[u8],
        now: Instant,
    ) -> Result<Option<Arc<Frame>>, FrameError> {
        let Some(pending) = self.pending else {
            return Ok(None);
        };
        let expected = usize::from(width) * usize::from(height) * 4;
        if rgba.len() != expected {
            // 改动原样留着，下一帧一并同步。
            return Err(FrameError::SizeMismatch {
                width,
                height,
                expected,
                actual: rgba.len(),
            });
        }

        let (full_width, full_height) = (u32::from(width), u32::from(height));
        let size_changed = (width, height) != (self.width, self.height);
        // 周期性整帧同步只有当解码图被确认是完整的时候才做（见 `covered`）。
        let periodic = self
            .last_full
            .is_some_and(|at| now.saturating_duration_since(at) >= FULL_SYNC_PERIOD)
            && self.covered;
        let full = size_changed || self.last_full.is_none() || periodic;
        // 整帧同步时按整幅报，界面会跟着整幅重传。
        let region = if full {
            Some(Region::full(full_width, full_height))
        } else {
            Some(pending)
        }
        .and_then(|region| region.clip(full_width, full_height));
        let Some(region) = region else {
            // 改动全在画面之外：没什么可同步的。
            self.pending = None;
            return Ok(None);
        };

        self.seq += 1;

        {
            let mut picture = self.frame.picture();
            if (picture.width, picture.height) != (width, height) {
                // 画面换了尺寸：之前的变化记录对新画面没有意义。
                picture.width = width;
                picture.height = height;
                picture.pixels = vec![0; expected];
                picture.history.clear();
            } else if picture.pixels.is_empty() {
                // 第一帧：还没有画面时不占整帧内存，这时才分配。
                picture.pixels = vec![0; expected];
            } else if full {
                // 整幅都同步过了，更早的变化不必再留。
                picture.history.clear();
            }
            picture.history.push_back((self.seq, region));
            if picture.history.len() > RECENT_FRAMES {
                picture.history.pop_front();
            }
            copy_region(&mut picture.pixels, width, rgba, region);
            picture.seq = self.seq;
            picture.dirty = region;
        }

        self.pending = None;
        self.width = width;
        self.height = height;
        if full {
            self.last_full = Some(now);
        }
        Ok(Some(Arc::clone(&self.frame)))
    }
}

/// 把 `rgba` 里 `region` 的像素抄进行距相同的 `pixels`。
fn copy_region(pixels: &mut [u8], width: u16, rgba: &[u8], region: Region) {
    let stride = usize::from(width) * 4;
    let row_bytes = region.stride_bytes();
    if row_bytes == stride {
        // 整行宽：这一块在两边的缓冲里都是连着的，一次抄完。
        let first = region.top as usize * stride;
        pixels[first..first + row_bytes * region.height() as usize]
            .copy_from_slice(&rgba[first..first + row_bytes * region.height() as usize]);
        return;
    }
    for y in region.top..region.bottom {
        let at = y as usize * stride + region.left as usize * 4;
        pixels[at..at + row_bytes].copy_from_slice(&rgba[at..at + row_bytes]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: u16 = 40;
    const H: u16 = 24;
    const FULL: Region = Region::full(W as u32, H as u32);

    fn solid(width: u16, height: u16, v: u8) -> Vec<u8> {
        vec![v; usize::from(width) * usize::from(height) * 4]
    }

    /// 在整幅画面上涂一块纯色。
    fn paint(image: &mut [u8], region: Region, v: u8) {
        for y in region.top..region.bottom {
            let row = (y as usize * usize::from(W) + region.left as usize) * 4;
            image[row..row + region.width() as usize * 4].fill(v);
        }
    }

    /// 取出一帧里某块区域的像素。
    fn pixels_of(picture: &Picture, region: Region) -> Vec<u8> {
        let mut out = Vec::new();
        for y in region.top..region.bottom {
            let row = (y as usize * usize::from(picture.width) + region.left as usize) * 4;
            out.extend_from_slice(&picture.pixels[row..row + region.width() as usize * 4]);
        }
        out
    }

    /// 把缓冲同步到「两块都已是最新」的状态：前两帧各自是一次整帧同步。
    fn warmed(image: &[u8]) -> FrameBuffer {
        let mut buf = FrameBuffer::new(W, H);
        buf.note_dirty(FULL);
        buf.publish(W, H, image, Instant::now())
            .expect("第一帧")
            .expect("有帧");
        buf
    }

    fn tick(millis: u64) -> Instant {
        Instant::now() + Duration::from_millis(millis)
    }

    #[test]
    fn new_buffer_matches_desktop_size_and_has_no_frame_yet() {
        let buf = FrameBuffer::new(4, 2);
        assert_eq!(buf.width(), 4);
        assert_eq!(buf.height(), 2);
        assert_eq!(buf.seq(), 0, "还没收到画面时帧号应为 0");
        assert!(!buf.has_pending());
        let shared = buf.shared();
        let picture = shared.picture();
        assert_eq!(picture.seq(), 0);
        assert!(picture.pixels().is_empty(), "没有画面时不该占着整帧内存");
    }

    #[test]
    fn publishing_with_nothing_pending_emits_nothing() {
        let mut buf = FrameBuffer::new(W, H);
        let frame = buf
            .publish(W, H, &solid(W, H, 7), tick(0))
            .expect("尺寸相符");
        assert!(frame.is_none(), "没有改动就不该发帧");
        assert_eq!(buf.seq(), 0);
    }

    #[test]
    fn the_first_frame_is_a_full_frame() {
        let mut buf = FrameBuffer::new(W, H);
        buf.note_dirty(Region::new(1, 1, 3, 3));
        let frame = buf
            .publish(W, H, &solid(W, H, 0xAB), tick(0))
            .expect("写入合法帧")
            .expect("有改动就该发帧");
        let picture = frame.picture();

        assert_eq!(picture.seq(), 1);
        assert_eq!(picture.size(), (W, H));
        assert_eq!(picture.pixels().len(), usize::from(W) * usize::from(H) * 4);
        assert!(
            picture.pixels().iter().all(|&b| b == 0xAB),
            "第一帧要把整幅画面发出去"
        );
        assert!(picture.dirty().is_full(W as u32, H as u32));
        assert_eq!(picture.changes_since(0), Some(FULL), "第一帧之后一切都变了");
        drop(picture);
        assert!(!buf.has_pending());
    }

    #[test]
    fn the_shared_handle_stays_the_same_for_the_whole_session() {
        let mut buf = FrameBuffer::new(W, H);
        let shared = buf.shared();
        buf.note_dirty(FULL);
        let published = buf
            .publish(W, H, &solid(W, H, 1), tick(0))
            .expect("帧")
            .expect("有帧");
        assert!(Arc::ptr_eq(&shared, &published));
        let published_again = buf
            .publish(4, 2, &solid(4, 2, 2), tick(1))
            .expect("尺寸相符");
        assert!(published_again.is_none(), "没有新改动");
    }

    #[test]
    fn later_frames_copy_only_what_changed() {
        let mut image = solid(W, H, 0x11);
        let mut buf = warmed(&image);

        // 画面上两处变了，其中一处没有报告：没报告的那处不该被抄进缓冲。
        let reported = Region::new(2, 3, 9, 7);
        paint(&mut image, reported, 0x22);
        paint(&mut image, Region::new(30, 20, 34, 23), 0x99);
        buf.note_dirty(reported);
        let frame = buf
            .publish(W, H, &image, tick(20))
            .expect("第二帧")
            .expect("有改动就该发帧");
        let picture = frame.picture();

        assert_eq!(picture.seq(), 2);
        assert_eq!(picture.dirty(), reported);
        assert!(pixels_of(&picture, reported).iter().all(|&b| b == 0x22));
        assert!(
            pixels_of(&picture, Region::new(30, 20, 34, 23))
                .iter()
                .all(|&b| b == 0x11),
            "没报告的区域保持上一帧的内容"
        );
    }

    #[test]
    fn changes_noted_while_frames_are_skipped_catch_up_at_the_next_publish() {
        let mut image = solid(W, H, 0);
        let mut buf = warmed(&image);

        // 两批改动都到了，但中间那一帧被刷新上限压掉了：下一帧要一次带上。
        let first = Region::new(1, 1, 5, 5);
        let second = Region::new(20, 10, 26, 14);
        paint(&mut image, first, 0x44);
        buf.note_dirty(first);
        paint(&mut image, second, 0x55);
        buf.note_dirty(second);
        let frame = buf
            .publish(W, H, &image, tick(40))
            .expect("第二帧")
            .expect("有改动");
        let picture = frame.picture();

        assert_eq!(picture.dirty(), first.union(second));
        assert_eq!(
            pixels_of(&picture, first),
            vec![0x44; first.width() as usize * first.height() as usize * 4]
        );
        assert_eq!(
            pixels_of(&picture, second),
            vec![0x55; second.width() as usize * second.height() as usize * 4]
        );
    }

    /// 确定性伪随机数：测试里挑区域用。
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            self.0 >> 33
        }
    }

    #[test]
    fn every_published_frame_equals_the_whole_picture() {
        // 无论改动多零碎、中间跳过多少帧，发出去的每一帧都必须与整幅画面逐字节相同。
        let mut rng = Rng(0x5EED);
        let mut image = solid(W, H, 0);
        let mut buf = warmed(&image);

        let mut published = 1;
        for step in 1..=600u64 {
            let left = (rng.next() % u64::from(W)) as u32;
            let top = (rng.next() % u64::from(H)) as u32;
            let right =
                (u64::from(left) + 1 + rng.next() % u64::from(W) / 2).min(u64::from(W)) as u32;
            let bottom =
                (u64::from(top) + 1 + rng.next() % u64::from(H) / 2).min(u64::from(H)) as u32;
            paint(
                &mut image,
                Region::new(left, top, right, bottom),
                (step % 251) as u8,
            );
            buf.note_dirty(Region::new(left, top, right, bottom));

            // 每三步压掉两帧，模拟刷新上限低于画面到达率。
            if step % 3 != 0 {
                continue;
            }
            let frame = buf
                .publish(W, H, &image, tick(step))
                .expect("尺寸相符")
                .expect("有改动");
            let picture = frame.picture();
            published += 1;
            assert_eq!(picture.seq(), published);
            assert_eq!(picture.pixels(), image, "第 {published} 帧应与整幅画面相同");
        }
        assert_eq!(published, 201);
    }

    #[test]
    fn a_reader_sees_whole_frames_never_half_written_ones() {
        // 界面线程不停读取，会话线程同时发布：读到的必须是完整的一帧（帧号与内容对得上）。
        let mut image = solid(W, H, 0);
        let mut buf = warmed(&image);
        let shared = buf.shared();
        let reader = {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || {
                for _ in 0..4_000 {
                    let picture = shared.picture();
                    // 第 n 帧是纯色 n（模 256）：帧号和像素必须来自同一次发布。
                    assert!(picture.pixels().iter().all(|&byte| {
                        usize::from(byte) + 1 == picture.seq() as usize % 256
                            || (picture.seq() as usize % 256 == 0 && byte == 255)
                    }));
                }
            })
        };
        for step in 1..=400u64 {
            image.fill((step % 256) as u8);
            buf.note_dirty(FULL);
            buf.publish(W, H, &image, tick(step)).expect("尺寸相符");
        }
        reader.join().expect("读取线程不应崩溃");
    }

    #[test]
    fn publish_with_wrong_length_is_rejected_and_keeps_the_change() {
        let mut buf = FrameBuffer::new(2, 1);
        buf.note_dirty(Region::new(0, 0, 2, 1));
        let err = buf.publish(2, 1, &solid(3, 1, 0x22), tick(0)).unwrap_err();
        assert!(
            matches!(
                err,
                FrameError::SizeMismatch {
                    expected: 8,
                    actual: 12,
                    ..
                }
            ),
            "应报长度不符，实际：{err}"
        );
        assert!(buf.has_pending(), "失败的发布不应该丢掉改动");
        assert_eq!(buf.seq(), 0, "失败的发布不应该推进帧号");

        let frame = buf
            .publish(2, 1, &solid(2, 1, 0x33), tick(1))
            .expect("重试")
            .expect("有帧");
        let picture = frame.picture();
        assert_eq!(picture.seq(), 1);
        assert!(picture.pixels().iter().all(|&b| b == 0x33));
    }

    /// 每块缓冲有独立的代际号，发布不会换代：界面靠它在重新激活后丢掉旧纹理。
    #[test]
    fn each_buffer_gets_its_own_epoch_and_publishing_keeps_it() {
        let a = FrameBuffer::new(W, H);
        let b = FrameBuffer::new(W, H);
        let epoch = a.shared().picture().epoch();
        assert_ne!(
            epoch,
            b.shared().picture().epoch(),
            "两块缓冲的代际号应不同"
        );

        let mut buf = FrameBuffer::new(W, H);
        let epoch = buf.shared().picture().epoch();
        buf.note_dirty(FULL);
        let frame = buf
            .publish(W, H, &solid(W, H, 3), tick(0))
            .expect("尺寸相符")
            .expect("有帧");
        assert_eq!(frame.picture().epoch(), epoch, "发布不换代");
        assert_eq!(buf.shared().picture().epoch(), epoch);
    }

    /// 服务端没画满整屏之前，周期性整帧同步必须关掉：解码图里没被重绘的地方是黑的，
    /// 拿它抄整幅就会把已经画好的区域刷掉（真机上表现为大片黑块）。
    #[test]
    fn periodic_full_sync_waits_until_the_whole_screen_was_painted() {
        let image = solid(W, H, 0);
        let mut buf = FrameBuffer::new(W, H);
        // 首帧只报一小块：按尺寸初次同步，但解码图不算「完整」。
        let small = Region::new(2, 2, 6, 6);
        buf.note_dirty(small);
        buf.publish(W, H, &image, tick(0)).expect("尺寸相符");

        // 过了整帧同步周期再来一小块：仍只做局部，不整幅。
        let later = Region::new(10, 10, 12, 12);
        buf.note_dirty(later);
        let long = FULL_SYNC_PERIOD.as_millis() as u64 + 1;
        let frame = buf
            .publish(W, H, &image, tick(long))
            .expect("尺寸相符")
            .expect("有改动");
        assert_eq!(frame.picture().dirty(), later, "没确认画满前不该做整帧同步");

        // 服务端报来整屏后，周期性整帧同步才恢复。
        buf.note_dirty(Region::full(u32::from(W), u32::from(H)));
        let whole = buf
            .publish(W, H, &image, tick(long + 1))
            .expect("尺寸相符")
            .expect("有改动");
        assert!(whole.picture().dirty().is_full(u32::from(W), u32::from(H)));
    }

    /// `invalidate` 保留旧像素（不闪黑），但把「解码图权威」拉回未确认。
    #[test]
    fn invalidate_keeps_pixels_but_blocks_full_sync() {
        let image = solid(W, H, 0x11);
        let mut buf = warmed(&image);
        buf.invalidate();

        let patch = Region::new(1, 1, 3, 3);
        let mut updated = image.clone();
        paint(&mut updated, patch, 0x22);
        buf.note_dirty(patch);
        let long = FULL_SYNC_PERIOD.as_millis() as u64 + 5;
        let frame = buf
            .publish(W, H, &updated, tick(long))
            .expect("尺寸相符")
            .expect("有改动");
        let picture = frame.picture();
        assert_eq!(picture.dirty(), patch, "失效后只做局部同步");
        assert_eq!(
            pixels_of(&picture, Region::new(0, 0, 1, 1)),
            vec![0x11; 4],
            "没被重绘的旧像素要留着"
        );
    }

    /// 最近邻放大：每格颜色来自对应的源像素，尺寸正确。
    #[test]
    fn scaling_repeats_source_pixels_into_the_new_size() {
        // 2×2 → 4×4：每个源像素铺成 2×2 的小块。
        let src = vec![
            1u8, 1, 1, 255, 2, 2, 2, 255, // 上排
            3, 3, 3, 255, 4, 4, 4, 255, // 下排
        ];
        let out = scale_nearest(&src, 2, 2, 4, 4);
        assert_eq!(out.len(), 4 * 4 * 4);
        // 左上 2×2 全是 1，右上 2×2 全是 2，依此类推。
        let pixel = |x: usize, y: usize| out[(y * 4 + x) * 4];
        assert_eq!((pixel(0, 0), pixel(1, 1)), (1, 1));
        assert_eq!((pixel(2, 0), pixel(3, 1)), (2, 2));
        assert_eq!((pixel(0, 2), pixel(1, 3)), (3, 3));
        assert_eq!((pixel(2, 2), pixel(3, 3)), (4, 4));
    }

    #[test]
    fn scaling_rejects_degenerate_inputs() {
        assert!(scale_nearest(&[], 0, 0, 4, 4).is_empty());
        assert!(scale_nearest(&[0u8; 16], 2, 2, 0, 4).is_empty());
        // 源数据比声明的尺寸短：宁可不缩放，也不读越界。
        assert!(scale_nearest(&[0u8; 4], 2, 2, 4, 4).is_empty());
    }

    /// 换尺寸时用上一帧垫底：新缓冲立刻有内容（不是全黑），帧号置 1，且后续真实更新按局部走。
    #[test]
    fn seeding_a_new_size_keeps_the_old_picture_as_a_backdrop() {
        let mut buf = FrameBuffer::new(2, 2);
        // 四个通道都给 9：便于整块逐字节比对（真实画面里 alpha 是 255，这里不关心）。
        let src = vec![9u8; 2 * 2 * 4];
        buf.seed_scaled(&src, 2, 2, tick(0));
        let (width, height, pixels) = buf.snapshot_pixels().expect("垫底后有画面");
        assert_eq!((width, height), (2, 2));
        assert!(pixels.iter().all(|&b| b == 9), "垫底像素来自上一帧");

        // 紧接着来一小块真实更新：只做局部，不能把垫底图整幅刷掉。
        let mut image = solid(2, 2, 9);
        paint(&mut image, Region::new(0, 0, 1, 1), 0x33);
        buf.note_dirty(Region::new(0, 0, 1, 1));
        let frame = buf
            .publish(2, 2, &image, tick(1))
            .expect("尺寸相符")
            .expect("有改动");
        let picture = frame.picture();
        assert_eq!(picture.dirty(), Region::new(0, 0, 1, 1), "垫底后只做局部");
        assert_eq!(pixels_of(&picture, Region::new(1, 1, 2, 2)), vec![9; 4]);
        assert_eq!(pixels_of(&picture, Region::new(0, 0, 1, 1)), vec![0x33; 4]);
    }

    #[test]
    fn resolution_change_starts_over_with_a_full_frame() {
        let mut buf = FrameBuffer::new(2, 1);
        buf.note_dirty(Region::full(2, 1));
        buf.publish(2, 1, &solid(2, 1, 0x11), tick(0))
            .expect("第一帧");

        // 动态分辨率把画面改成 4×2：缓冲按新尺寸重建，这一帧必须是整幅。
        buf.note_dirty(Region::new(1, 0, 2, 1));
        let frame = buf
            .publish(4, 2, &solid(4, 2, 0x33), tick(10))
            .expect("新尺寸")
            .expect("有帧");
        let picture = frame.picture();
        assert_eq!(picture.size(), (4, 2));
        assert_eq!(picture.pixels().len(), 32);
        assert!(picture.pixels().iter().all(|&b| b == 0x33));
        assert!(picture.dirty().is_full(4, 2));
        assert_eq!((buf.width(), buf.height()), (4, 2));
    }

    #[test]
    fn a_full_sync_happens_now_and_then_even_for_tiny_changes() {
        let mut image = solid(W, H, 0);
        let mut buf = FrameBuffer::new(W, H);
        let mut now = 0;
        buf.note_dirty(FULL);
        buf.publish(W, H, &image, tick(now))
            .expect("第一帧")
            .expect("有帧");

        // 9 秒后的小改动仍是局部同步。
        now += 9_000;
        let small = Region::new(4, 4, 6, 6);
        paint(&mut image, small, 0x77);
        buf.note_dirty(small);
        {
            let frame = buf
                .publish(W, H, &image, tick(now))
                .expect("第九秒")
                .expect("有帧");
            let picture = frame.picture();
            assert_eq!(picture.dirty(), small);
        }

        // 超过间隔：哪怕只变了一个像素，也整幅重新对齐并告诉界面「整幅都变了」。
        now += 1_500;
        let pixel = Region::new(7, 9, 8, 10);
        paint(&mut image, pixel, 0x88);
        buf.note_dirty(pixel);
        {
            let frame = buf
                .publish(W, H, &image, tick(now))
                .expect("第十秒")
                .expect("有帧");
            let picture = frame.picture();
            assert!(picture.dirty().is_full(W as u32, H as u32));
            assert_eq!(picture.pixels(), image);
        }

        // 之后的小改动回到局部同步。
        now += 100;
        buf.note_dirty(pixel);
        let frame = buf
            .publish(W, H, &image, tick(now))
            .expect("之后")
            .expect("有帧");
        let picture = frame.picture();
        assert_eq!(picture.dirty(), pixel);
    }

    #[test]
    fn changes_since_cover_the_frames_the_reader_skipped() {
        let image = solid(W, H, 0);
        let mut buf = warmed(&image);

        // 发 12 帧各不相同的 1×1，每发一帧都问一遍「从第一帧之后变了哪里」。
        let mut asked = Vec::new();
        let mut last = None;
        for i in 0..12u32 {
            let pixel = Region::new(i, 0, i + 1, 1);
            buf.note_dirty(pixel);
            let frame = buf
                .publish(W, H, &image, tick(u64::from(i) + 1))
                .expect("帧")
                .expect("有帧");
            let picture = frame.picture();
            assert_eq!(picture.dirty(), pixel);
            assert_eq!(
                picture.changes_since(picture.seq() - 1),
                Some(pixel),
                "恰好是上一帧时，就是本帧的变化区域"
            );
            assert_eq!(picture.changes_since(picture.seq()), None, "已经是最新一帧");
            asked.push(picture.changes_since(1));
            drop(picture);
            last = Some((frame, pixel));
        }

        let keep = u32::try_from(RECENT_FRAMES).expect("常数很小");
        // 「界面停在第 1 帧（那次整帧同步）」这个问法下：只补第 2 帧以来变过的地方。
        assert_eq!(
            asked[6],
            Some(Region::new(0, 0, 7, 1)),
            "整帧同步是界面已经看到的那一帧，不算在「之后的变化」里"
        );
        assert_eq!(
            asked[7],
            Some(Region::new(0, 0, 8, 1)),
            "只需补第 2..=9 帧变过的地方"
        );
        // 第 2 帧也滑出记录：不知道第 1、3 帧之间变过哪里，只能整幅重传。
        assert_eq!(
            asked[8],
            Some(FULL),
            "紧跟着界面上次看到的那一帧已不在记录里"
        );
        assert_eq!(asked[11], Some(FULL));

        // 换个起点再问同一帧：第 6 帧还在记录里，只需补它之后的变化。
        let (frame, last_pixel) = last.expect("发过帧");
        let picture = frame.picture();
        assert_eq!(
            picture.changes_since(5),
            Some(Region::new(12 - keep, 0, 12, 1)),
            "第 6 帧还在记录里"
        );
        assert_eq!(picture.changes_since(4), Some(FULL), "第 5 帧已不在记录里");
        assert_eq!(
            picture.changes_since(picture.seq() - 1),
            Some(last_pixel),
            "大半个画面早已同步，只需补最后一格"
        );
    }

    #[test]
    fn a_region_is_copied_out_tightly_packed() {
        // 每一行一种颜色，抄错行立刻能看出来。
        let mut image = solid(W, H, 0);
        for y in 0..u32::from(H) {
            paint(
                &mut image,
                Region::new(0, y, u32::from(W), y + 1),
                y as u8 + 1,
            );
        }
        let mut buf = warmed(&image);
        buf.note_dirty(FULL);
        let frame = buf
            .publish(W, H, &image, tick(1))
            .expect("帧")
            .expect("有帧");
        let picture = frame.picture();
        let mut out = Vec::new();

        // 窄区域：逐行抄，行里不含区域之外的内容。
        let narrow = Region::new(3, 4, 7, 9);
        assert_eq!(picture.copy_region_to(narrow, &mut out), (4, 5));
        assert_eq!(out, pixels_of(&picture, narrow));

        // 整行宽：整块连着抄。
        let wide = Region::new(0, 2, u32::from(W), 6);
        assert_eq!(picture.copy_region_to(wide, &mut out), (u32::from(W), 4));
        assert_eq!(out, pixels_of(&picture, wide));

        // 整幅。
        assert_eq!(
            picture.copy_region_to(FULL, &mut out),
            (u32::from(W), u32::from(H))
        );
        assert_eq!(out, image);

        // 重复使用同一个缓冲：先清空再抄，不会带着上一次的尾巴。
        out.extend_from_slice(&[0xEE; 16]);
        picture.copy_region_to(narrow, &mut out);
        assert_eq!(out, pixels_of(&picture, narrow));
    }

    #[test]
    fn a_narrow_change_copies_only_its_own_bytes() {
        // 一条竖着的窄条：抄进去的字节应当只有这一条的，不连带整行。
        let mut image = solid(W, H, 0x11);
        let mut buf = warmed(&image);
        let strip = Region::new(5, 0, 6, u32::from(H));
        paint(&mut image, strip, 0x5A);
        buf.note_dirty(strip);
        let frame = buf
            .publish(W, H, &image, tick(2))
            .expect("帧")
            .expect("有帧");
        let picture = frame.picture();
        assert_eq!(picture.pixels(), image);
        assert_eq!(
            picture
                .pixels()
                .iter()
                .filter(|&&byte| byte == 0x5A)
                .count(),
            usize::from(H) * 4,
            "只有那一列被改写"
        );
    }

    #[test]
    fn regions_clip_to_the_picture_and_merge() {
        let full = Region::full(10, 8);
        assert_eq!(full.width(), 10);
        assert_eq!(full.height(), 8);
        assert!(full.is_full(10, 8));
        assert!(!full.is_full(11, 8));

        assert_eq!(
            Region::new(1, 2, 4, 6).union(Region::new(3, 0, 9, 3)),
            Region::new(1, 0, 9, 6)
        );
        assert_eq!(Region::new(3, 4, 1, 9).width(), 0, "左右颠倒的区域宽度为 0");

        // 超出画面的部分裁掉。
        assert_eq!(
            Region::new(7, 7, 20, 20).clip(10, 8),
            Some(Region::new(7, 7, 10, 8))
        );
        // 完全在画面外：什么都不剩。
        assert_eq!(Region::new(10, 0, 12, 5).clip(10, 8), None);
        assert_eq!(Region::new(0, 8, 4, 9).clip(10, 8), None);

        let mut dirty = None;
        grow(&mut dirty, Region::new(0, 0, 2, 2));
        grow(&mut dirty, Region::new(5, 5, 6, 6));
        assert_eq!(dirty, Some(Region::new(0, 0, 6, 6)));
    }

    #[test]
    fn changes_wholly_outside_the_picture_are_dropped() {
        let image = solid(W, H, 1);
        let mut buf = warmed(&image);

        buf.note_dirty(Region::new(100, 100, 110, 110));
        let frame = buf.publish(W, H, &image, tick(1)).expect("尺寸相符");
        assert!(frame.is_none(), "画面外的改动不该发帧");
        assert!(!buf.has_pending());
    }

    #[test]
    fn an_update_that_touched_nothing_is_recognised_and_kept_for_later() {
        let mut image = solid(W, H, 1);
        let mut buf = warmed(&image);

        // 协议库报「左上角 1×1」= 这次没有改动画面。
        buf.note_dirty(Region::new(0, 0, 1, 1));
        assert!(buf.pending_is_trivial());
        assert!(
            buf.has_pending(),
            "仍然记着：万一真是那一个像素变了，随下一帧带出去"
        );

        // 之后来了真正的改动：那一格并进去。
        let real = Region::new(8, 8, 12, 12);
        paint(&mut image, real, 0x66);
        paint(&mut image, Region::new(0, 0, 1, 1), 0x77);
        buf.note_dirty(real);
        assert!(!buf.pending_is_trivial());
        let frame = buf
            .publish(W, H, &image, tick(30))
            .expect("帧")
            .expect("有帧");
        let picture = frame.picture();
        assert_eq!(picture.dirty(), Region::new(0, 0, 12, 12));
        assert_eq!(picture.pixels(), image);
    }
}
