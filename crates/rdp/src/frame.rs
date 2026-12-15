//! 会话帧缓冲。
//!
//! IronRDP 把图形更新直接解码进它自己的 `DecodedImage`，并随每次更新报告被改写的矩形。
//! 这里维护一块整帧画面（[`Picture`]）：每次发布只把变化的区域从解码画面抄进来，并按这块区域
//! 打包出一份 [`Upload`] 快照，放进 [`FrameSink`] 的那一格，界面直接拿快照上传。
//!
//! 画面只归会话线程读写，界面永远只读快照：两条线程之间没有锁可等，会话线程不会因为界面在
//! 拷贝而停下。界面没来得及取走的快照也不会丢——下一帧发布时把两块区域并成一块重新生成。
//! 只保留最新一份：界面跟不上时旧的快照被合并掉，会话任务不会因为界面而堆积。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::watch;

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
/// 只归会话线程读写：界面拿到的永远是 [`Upload`] 快照，不再直接读这块缓冲。
#[derive(Debug)]
pub struct Picture {
    width: u16,
    height: u16,
    pixels: Vec<u8>,
    epoch: u64,
    seq: u64,
    dirty: Region,
}

impl Picture {
    pub fn size(&self) -> (u16, u16) {
        (self.width, self.height)
    }

    pub fn seq(&self) -> u64 {
        self.seq
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn dirty(&self) -> Region {
        self.dirty
    }

    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    /// 把 `region` 里的像素按行紧密排列抄出来。
    pub fn copy_region(&self, region: Region) -> Vec<u8> {
        let stride = usize::from(self.width) * 4;
        let row_bytes = region.stride_bytes();
        let mut out = Vec::with_capacity(row_bytes * region.height() as usize);
        for y in region.top..region.bottom {
            let at = y as usize * stride + region.left as usize * 4;
            out.extend_from_slice(&self.pixels[at..at + row_bytes]);
        }
        out
    }
}

/// 界面要拿走的一块像素：紧凑打包，起点是 `region` 的左上角。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upload {
    pub seq: u64,
    pub epoch: u64,
    /// 整幅画面的尺寸（快照可能只盖住其中一块）。
    pub width: u16,
    pub height: u16,
    pub region: Region,
    pub pixels: Vec<u8>,
}

impl Upload {
    pub fn is_full(&self) -> bool {
        self.region
            .is_full(u32::from(self.width), u32::from(self.height))
    }
}

/// 会话线程与界面线程之间的那一格：只放最新的一块快照。
///
/// 界面没来得及取走的快照不会被丢掉：下一帧发布时把两块区域并成一块重新生成。
pub struct FrameSink {
    slot: Mutex<Option<Arc<Upload>>>,
    notify: watch::Sender<u64>,
    full_requested: AtomicBool,
}

impl FrameSink {
    pub fn new() -> Arc<Self> {
        let (notify, _) = watch::channel(0);
        Arc::new(Self {
            slot: Mutex::new(None),
            notify,
            full_requested: AtomicBool::new(false),
        })
    }

    /// 发布一块快照，返回放进去的那一块。
    ///
    /// 槽里还有界面没取走的旧快照时，把两块区域并成一块；换了代（重新激活）时旧的不算，
    /// 直接按新的画面来。界面要过整幅（`request_full`）时这一帧就是整幅。
    pub fn publish(&self, picture: &Picture, region: Region) -> Arc<Upload> {
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        let (width, height) = (u32::from(picture.width), u32::from(picture.height));
        let mut region = match slot.as_ref() {
            Some(previous) if previous.epoch == picture.epoch => previous.region.union(region),
            _ => region,
        };
        if self.full_requested.swap(false, Ordering::Relaxed) {
            region = Region::full(width, height);
        }
        let region = region
            .clip(width, height)
            .unwrap_or_else(|| Region::full(width, height));
        let upload = Arc::new(Upload {
            seq: picture.seq,
            epoch: picture.epoch,
            width: picture.width,
            height: picture.height,
            region,
            pixels: picture.copy_region(region),
        });
        *slot = Some(Arc::clone(&upload));
        let _ = self.notify.send(upload.seq);
        upload
    }

    /// 取走槽里的快照；没有时返回 `None`。
    pub fn take(&self) -> Option<Arc<Upload>> {
        self.slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// 请会话线程下一帧发整幅（界面重建纹理时用）。
    pub fn request_full(&self) {
        self.full_requested.store(true, Ordering::Relaxed);
    }

    pub fn subscribe(self: &Arc<Self>) -> FrameReceiver {
        FrameReceiver {
            notify: self.notify.subscribe(),
            sink: Arc::clone(self),
        }
    }
}

/// 界面侧的帧通道：只在有新快照时才取得到东西。
pub struct FrameReceiver {
    notify: watch::Receiver<u64>,
    sink: Arc<FrameSink>,
}

impl FrameReceiver {
    /// 取走最新的一块快照；没有新画面时返回 `None`。
    pub fn take(&mut self) -> Option<Arc<Upload>> {
        if !self.notify.has_changed().unwrap_or(false) {
            return None;
        }
        let _ = self.notify.borrow_and_update();
        self.sink.take()
    }

    /// 界面发现快照不够用（换代或换尺寸却没拿到整幅）时，请会话线程下一帧发整幅。
    pub fn request_full(&self) {
        self.sink.request_full();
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
    picture: Picture,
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
            picture: Picture {
                width,
                height,
                pixels: Vec::new(),
                epoch: next_epoch(),
                seq: 0,
                dirty: Region::full(u32::from(width), u32::from(height)),
            },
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

    /// 这一路当前的整幅画面（只给会话线程用）。
    pub fn picture(&self) -> &Picture {
        &self.picture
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
        if self.picture.pixels.is_empty() {
            return None;
        }
        Some((
            self.picture.width,
            self.picture.height,
            self.picture.pixels.clone(),
        ))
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
        let picture = &mut self.picture;
        picture.pixels = scaled;
        picture.seq = 1;
        picture.dirty = Region::full(u32::from(self.width), u32::from(self.height));
        self.seq = 1;
        // 置 `last_full` 为现在：下一次真实更新按「局部」走，不去覆盖刚垫好的底图。
        self.last_full = Some(now);
        self.covered = false;
        self.pending = None;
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

    /// 把记下的改动抄进缓冲，返回这一帧要交给界面的区域；没有待发布的改动时返回 `None`。
    ///
    /// `rgba` 是解码后的整幅画面（行距 `width × 4`）。尺寸变了（动态分辨率）、或者距上次
    /// 整帧同步超过 [`FULL_SYNC_PERIOD`] 时，这一帧按整幅同步。
    pub fn publish(
        &mut self,
        width: u16,
        height: u16,
        rgba: &[u8],
        now: Instant,
    ) -> Result<Option<Region>, FrameError> {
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
        let region = (if full {
            Region::full(full_width, full_height)
        } else {
            pending
        })
        .clip(full_width, full_height);
        let Some(region) = region else {
            // 改动全在画面之外：没什么可同步的。
            self.pending = None;
            return Ok(None);
        };

        self.seq += 1;
        let picture = &mut self.picture;
        if (picture.width, picture.height) != (width, height) {
            // 画面换了尺寸：之前的变化记录对新画面没有意义。
            picture.width = width;
            picture.height = height;
            picture.pixels = vec![0; expected];
        } else if picture.pixels.is_empty() {
            // 第一帧：还没有画面时不占整帧内存，这时才分配。
            picture.pixels = vec![0; expected];
        }
        copy_region(&mut picture.pixels, width, rgba, region);
        picture.seq = self.seq;
        picture.dirty = region;

        self.pending = None;
        self.width = width;
        self.height = height;
        if full {
            self.last_full = Some(now);
        }
        Ok(Some(region))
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

    fn paint(image: &mut [u8], region: Region, v: u8) {
        for y in region.top..region.bottom {
            let row = (y as usize * usize::from(W) + region.left as usize) * 4;
            image[row..row + region.width() as usize * 4].fill(v);
        }
    }

    fn tick(millis: u64) -> Instant {
        Instant::now() + Duration::from_millis(millis)
    }

    /// 发布一次：记下变化区域，同步进缓冲，再生成快照放进槽位。
    fn publish(
        buffer: &mut FrameBuffer,
        sink: &FrameSink,
        image: &[u8],
        region: Region,
    ) -> Arc<Upload> {
        let (width, height) = (buffer.width(), buffer.height());
        buffer.note_dirty(region);
        let region = buffer
            .publish(width, height, image, Instant::now())
            .expect("尺寸相符")
            .expect("有变化就发帧");
        sink.publish(buffer.picture(), region)
    }

    #[test]
    fn new_buffer_matches_desktop_size_and_has_no_frame_yet() {
        let buf = FrameBuffer::new(4, 2);
        assert_eq!((buf.width(), buf.height()), (4, 2));
        assert_eq!(buf.seq(), 0, "还没收到画面时帧号应为 0");
        assert!(!buf.has_pending());
        assert!(
            buf.picture().pixels().is_empty(),
            "没有画面时不该占着整帧内存"
        );
    }

    #[test]
    fn publishing_with_nothing_pending_emits_nothing() {
        let mut buf = FrameBuffer::new(W, H);
        let region = buf
            .publish(W, H, &solid(W, H, 7), tick(0))
            .expect("尺寸相符");
        assert!(region.is_none(), "没有改动就不该发帧");
        assert_eq!(buf.seq(), 0);
    }

    #[test]
    fn the_first_frame_is_a_full_frame() {
        let sink = FrameSink::new();
        let mut buf = FrameBuffer::new(W, H);
        let image = solid(W, H, 0xAB);
        buf.note_dirty(Region::new(1, 1, 3, 3));
        let region = buf
            .publish(W, H, &image, tick(0))
            .expect("合法")
            .expect("有帧");
        let upload = sink.publish(buf.picture(), region);

        assert_eq!(upload.seq, 1);
        assert!(upload.is_full(), "第一帧要把整幅画面发出去");
        assert_eq!(upload.pixels.len(), usize::from(W) * usize::from(H) * 4);
        assert!(upload.pixels.iter().all(|&b| b == 0xAB));
    }

    #[test]
    fn a_snapshot_carries_only_the_changed_region() {
        let sink = FrameSink::new();
        let mut buf = FrameBuffer::new(W, H);
        let mut image = solid(W, H, 0x10);
        let _ = publish(&mut buf, &sink, &image, FULL);
        // 界面已经把整幅那一块取走：槽里没有旧快照可并。
        assert!(sink.take().is_some());

        let patch = Region::new(2, 1, 5, 3);
        paint(&mut image, patch, 0x99);
        let upload = publish(&mut buf, &sink, &image, patch);

        assert_eq!(upload.region, patch);
        assert_eq!(
            upload.pixels.len(),
            patch.width() as usize * patch.height() as usize * 4
        );
        assert!(upload.pixels.iter().all(|&b| b == 0x99));
        assert!(!upload.is_full());
    }

    #[test]
    fn a_snapshot_nobody_took_is_merged_with_the_next_one() {
        let sink = FrameSink::new();
        let mut buf = FrameBuffer::new(W, H);
        let mut image = solid(W, H, 0x10);
        let _ = publish(&mut buf, &sink, &image, FULL);
        // 界面已经把整幅那一块取走：接下来两块都没人取。
        assert!(sink.take().is_some());

        let first = Region::new(0, 4, 2, 5);
        let second = Region::new(6, 0, 8, 1);
        paint(&mut image, first, 0x44);
        let _ = publish(&mut buf, &sink, &image, first);
        paint(&mut image, second, 0x55);
        let latest = publish(&mut buf, &sink, &image, second);

        assert_eq!(
            latest.region,
            first.union(second),
            "界面跳过的两块要一起补上"
        );
        let taken = sink.take().expect("槽里有快照");
        assert_eq!(taken.region, first.union(second));
        assert!(sink.take().is_none(), "取走之后槽是空的");
    }

    #[test]
    fn a_new_epoch_drops_the_snapshot_of_the_old_one() {
        let sink = FrameSink::new();
        let mut old = FrameBuffer::new(W, H);
        let image = solid(W, H, 0x10);
        let _ = publish(&mut old, &sink, &image, FULL);

        // 重新激活：新的缓冲、新的代际，界面还没取走旧快照。
        let mut new = FrameBuffer::new(W, H);
        let fresh = solid(W, H, 0x42);
        let upload = publish(&mut new, &sink, &fresh, FULL);

        assert!(upload.is_full(), "换代的快照必须是整幅");
        assert_ne!(upload.epoch, 0);
    }

    #[test]
    fn a_requested_full_frame_overrides_a_small_region() {
        let sink = FrameSink::new();
        let mut buf = FrameBuffer::new(W, H);
        let image = solid(W, H, 0x10);
        let _ = publish(&mut buf, &sink, &image, FULL);
        assert!(sink.take().is_some(), "先把槽里那块取走");

        sink.request_full();
        let patch = Region::new(1, 1, 3, 3);
        let upload = publish(&mut buf, &sink, &image, patch);
        assert!(upload.is_full(), "界面要整幅时下一帧就是整幅");
    }

    #[test]
    fn a_receiver_only_sees_snapshots_published_after_it_subscribed() {
        let sink = FrameSink::new();
        let mut buf = FrameBuffer::new(W, H);
        let image = solid(W, H, 0x10);
        let _ = publish(&mut buf, &sink, &image, FULL);

        let mut receiver = sink.subscribe();
        assert!(receiver.take().is_none(), "订阅之前的快照不该再被取走");
        let upload = publish(&mut buf, &sink, &image, Region::new(1, 1, 3, 3));
        assert_eq!(receiver.take().map(|taken| taken.seq), Some(upload.seq));
    }

    #[test]
    fn scale_nearest_repeats_source_pixels_into_the_new_size() {
        let src = vec![1u8, 2, 3, 4, 5, 6, 7, 8];
        let out = scale_nearest(&src, 2, 1, 4, 2);
        assert_eq!(out.len(), 4 * 2 * 4);
        assert_eq!(&out[0..4], &[1, 2, 3, 4]);
        assert_eq!(&out[16..20], &[1, 2, 3, 4]);
    }

    #[test]
    fn publishing_with_the_wrong_length_is_rejected_and_keeps_the_change() {
        let mut buf = FrameBuffer::new(W, H);
        buf.note_dirty(FULL);
        let error = buf
            .publish(W, H, &solid(W, H - 1, 1), tick(0))
            .expect_err("长度不符");
        assert!(matches!(error, FrameError::SizeMismatch { .. }));
        assert!(buf.has_pending(), "改动要留着，下一帧一并同步");
    }
}
