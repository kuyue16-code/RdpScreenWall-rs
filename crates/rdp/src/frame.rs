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
    ///
    /// 画面还没填充、或者区域越界时返回空 `Vec`（而不是 panic）：这是公开 API，调用方按原样处理
    /// 一块空快照即可。正常路径上区域已由 [`FrameSink::publish`] 裁进画面之内，不会走到这一支。
    pub fn copy_region(&self, region: Region) -> Vec<u8> {
        let stride = usize::from(self.width) * 4;
        let expected = stride * usize::from(self.height);
        debug_assert!(
            self.pixels.len() == expected,
            "画面还没填充就取快照（{} 字节，应为 {expected} 字节）：发布路径保证先同步进缓冲",
            self.pixels.len()
        );
        let row_bytes = region.stride_bytes();
        let mut out = Vec::with_capacity(row_bytes * region.height() as usize);
        for y in region.top..region.bottom {
            let at = y as usize * stride + region.left as usize * 4;
            let Some(row) = self.pixels.get(at..at + row_bytes) else {
                // 越界或画面还没填充：给一块空快照，别在公开 API 里 panic。
                return Vec::new();
            };
            out.extend_from_slice(row);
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
/// 槽上的锁只保护「指针交换」：会话线程拷像素、界面线程取快照都在锁外，谁也不等谁。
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
    ///
    /// 锁只在两瞬间持有：读出上一块的区域、换上新的快照。拷像素在锁外做——合并或整幅时那是
    /// 一次整帧拷贝（1080p RGBA 约 8 MB），界面线程不该在旁边等着。只有会话线程会发布，
    /// 所以两次加锁之间不会有第二次发布；界面若恰好在这期间取走了上一块，我们存进去的这块
    /// 只是多盖了一块它已经有的区域，不会丢数据。
    pub fn publish(&self, picture: &Picture, region: Region) -> Arc<Upload> {
        let (width, height) = (u32::from(picture.width), u32::from(picture.height));
        let region = {
            let slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
            let merged = match slot.as_ref() {
                Some(previous) if previous.epoch == picture.epoch => previous.region.union(region),
                _ => region,
            };
            if self.full_requested.swap(false, Ordering::Relaxed) {
                Region::full(width, height)
            } else {
                merged
            }
        };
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
        *self.slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&upload));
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

    /// 从行距为 `width × 4` 的整幅画面里取出某块区域的像素，按行紧密排列。
    fn region_of(image: &[u8], width: u16, region: Region) -> Vec<u8> {
        let stride = usize::from(width) * 4;
        let row_bytes = region.stride_bytes();
        let mut out = Vec::new();
        for y in region.top..region.bottom {
            let at = y as usize * stride + region.left as usize * 4;
            out.extend_from_slice(&image[at..at + row_bytes]);
        }
        out
    }

    /// 从一块紧凑打包的快照里取出其中某个子区域的像素。
    fn packed_region(upload: &Upload, region: Region) -> Vec<u8> {
        let row_bytes = region.stride_bytes();
        let mut out = Vec::new();
        for y in region.top..region.bottom {
            let at = (y - upload.region.top) as usize * upload.region.stride_bytes()
                + (region.left - upload.region.left) as usize * 4;
            out.extend_from_slice(&upload.pixels[at..at + row_bytes]);
        }
        out
    }

    fn tick(millis: u64) -> Instant {
        Instant::now() + Duration::from_millis(millis)
    }

    /// 把缓冲同步到「整幅都已是最新」的状态：先来一次整帧同步。
    fn warmed(image: &[u8]) -> FrameBuffer {
        let mut buf = FrameBuffer::new(W, H);
        buf.note_dirty(FULL);
        buf.publish(W, H, image, Instant::now())
            .expect("第一帧")
            .expect("有帧");
        buf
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

        /// 画面内的一块随机区域（宽高至少 1）。
        fn region(&mut self) -> Region {
            let left = (self.next() % u64::from(W)) as u32;
            let top = (self.next() % u64::from(H)) as u32;
            let right =
                (u64::from(left) + 1 + self.next() % u64::from(W) / 2).min(u64::from(W)) as u32;
            let bottom =
                (u64::from(top) + 1 + self.next() % u64::from(H) / 2).min(u64::from(H)) as u32;
            Region::new(left, top, right, bottom)
        }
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
        assert_eq!(
            packed_region(&latest, first),
            vec![0x44; first.width() as usize * first.height() as usize * 4],
            "合并后的快照里第一块是它自己的像素"
        );
        assert_eq!(
            packed_region(&latest, second),
            vec![0x55; second.width() as usize * second.height() as usize * 4],
            "合并后的快照里第二块是它自己的像素"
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

        // 重新激活：新的缓冲、新的代际。新缓冲的画面先同步好，但故意不往槽里放，
        // 槽里留着的仍是界面没取走的旧代整幅快照。
        let mut new = FrameBuffer::new(W, H);
        let fresh = solid(W, H, 0x42);
        new.note_dirty(FULL);
        let _ = new
            .publish(W, H, &fresh, tick(0))
            .expect("尺寸相符")
            .expect("有帧");

        let small = Region::new(3, 3, 6, 6);
        let upload = sink.publish(new.picture(), small);

        assert_ne!(upload.epoch, old.picture().epoch(), "换代了");
        assert_eq!(upload.region, small, "旧代的整幅快照不该被并进新代的这一块");
        assert!(upload.pixels.iter().all(|&b| b == 0x42));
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

    #[test]
    fn later_frames_copy_only_what_changed() {
        let mut image = solid(W, H, 0x11);
        let mut buf = warmed(&image);

        // 画面上两处变了，其中一处没有报告：没报告的那处不该被抄进缓冲。
        let reported = Region::new(2, 3, 9, 7);
        paint(&mut image, reported, 0x22);
        paint(&mut image, Region::new(30, 20, 34, 23), 0x99);
        buf.note_dirty(reported);
        let region = buf
            .publish(W, H, &image, tick(20))
            .expect("第二帧")
            .expect("有改动就该发帧");
        let picture = buf.picture();

        assert_eq!(picture.seq(), 2);
        assert_eq!(region, reported);
        assert_eq!(picture.dirty(), reported);
        assert!(
            region_of(picture.pixels(), W, reported)
                .iter()
                .all(|&b| b == 0x22)
        );
        assert!(
            region_of(picture.pixels(), W, Region::new(30, 20, 34, 23))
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
        let region = buf
            .publish(W, H, &image, tick(40))
            .expect("第二帧")
            .expect("有改动");
        let picture = buf.picture();

        assert_eq!(region, first.union(second));
        assert_eq!(
            region_of(picture.pixels(), W, first),
            vec![0x44; first.width() as usize * first.height() as usize * 4]
        );
        assert_eq!(
            region_of(picture.pixels(), W, second),
            vec![0x55; second.width() as usize * second.height() as usize * 4]
        );
    }

    #[test]
    fn every_published_frame_equals_the_whole_picture() {
        // 无论改动多零碎、中间跳过多少帧，同步进缓冲的画面都必须与整幅画面逐字节相同。
        let mut rng = Rng(0x5EED);
        let mut image = solid(W, H, 0);
        let mut buf = warmed(&image);

        let mut published = 1;
        for step in 1..=600u64 {
            let patch = rng.region();
            paint(&mut image, patch, (step % 251) as u8);
            buf.note_dirty(patch);

            // 每三步压掉两帧，模拟刷新上限低于画面到达率。
            if step % 3 != 0 {
                continue;
            }
            buf.publish(W, H, &image, tick(step))
                .expect("尺寸相符")
                .expect("有改动");
            published += 1;
            assert_eq!(buf.picture().seq(), published);
            assert_eq!(
                buf.picture().pixels(),
                image,
                "第 {published} 帧应与整幅画面相同"
            );
        }
        assert_eq!(published, 201);
    }

    #[test]
    fn snapshots_never_lose_pixels_when_the_ui_skips_frames() {
        // 随机发布若干次不同区域，界面有时取、有时不取：每取到一块快照，它的像素都必须等于
        // 整幅画面里对应区域的内容——界面跳帧不会漏像素。
        let mut rng = Rng(0xC0FFEE);
        let sink = FrameSink::new();
        let mut buf = FrameBuffer::new(W, H);
        let mut image = solid(W, H, 0);
        let _ = publish(&mut buf, &sink, &image, FULL);
        assert!(sink.take().is_some(), "界面先取走第一块整幅");

        let mut taken = 0;
        for step in 1..=600u64 {
            let patch = rng.region();
            paint(&mut image, patch, (step % 251) as u8 + 1);
            buf.note_dirty(patch);
            // 时间照常流逝：周期性整帧同步也会在这一串里出现，快照照样要对得上。
            let Some(region) = buf
                .publish(W, H, &image, tick(step * 30))
                .expect("尺寸相符")
            else {
                continue;
            };
            let _ = sink.publish(buf.picture(), region);

            // 界面大约每三帧才取一次：中间的快照要靠合并补上。
            if step % 3 != 0 {
                continue;
            }
            let upload = sink.take().expect("槽里有快照");
            assert_eq!(
                upload.pixels,
                region_of(&image, W, upload.region),
                "第 {step} 步取到的快照与整幅画面对不上"
            );
            taken += 1;
        }
        assert!(taken > 0, "界面至少取到过一块快照");
    }

    #[test]
    fn a_reader_never_sees_a_half_written_snapshot() {
        // 界面线程不停取快照，会话线程同时发布：取到的每一块都必须自洽（帧号与像素来自同一次发布）。
        const STEPS: u64 = 400;

        let sink = FrameSink::new();
        let mut buf = FrameBuffer::new(W, H);
        let image = solid(W, H, 1);
        buf.note_dirty(FULL);
        let region = buf
            .publish(W, H, &image, Instant::now())
            .expect("第一帧")
            .expect("有帧");
        let _ = sink.publish(buf.picture(), region);

        let reader = {
            let sink = Arc::clone(&sink);
            std::thread::spawn(move || {
                let mut seen = 0u32;
                loop {
                    let Some(upload) = sink.take() else {
                        std::thread::yield_now();
                        continue;
                    };
                    // 第 n 帧是纯色 n（模 256）：帧号和像素必须来自同一次发布。
                    let expected = (upload.seq % 256) as u8;
                    assert!(
                        upload.pixels.iter().all(|&byte| byte == expected),
                        "快照里混进了别的帧的像素"
                    );
                    seen += 1;
                    if upload.seq == STEPS + 1 {
                        return seen;
                    }
                }
            })
        };

        for step in 1..=STEPS {
            let image = solid(W, H, ((step + 1) % 256) as u8);
            buf.note_dirty(FULL);
            let region = buf
                .publish(W, H, &image, tick(step))
                .expect("尺寸相符")
                .expect("有帧");
            let _ = sink.publish(buf.picture(), region);
        }
        let seen = reader.join().expect("读取线程不应崩溃");
        assert!(seen > 0, "界面线程应当取到过快照");
    }

    /// 每块缓冲有独立的代际号，发布不会换代：界面靠它在重新激活后丢掉旧纹理。
    #[test]
    fn each_buffer_gets_its_own_epoch_and_publishing_keeps_it() {
        let a = FrameBuffer::new(W, H);
        let b = FrameBuffer::new(W, H);
        assert_ne!(
            a.picture().epoch(),
            b.picture().epoch(),
            "两块缓冲的代际号应不同"
        );

        let mut buf = FrameBuffer::new(W, H);
        let epoch = buf.picture().epoch();
        buf.note_dirty(FULL);
        buf.publish(W, H, &solid(W, H, 3), tick(0))
            .expect("尺寸相符")
            .expect("有帧");
        assert_eq!(buf.picture().epoch(), epoch, "发布不换代");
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
        let region = buf
            .publish(W, H, &image, tick(long))
            .expect("尺寸相符")
            .expect("有改动");
        assert_eq!(region, later, "没确认画满前不该做整帧同步");

        // 服务端报来整屏后，周期性整帧同步才恢复。
        buf.note_dirty(Region::full(u32::from(W), u32::from(H)));
        let whole = buf
            .publish(W, H, &image, tick(long + 1))
            .expect("尺寸相符")
            .expect("有改动");
        assert!(whole.is_full(u32::from(W), u32::from(H)));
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
        let region = buf
            .publish(W, H, &updated, tick(long))
            .expect("尺寸相符")
            .expect("有改动");
        assert_eq!(region, patch, "失效后只做局部同步");
        assert_eq!(
            region_of(buf.picture().pixels(), W, Region::new(0, 0, 1, 1)),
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
        let region = buf
            .publish(2, 2, &image, tick(1))
            .expect("尺寸相符")
            .expect("有改动");
        assert_eq!(region, Region::new(0, 0, 1, 1), "垫底后只做局部");
        assert_eq!(
            region_of(buf.picture().pixels(), 2, Region::new(1, 1, 2, 2)),
            vec![9; 4]
        );
        assert_eq!(
            region_of(buf.picture().pixels(), 2, Region::new(0, 0, 1, 1)),
            vec![0x33; 4]
        );
    }

    #[test]
    fn resolution_change_starts_over_with_a_full_frame() {
        let mut buf = FrameBuffer::new(2, 1);
        buf.note_dirty(Region::full(2, 1));
        buf.publish(2, 1, &solid(2, 1, 0x11), tick(0))
            .expect("第一帧");

        // 动态分辨率把画面改成 4×2：缓冲按新尺寸重建，这一帧必须是整幅。
        buf.note_dirty(Region::new(1, 0, 2, 1));
        let region = buf
            .publish(4, 2, &solid(4, 2, 0x33), tick(10))
            .expect("新尺寸")
            .expect("有帧");
        assert_eq!(buf.picture().size(), (4, 2));
        assert_eq!(buf.picture().pixels().len(), 32);
        assert!(buf.picture().pixels().iter().all(|&b| b == 0x33));
        assert!(region.is_full(4, 2));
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
        let region = buf
            .publish(W, H, &image, tick(now))
            .expect("第九秒")
            .expect("有帧");
        assert_eq!(region, small);

        // 超过间隔：哪怕只变了一个像素，也整幅重新对齐并告诉界面「整幅都变了」。
        now += 1_500;
        let pixel = Region::new(7, 9, 8, 10);
        paint(&mut image, pixel, 0x88);
        buf.note_dirty(pixel);
        let region = buf
            .publish(W, H, &image, tick(now))
            .expect("第十秒")
            .expect("有帧");
        assert!(region.is_full(W as u32, H as u32));
        assert_eq!(buf.picture().pixels(), image);

        // 之后的小改动回到局部同步。
        now += 100;
        buf.note_dirty(pixel);
        let region = buf
            .publish(W, H, &image, tick(now))
            .expect("之后")
            .expect("有帧");
        assert_eq!(region, pixel);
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
        let buf = warmed(&image);

        // 窄区域：逐行抄，行里不含区域之外的内容。
        let narrow = Region::new(3, 4, 7, 9);
        assert_eq!(
            buf.picture().copy_region(narrow),
            region_of(&image, W, narrow)
        );

        // 整行宽：整块连着抄。
        let wide = Region::new(0, 2, u32::from(W), 6);
        assert_eq!(buf.picture().copy_region(wide), region_of(&image, W, wide));

        // 整幅。
        assert_eq!(buf.picture().copy_region(FULL), image);
    }

    /// 越界区域不 panic：这是公开 API，不能靠一条没写下来的不变式撑着。
    #[test]
    fn a_region_outside_the_picture_yields_an_empty_snapshot() {
        let image = solid(W, H, 0x11);
        let buf = warmed(&image);

        // 区域的上沿跑到画面之外：给空快照，而不是切片越界。
        assert!(
            buf.picture()
                .copy_region(Region::new(0, u32::from(H), u32::from(W), u32::from(H) + 2))
                .is_empty()
        );
        // 画面之内的区域照常抄。
        let inside = Region::new(1, 1, 3, 3);
        assert_eq!(
            buf.picture().copy_region(inside),
            region_of(&image, W, inside)
        );
    }

    #[test]
    fn a_narrow_change_copies_only_its_own_bytes() {
        // 一条竖着的窄条：抄进去的字节应当只有这一条的，不连带整行。
        let mut image = solid(W, H, 0x11);
        let mut buf = warmed(&image);
        let strip = Region::new(5, 0, 6, u32::from(H));
        paint(&mut image, strip, 0x5A);
        buf.note_dirty(strip);
        buf.publish(W, H, &image, tick(2))
            .expect("帧")
            .expect("有帧");
        assert_eq!(buf.picture().pixels(), image);
        assert_eq!(
            buf.picture()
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
        let region = buf.publish(W, H, &image, tick(1)).expect("尺寸相符");
        assert!(region.is_none(), "画面外的改动不该发帧");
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
        let region = buf
            .publish(W, H, &image, tick(30))
            .expect("帧")
            .expect("有帧");
        assert_eq!(region, Region::new(0, 0, 12, 12));
        assert_eq!(buf.picture().pixels(), image);
    }
}
