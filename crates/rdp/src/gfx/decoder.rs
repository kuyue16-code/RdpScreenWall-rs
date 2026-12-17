//! 异步 H.264 解码器：会话线程只投递码流，解码在专职线程里做。
//!
//! 管线对异步解码器的约定（`ironrdp_egfx::decode::H264Decoder` 的文档）：
//!
//! - 每次 `submit` 至多产出一个结果，**按提交顺序**；`submit` 返回 `Err` 的那次提交不产出结果。
//! - `discard_pending` / `reset` 之后，之前那些提交不再产出任何结果。
//! - `flush` 要求把解码器压着的帧吐出来。
//!
//! 因此这里用一条带「代」的指令通道：丢弃时把代号加一并清空已到的结果。结果带着投递时的代号
//! 一起回到会话线程，代号落后的在接收端丢掉——解码线程「先查代号再发结果」挡不住加一与发送
//! 之间的那次交错，判定只能在收到结果的那一侧做。队列按提交顺序填槽，只有队头填满了才往后发——
//! 后提交的那一帧解得快，也不能抢在还压着的前一帧前面。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ironrdp_egfx::decode::{
    DecodeStatus, DecodedFrame, DecodedPicture, DecoderError, DecoderResult, H264Decoder,
    Yuv420Frame,
};
use tracing::{debug, warn};

use crate::gfx::budget::{Budget, BudgetGuard};
use crate::stats::SharedTiming;

/// 等解码线程报告「初始化好了没有」的上限。
///
/// 管线在通道打开时同步问一次，等太久会把整条连接的建立拖住。
pub(crate) const READY_TIMEOUT: Duration = Duration::from_secs(2);

/// 一帧解码出来的画面：RGBA，或者 YUV 4:2:0 平面。
///
/// YUV 平面是 AVC444 的前提：管线拿两个 4:2:0 视图合成 4:4:4，而 Windows 的 RDP 服务端
/// 只有在客户端宣告 AVC444 时才启用 H.264 硬件编码（只宣告 AVC420 时它会退回 ClearCodec）。
pub(crate) enum RawFrame {
    Rgba {
        rgba: Vec<u8>,
        width: u32,
        height: u32,
    },
    Yuv(Yuv420Frame),
}

impl std::fmt::Debug for RawFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rgba { width, height, .. } => f
                .debug_struct("RawFrame::Rgba")
                .field("width", width)
                .field("height", height)
                .finish(),
            Self::Yuv(picture) => f
                .debug_struct("RawFrame::Yuv")
                .field("width", &picture.width())
                .field("height", &picture.height())
                .finish(),
        }
    }
}

/// 一次提交的结果：出来了，还是解码器还压着它。
#[derive(Debug)]
pub(crate) enum Decoded {
    Frame(RawFrame),
    Withheld,
}

/// 解码线程里真正干活的那一半。整个后端只活在那条线程里，所以不必是 `Send`。
pub(crate) trait Backend {
    /// 解一帧码流。
    fn decode(&mut self, data: &[u8]) -> Result<Decoded, String>;
    /// 把压着的帧吐出来（管线等久了会要求）。
    fn drain(&mut self) -> Vec<Result<RawFrame, String>>;
    /// 管线放弃了还没出结果的提交：只把还压着的帧丢掉，码流状态（参数集）留着，
    /// 后面那一帧关键帧还指望着它——这正是它与 `reset` 的分别。
    fn discard(&mut self);
    /// 码流结束了：丢掉内部状态，准备接下一条以关键帧开头的新码流。
    fn reset(&mut self);
    /// 上一次 `decode` / `drain` 里花在「读回」上的时间（显卡表面 → 内存 → 拆平面），
    /// 取走即清零。硬解指标要把这部分单独记：它通常比显卡解码本身贵一个数量级。
    fn take_readback(&mut self) -> Duration {
        Duration::ZERO
    }
}

/// 结果带着投递时的代号一起回来：接收端据此认出已经作废的那几代。
type TaggedResult = (u64, DecoderResult<DecodedPicture>);

/// 每条码流各建一个后端；建不出来就是这一路没有硬解。
pub(crate) type BackendFactory = Arc<dyn Fn() -> Result<Box<dyn Backend>, String> + Send + Sync>;

/// 一条指令带着它投递时的代号：这个代号最后跟着结果回到会话线程，由接收端判断结果还算不算数。
enum Cmd {
    Submit { generation: u64, data: Vec<u8> },
    Flush,
    Reset,
    Discard,
    Shutdown,
}

/// 一次提交在队列里占的槽。
struct Slot {
    generation: u64,
    result: Option<DecoderResult<DecodedPicture>>,
}

/// 解码线程报告「初始化结果」的地方。
#[derive(Default)]
struct ReadyState {
    state: Mutex<Option<bool>>,
    changed: Condvar,
}

impl ReadyState {
    fn signal(&self, ready: bool) {
        *self.lock() = Some(ready);
        self.changed.notify_all();
    }

    /// 后端有没有明确报过初始化结果（不等待）。`None` 表示还在初始化。
    fn settled(&self) -> Option<bool> {
        *self.lock()
    }

    fn wait(&self, timeout: Duration) -> bool {
        let mut state = self.lock();
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(ready) = *state {
                return ready;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (guard, _) = self
                .changed
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(PoisonError::into_inner);
            state = guard;
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<bool>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// 交给管线的异步解码器。本结构只持有通道，因此满足 `H264Decoder: Send`。
pub(crate) struct MfH264Decoder {
    /// 解码线程不可用时为 `None`。
    commands: Option<mpsc::Sender<Cmd>>,
    results: mpsc::Receiver<TaggedResult>,
    generation: Arc<AtomicU64>,
    ready: Arc<ReadyState>,
    /// 已投递、还没取走结果的提交数。
    pending: usize,
    /// 这一路占着的硬解名额；解码器丢弃时归还。
    budget: Option<BudgetGuard>,
    thread: Option<JoinHandle<()>>,
    /// 这一路产出 YUV 4:2:0 平面（宣告 AVC444）；否则产出 RGBA（只宣告 AVC420）。
    yuv_output: bool,
}

impl MfH264Decoder {
    fn unavailable(
        results: mpsc::Receiver<TaggedResult>,
        generation: Arc<AtomicU64>,
        ready: Arc<ReadyState>,
        yuv_output: bool,
    ) -> Self {
        Self {
            commands: None,
            results,
            generation,
            ready,
            pending: 0,
            budget: None,
            thread: None,
            yuv_output,
        }
    }

    fn send(&self, command: Cmd) {
        if let Some(commands) = self.commands.as_ref()
            && commands.send(command).is_err()
        {
            debug!("解码线程已退出，指令发不出去");
        }
    }

    /// 管线放弃了这些提交：换一代、清掉已经到的结果。
    fn drop_pending(&mut self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        while self.results.try_recv().is_ok() {}
        self.pending = 0;
    }
}

/// 起一条解码线程。名额用完、后端起不来、线程起不来，都得到一个「不可用」的解码器：
/// 管线随后不宣告任何 AVC 能力集，服务端退回 ClearCodec / progressive（由本机软件解码）。
#[cfg(test)]
pub(crate) fn spawn(
    factory: BackendFactory,
    timing: Arc<SharedTiming>,
    budget: &Arc<Budget>,
    limit: usize,
) -> MfH264Decoder {
    spawn_with_wake(
        factory,
        timing,
        budget,
        limit,
        Arc::new(tokio::sync::Notify::new()),
        false,
    )
}

/// 同 [`spawn`]，另外：
/// - 解码线程每次把结果交回时叫醒 `wake` 的等待者（会话循环据此立刻取结果，不等轮询节拍）；
/// - `yuv_output` 为真时后端产出 YUV 4:2:0 平面，管线据此宣告 AVC444。
pub(crate) fn spawn_with_wake(
    factory: BackendFactory,
    timing: Arc<SharedTiming>,
    budget: &Arc<Budget>,
    limit: usize,
    wake: Arc<tokio::sync::Notify>,
    yuv_output: bool,
) -> MfH264Decoder {
    let ready = Arc::new(ReadyState::default());
    let generation = Arc::new(AtomicU64::new(0));
    let (result_tx, results) = mpsc::channel();

    let Some(guard) = budget.try_acquire(limit) else {
        warn!(
            in_use = budget.in_use(),
            limit, "硬解实例已达上限，这一路不宣告 AVC"
        );
        ready.signal(false);
        return MfH264Decoder::unavailable(results, generation, ready, yuv_output);
    };

    let (commands, command_rx) = mpsc::channel();
    let worker = {
        let ready = Arc::clone(&ready);
        std::thread::Builder::new()
            .name("h264-decode".to_owned())
            .spawn(move || run(factory, command_rx, result_tx, ready, timing, wake))
    };

    match worker {
        Ok(thread) => MfH264Decoder {
            commands: Some(commands),
            results,
            generation,
            ready,
            pending: 0,
            budget: Some(guard),
            thread: Some(thread),
            yuv_output,
        },
        Err(source) => {
            warn!(error = %source, "解码线程起不来，这一路不宣告 AVC");
            ready.signal(false);
            MfH264Decoder::unavailable(results, generation, ready, yuv_output)
        }
    }
}

fn run(
    factory: BackendFactory,
    commands: Receiver<Cmd>,
    results: Sender<TaggedResult>,
    ready: Arc<ReadyState>,
    timing: Arc<SharedTiming>,
    wake: Arc<tokio::sync::Notify>,
) {
    let mut backend = match factory() {
        Ok(backend) => {
            ready.signal(true);
            backend
        }
        Err(reason) => {
            warn!(%reason, "H.264 解码器初始化失败，这一路不宣告 AVC");
            ready.signal(false);
            return;
        }
    };

    let mut queue: VecDeque<Slot> = VecDeque::new();
    while let Ok(command) = commands.recv() {
        match command {
            Cmd::Submit {
                generation: submitted,
                data,
            } => {
                let started = Instant::now();
                let outcome = backend.decode(&data);
                let elapsed = started.elapsed();
                let readback = backend.take_readback();
                timing.record(elapsed.saturating_sub(readback));
                timing.record_readback(readback);
                queue.push_back(Slot {
                    generation: submitted,
                    result: None,
                });
                // 结果按提交顺序归位：后端可以压着不出，也可以晚一拍才吐出早先提交的画面，
                // 所以只填最早还空着的槽——写死在刚推入的这一格，会把旧画面算到更新的提交头上。
                let picture = match outcome {
                    Ok(Decoded::Frame(frame)) => Some(Ok(frame_to_picture(frame))),
                    Ok(Decoded::Withheld) => None,
                    Err(reason) => Some(Err(DecoderError::msg(reason))),
                };
                if let Some(result) = picture {
                    fill(&mut queue, result);
                }
            }
            Cmd::Flush => {
                let started = Instant::now();
                let drained = backend.drain();
                let elapsed = started.elapsed();
                let readback = backend.take_readback();
                timing.record(elapsed.saturating_sub(readback));
                timing.record_readback(readback);
                for outcome in drained {
                    if !has_empty_slot(&queue) {
                        break;
                    }
                    fill(
                        &mut queue,
                        outcome.map(frame_to_picture).map_err(DecoderError::msg),
                    );
                }
            }
            Cmd::Reset => {
                queue.clear();
                backend.reset();
            }
            // 只清队列不够：后端里还压着的那些帧会在下一次 flush 时被当成后面提交的结果吐出来。
            Cmd::Discard => {
                queue.clear();
                backend.discard();
            }
            Cmd::Shutdown => break,
        }

        // 只有队头填满了才发；接收端已经收摊（解码器被丢弃）时线程跟着结束。
        let mut sent = false;
        while let Some(slot) = queue.front() {
            if slot.result.is_none() {
                break;
            }
            let slot = queue.pop_front().expect("队头刚检查过存在");
            let result = slot.result.expect("刚检查过有结果");
            // 代号跟着结果一起走：作废的那几代由接收端丢，线程这边先查后发挡不住交错。
            if results.send((slot.generation, result)).is_err() {
                debug!("解码结果没人取了，解码线程结束");
                return;
            }
            sent = true;
        }
        if sent {
            // 结果一到就叫醒会话循环：它立刻 poll，不必等 8ms 的轮询节拍。
            wake.notify_one();
        }
    }
    debug!("解码线程结束");
}

fn frame_to_picture(frame: RawFrame) -> DecodedPicture {
    match frame {
        RawFrame::Rgba {
            rgba,
            width,
            height,
        } => DecodedPicture::Rgba(DecodedFrame::new(rgba, width, height)),
        RawFrame::Yuv(picture) => DecodedPicture::Yuv420(picture),
    }
}

fn has_empty_slot(queue: &VecDeque<Slot>) -> bool {
    queue.iter().any(|slot| slot.result.is_none())
}

/// 把结果填进最早的空槽：`Submit` 拿到的结果与 flush 吐出来的帧都按提交顺序对应那些还空着的格。
fn fill(queue: &mut VecDeque<Slot>, result: DecoderResult<DecodedPicture>) {
    if let Some(slot) = queue.iter_mut().find(|slot| slot.result.is_none()) {
        slot.result = Some(result);
    }
}

impl H264Decoder for MfH264Decoder {
    fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
        self.submit(data)?;
        let deadline = Instant::now() + READY_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.results.recv_timeout(remaining) {
                Ok((generation, result)) => {
                    if generation != self.generation.load(Ordering::SeqCst) {
                        // 属于已经作废的一代：这次同步等的是刚投递的那一帧，接着等。
                        continue;
                    }
                    self.pending = self.pending.saturating_sub(1);
                    return match result {
                        Ok(DecodedPicture::Rgba(frame)) => Ok(frame),
                        Ok(other) => Err(DecoderError::msg(format!("只应产出 RGBA：{other:?}"))),
                        Err(source) => Err(source),
                    };
                }
                Err(_) => return Err(DecoderError::msg("同步解码等不到结果")),
            }
        }
    }

    fn submit(&mut self, data: &[u8]) -> DecoderResult<DecodeStatus> {
        let Some(commands) = self.commands.as_ref() else {
            return Err(DecoderError::msg("解码器不可用"));
        };
        // 后端已明确报过起不来：解码线程随后就退出，指令接收端可能还没丢掉；
        // 这时 `send` 还会成功，所以在这里挡下来（不能靠通道断开当唯一判据）。
        if self.ready.settled() == Some(false) {
            return Err(DecoderError::msg("解码器不可用"));
        }
        let generation = self.generation.load(Ordering::SeqCst);
        commands
            .send(Cmd::Submit {
                generation,
                data: data.to_vec(),
            })
            .map_err(|_| DecoderError::msg("解码线程已退出"))?;
        self.pending += 1;
        Ok(DecodeStatus::Pending)
    }

    /// 这一路产出 YUV 4:2:0 平面：管线据此宣告 AVC444，而 Windows 的 RDP 服务端
    /// 只有在客户端宣告 AVC444 时才启用 H.264 硬件编码（只宣告 AVC420 时退回 ClearCodec）。
    fn submit_returns_yuv420(&self) -> bool {
        self.yuv_output
    }

    fn poll_decoded(&mut self) -> Option<DecoderResult<DecodedPicture>> {
        loop {
            match self.results.try_recv() {
                Ok((generation, result)) => {
                    if generation != self.generation.load(Ordering::SeqCst) {
                        // 属于已经作废的一代：既不能算到还在等的提交头上，也不该攒在通道里。
                        continue;
                    }
                    self.pending = self.pending.saturating_sub(1);
                    return Some(result);
                }
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => {
                    if self.pending == 0 {
                        return None;
                    }
                    // 解码线程没了：每一次还在等的提交都要有结局，否则管线会一直等这一帧。
                    self.pending -= 1;
                    return Some(Err(DecoderError::msg("解码线程已退出")));
                }
            }
        }
    }

    fn flush(&mut self) {
        self.send(Cmd::Flush);
    }

    fn reset(&mut self) {
        self.drop_pending();
        self.send(Cmd::Reset);
    }

    fn discard_pending(&mut self) {
        self.drop_pending();
        self.send(Cmd::Discard);
    }

    fn wait_until_ready(&mut self) -> bool {
        let dead =
            self.commands.is_none() || self.thread.as_ref().is_some_and(JoinHandle::is_finished);
        let ready = if dead {
            false
        } else {
            self.ready.wait(READY_TIMEOUT)
        };
        // 只有「确定起不来」才立刻归还名额：`dead` 是工厂报错/线程退出，`settled(false)` 是后端
        // 明确报了失败。单纯 2 秒超时可能只是这台机器初始化慢，解码线程还在跑；这时名额先留着，
        // 免得另一路挤进来导致超配——真起不来时 `Drop` 也会兜底归还。
        if !ready && (dead || self.ready.settled() == Some(false)) {
            self.budget.take();
        }
        debug!(
            ready,
            holds_budget = self.budget.is_some(),
            "解码器就绪查询"
        );
        ready
    }
}

impl Drop for MfH264Decoder {
    fn drop(&mut self) {
        if let Some(commands) = self.commands.take() {
            let _ = commands.send(Cmd::Shutdown);
        }
        // 不等解码线程：它最坏卡在一帧硬解上，会话收尾不该被它拖住。通道两端都丢了，
        // 线程下一次发结果就会自己收摊。
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gfx::budget::Budget;
    use crate::stats::Timing;
    use std::sync::mpsc as std_mpsc;

    /// 名额给足：这些测试只关心通道与生命周期，不关心预算。
    const PLENTY: usize = 8;

    /// 把码流的前 4 个字节原样写进画面的第一个像素，测试据此认结果是哪一次提交的。
    fn marker_frame(width: u32, height: u32, data: &[u8]) -> RawFrame {
        let mut rgba = vec![0u8; (width * height * 4) as usize];
        rgba[..4].copy_from_slice(&data[..4]);
        RawFrame::Rgba {
            rgba,
            width,
            height,
        }
    }

    /// 立刻出结果的后端。
    struct Solid;

    impl Backend for Solid {
        fn decode(&mut self, data: &[u8]) -> Result<Decoded, String> {
            Ok(Decoded::Frame(marker_frame(16, 16, data)))
        }

        fn drain(&mut self) -> Vec<Result<RawFrame, String>> {
            Vec::new()
        }

        fn discard(&mut self) {}

        fn reset(&mut self) {}
    }

    fn solid() -> BackendFactory {
        Arc::new(|| Ok(Box::new(Solid) as Box<dyn Backend>))
    }

    /// 把码流的前 4 个字节写进 Y 平面第一行，产出 YUV 4:2:0 画面。
    fn yuv_marker_frame(width: u32, height: u32, data: &[u8]) -> RawFrame {
        let w = u16::try_from(width).expect("测试宽");
        let h = u16::try_from(height).expect("测试高");
        let mut y = vec![0u8; usize::from(w) * usize::from(h)];
        y[..4].copy_from_slice(&data[..4]);
        let chroma_w = usize::from(w).div_ceil(2);
        let chroma_h = usize::from(h).div_ceil(2);
        let chroma = vec![0u8; chroma_w * chroma_h];
        let picture = Yuv420Frame::new(w, h, y, usize::from(w), chroma.clone(), chroma, chroma_w)
            .expect("测试的 YUV420 画面要合法");
        RawFrame::Yuv(picture)
    }

    /// 立刻出 YUV 平面结果的后端（对应产品路径：交平面、宣告 AVC444）。
    struct SolidYuv;

    impl Backend for SolidYuv {
        fn decode(&mut self, data: &[u8]) -> Result<Decoded, String> {
            Ok(Decoded::Frame(yuv_marker_frame(16, 16, data)))
        }

        fn drain(&mut self) -> Vec<Result<RawFrame, String>> {
            Vec::new()
        }

        fn discard(&mut self) {}

        fn reset(&mut self) {}
    }

    fn solid_yuv() -> BackendFactory {
        Arc::new(|| Ok(Box::new(SolidYuv) as Box<dyn Backend>))
    }

    /// 前几帧先压着不出结果，`drain` 按提交顺序把压着的帧吐出来。
    ///
    /// 不再模拟「第三帧立刻出、前两帧还压着」：结果按提交顺序归位后，`decode` 吐出的画面属于
    /// 最早还空着的提交（晚一帧输出的解码器就是这样），假后端没法再说清那是后一次提交的帧。
    struct Withholding {
        held: Vec<RawFrame>,
    }

    impl Backend for Withholding {
        fn decode(&mut self, data: &[u8]) -> Result<Decoded, String> {
            let frame = marker_frame(16, 16, data);
            if self.held.len() < 3 {
                self.held.push(frame);
                return Ok(Decoded::Withheld);
            }
            Ok(Decoded::Frame(frame))
        }

        fn drain(&mut self) -> Vec<Result<RawFrame, String>> {
            std::mem::take(&mut self.held).into_iter().map(Ok).collect()
        }

        fn discard(&mut self) {
            self.held.clear();
        }

        fn reset(&mut self) {
            self.held.clear();
        }
    }

    fn withholding() -> BackendFactory {
        Arc::new(|| Ok(Box::new(Withholding { held: Vec::new() }) as Box<dyn Backend>))
    }

    /// 出一帧之前先等一道闸门，测试用来把「还没出结果」变成确定的事。
    struct Gated {
        gate: std_mpsc::Receiver<()>,
    }

    impl Backend for Gated {
        fn decode(&mut self, data: &[u8]) -> Result<Decoded, String> {
            let _ = self.gate.recv();
            Ok(Decoded::Frame(marker_frame(16, 16, data)))
        }

        fn drain(&mut self) -> Vec<Result<RawFrame, String>> {
            Vec::new()
        }

        fn discard(&mut self) {}

        fn reset(&mut self) {}
    }

    fn ready(decoder: &mut MfH264Decoder) {
        assert!(decoder.wait_until_ready(), "后端应该起得来");
    }

    fn marker(picture: &DecodedPicture) -> [u8; 4] {
        match picture {
            DecodedPicture::Rgba(frame) => frame.data()[..4].try_into().expect("四个字节"),
            other => panic!("只应产出 RGBA：{other:?}"),
        }
    }

    fn poll_until(decoder: &mut MfH264Decoder) -> DecodedPicture {
        for _ in 0..2_000 {
            if let Some(result) = decoder.poll_decoded() {
                return result.expect("这一帧应该解得出来");
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("等了 2 秒还没有结果");
    }

    #[test]
    fn results_come_back_in_submission_order() {
        let mut decoder = spawn(
            solid(),
            Arc::new(SharedTiming::default()),
            &Budget::new(),
            PLENTY,
        );
        ready(&mut decoder);

        for tag in [1u8, 2, 3] {
            assert!(matches!(
                decoder.submit(&[tag, 0, 0, 0]).expect("投递"),
                DecodeStatus::Pending
            ));
        }

        let first = marker(&poll_until(&mut decoder));
        let second = marker(&poll_until(&mut decoder));
        let third = marker(&poll_until(&mut decoder));
        assert_eq!(first, [1, 0, 0, 0]);
        assert_eq!(second, [2, 0, 0, 0]);
        assert_eq!(third, [3, 0, 0, 0]);
        assert!(decoder.poll_decoded().is_none(), "三次提交只出三个结果");
    }

    #[test]
    fn nothing_to_poll_before_any_submission() {
        let mut decoder = spawn(
            solid(),
            Arc::new(SharedTiming::default()),
            &Budget::new(),
            PLENTY,
        );
        ready(&mut decoder);
        assert!(decoder.poll_decoded().is_none());
    }

    /// 解码器产出 YUV 4:2:0 平面并据此宣告 AVC444——Windows RDP 服务端只在 AVC444 下
    /// 才启用 H.264 硬件编码；没有这个标志它会回到 ClearCodec 光栅。
    #[test]
    fn the_decoder_advertises_avc444_by_returning_yuv_planes() {
        let mut decoder = spawn_with_wake(
            solid_yuv(),
            Arc::new(SharedTiming::default()),
            &Budget::new(),
            PLENTY,
            Arc::new(tokio::sync::Notify::new()),
            true,
        );
        ready(&mut decoder);
        assert!(decoder.submit_returns_yuv420());
        decoder.submit(&[7, 0, 0, 0]).expect("投递");
        match poll_until(&mut decoder) {
            DecodedPicture::Yuv420(picture) => {
                assert_eq!((picture.width(), picture.height()), (16, 16));
            }
            other => panic!("应产出 YUV 4:2:0 平面：{other:?}"),
        }
    }

    /// 解码线程出结果后要叫醒会话循环：否则主循环只能等 8ms 的轮询节拍，白白多出延迟。
    #[test]
    fn a_decoded_picture_wakes_the_waiter() {
        let wake = Arc::new(tokio::sync::Notify::new());
        let mut decoder = spawn_with_wake(
            solid(),
            Arc::new(SharedTiming::default()),
            &Budget::new(),
            PLENTY,
            Arc::clone(&wake),
            false,
        );
        ready(&mut decoder);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio 运行时");
        runtime.block_on(async {
            decoder.submit(&[5, 0, 0, 0]).expect("投递");
            tokio::time::timeout(Duration::from_secs(2), wake.notified())
                .await
                .expect("解码出结果应立刻唤醒等待者");
            assert_eq!(marker(&poll_until(&mut decoder)), [5, 0, 0, 0]);
        });
    }

    #[test]
    fn discarding_drops_the_results_of_earlier_submissions() {
        let (gate_tx, gate_rx) = std_mpsc::channel::<()>();
        // `Receiver` 没有 `try_clone`：闸门只有一份，锁里交给第一条码流的后端。
        let gate = Mutex::new(Some(gate_rx));
        let factory: BackendFactory = Arc::new(move || {
            Ok(Box::new(Gated {
                gate: gate.lock().expect("闸门").take().expect("闸门只取一次"),
            }) as Box<dyn Backend>)
        });
        let mut decoder = spawn(
            factory,
            Arc::new(SharedTiming::default()),
            &Budget::new(),
            PLENTY,
        );
        ready(&mut decoder);

        decoder.submit(&[1, 0, 0, 0]).expect("投递");
        decoder.discard_pending();
        // 旧的那一帧现在才解完：它的结果必须被丢掉，不能算到后面这次提交头上。
        gate_tx.send(()).expect("开闸");

        decoder.submit(&[2, 0, 0, 0]).expect("投递");
        gate_tx.send(()).expect("开闸");

        assert_eq!(marker(&poll_until(&mut decoder)), [2, 0, 0, 0]);
        // 这一句现在真的会去看通道：旧的那一帧若还带着当前代号留在里面，这里就会把它交出来。
        assert!(decoder.poll_decoded().is_none(), "旧的那一帧不该再有结果");
    }

    /// 丢弃必须连后端里还压着的那一帧一起丢掉：否则它会在下一次 flush 时顶掉后面提交的那一格。
    #[test]
    fn a_discarded_withheld_picture_never_fills_a_later_slot() {
        let mut decoder = spawn(
            withholding(),
            Arc::new(SharedTiming::default()),
            &Budget::new(),
            PLENTY,
        );
        ready(&mut decoder);

        decoder.submit(&[1, 0, 0, 0]).expect("投递");
        assert!(decoder.poll_decoded().is_none(), "这一帧还压在解码器里");
        decoder.discard_pending();

        decoder.submit(&[2, 0, 0, 0]).expect("投递");
        decoder.flush();
        assert_eq!(marker(&poll_until(&mut decoder)), [2, 0, 0, 0]);
    }

    /// 晚一帧才出结果的后端：每次 `decode` 吐出上一次提交的画面，把这一次的压着；
    /// `drain` 把最后压着的那一帧吐出来。
    struct OneLate {
        held: Option<RawFrame>,
    }

    impl Backend for OneLate {
        fn decode(&mut self, data: &[u8]) -> Result<Decoded, String> {
            let previous = self.held.replace(marker_frame(16, 16, data));
            match previous {
                Some(frame) => Ok(Decoded::Frame(frame)),
                None => Ok(Decoded::Withheld),
            }
        }

        fn drain(&mut self) -> Vec<Result<RawFrame, String>> {
            self.held.take().into_iter().map(Ok).collect()
        }

        fn discard(&mut self) {
            self.held = None;
        }

        fn reset(&mut self) {
            self.held = None;
        }
    }

    /// 结果迟到一拍也算在它自己那次提交头上：后端吐出的是上一次提交的画面，
    /// 不能顺着刚推入的槽写进更新的提交里。
    #[test]
    fn a_picture_that_arrives_one_submission_late_keeps_submission_order() {
        let factory: BackendFactory =
            Arc::new(|| Ok(Box::new(OneLate { held: None }) as Box<dyn Backend>));
        let mut decoder = spawn(
            factory,
            Arc::new(SharedTiming::default()),
            &Budget::new(),
            PLENTY,
        );
        ready(&mut decoder);

        for tag in [1u8, 2, 3] {
            decoder.submit(&[tag, 0, 0, 0]).expect("投递");
        }
        decoder.flush();
        assert_eq!(marker(&poll_until(&mut decoder)), [1, 0, 0, 0]);
        assert_eq!(marker(&poll_until(&mut decoder)), [2, 0, 0, 0]);
        assert_eq!(marker(&poll_until(&mut decoder)), [3, 0, 0, 0]);
    }

    #[test]
    fn a_reset_starts_over_with_nothing_pending() {
        let mut decoder = spawn(
            solid(),
            Arc::new(SharedTiming::default()),
            &Budget::new(),
            PLENTY,
        );
        ready(&mut decoder);

        decoder.submit(&[1, 0, 0, 0]).expect("投递");
        decoder.reset();
        assert!(decoder.poll_decoded().is_none(), "重置后没有待取的结果");

        decoder.submit(&[2, 0, 0, 0]).expect("投递");
        assert_eq!(marker(&poll_until(&mut decoder)), [2, 0, 0, 0]);
    }

    #[test]
    fn withheld_submissions_wait_for_flush_and_keep_their_order() {
        let mut decoder = spawn(
            withholding(),
            Arc::new(SharedTiming::default()),
            &Budget::new(),
            PLENTY,
        );
        ready(&mut decoder);

        for tag in [1u8, 2, 3] {
            decoder.submit(&[tag, 0, 0, 0]).expect("投递");
        }
        // 三帧全还压在解码器里：谁也不能先出结果，只能等 flush 的 drain 按提交顺序补上。
        assert!(decoder.poll_decoded().is_none(), "队头还没出结果");

        decoder.flush();
        assert_eq!(marker(&poll_until(&mut decoder)), [1, 0, 0, 0]);
        assert_eq!(marker(&poll_until(&mut decoder)), [2, 0, 0, 0]);
        assert_eq!(marker(&poll_until(&mut decoder)), [3, 0, 0, 0]);
    }

    #[test]
    fn a_backend_that_cannot_start_is_never_ready() {
        let budget = Budget::new();
        let factory: BackendFactory = Arc::new(|| Err("没有能走显卡的解码器".to_owned()));
        let mut decoder = spawn(factory, Arc::new(SharedTiming::default()), &budget, PLENTY);
        assert!(!decoder.wait_until_ready());
        assert_eq!(budget.in_use(), 0, "起不来的解码器要立即归还名额");
        assert!(
            decoder.submit(&[1, 0, 0, 0]).is_err(),
            "不可用的解码器不接码流"
        );
    }

    #[test]
    fn a_decoder_over_the_budget_is_never_ready() {
        let budget = Budget::new();
        let _taken = budget.try_acquire(1).expect("占住名额");
        let mut decoder = spawn(solid(), Arc::new(SharedTiming::default()), &budget, 1);
        assert!(!decoder.wait_until_ready());
    }

    /// 后端还在初始化（2 秒内没就绪）时名额要先留着：超时不等于失败，
    /// 提前归还会让后面那一路挤进来变成超配。
    #[test]
    fn a_slow_start_keeps_its_budget_until_it_reports_failure() {
        use std::sync::mpsc as std_mpsc;

        let budget = Budget::new();
        let (gate_tx, gate_rx) = std_mpsc::channel::<()>();
        let gate_rx = std::sync::Mutex::new(gate_rx);
        let factory: BackendFactory = Arc::new(move || {
            let _ = gate_rx
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .recv();
            Ok(Box::new(Solid) as Box<dyn Backend>)
        });
        let mut decoder = spawn(factory, Arc::new(SharedTiming::default()), &budget, PLENTY);
        assert!(!decoder.wait_until_ready(), "2 秒内没就绪");
        assert_eq!(budget.in_use(), 1, "还在初始化的解码器不能提前归还名额");
        // 放后端收摊，别把线程挂着。
        drop(gate_tx);
    }

    #[test]
    fn decode_durations_reach_the_shared_timing() {
        let timing = Arc::new(SharedTiming::default());
        let factory: BackendFactory = Arc::new(|| Ok(Box::new(Slow) as Box<dyn Backend>));
        let mut decoder = spawn(factory, Arc::clone(&timing), &Budget::new(), PLENTY);
        ready(&mut decoder);

        decoder.submit(&[1, 0, 0, 0]).expect("投递");
        poll_until(&mut decoder);

        let sample = timing.take();
        assert!(sample.max_us >= 2_000, "后端睡了 2ms：{sample:?}");
        assert_eq!(timing.take(), Timing::default(), "结算后要清空");
    }

    /// 故意慢一点的后端，让耗时不至于被整微秒截成 0。
    struct Slow;

    impl Backend for Slow {
        fn decode(&mut self, data: &[u8]) -> Result<Decoded, String> {
            std::thread::sleep(Duration::from_millis(2));
            Ok(Decoded::Frame(marker_frame(16, 16, data)))
        }

        fn drain(&mut self) -> Vec<Result<RawFrame, String>> {
            Vec::new()
        }

        fn discard(&mut self) {}

        fn reset(&mut self) {}
    }
}
