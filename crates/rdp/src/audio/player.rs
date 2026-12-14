//! 远程声音的播放端：把协议端交来的每一段声音送进本机的默认播放设备。
//!
//! 协议库 0.17 自带的播放后端（`ironrdp-rdpsnd-native`）这里用不上：它把播放数据流建好之后从不启动，
//! 设备实际上收不到任何数据（上游从 0.8.0 起才调用「启动」，而那一代要求更新的协议库）。所以播放端
//! 是本工程自己写的，直接对着音频库 `cpal`，规矩有三条：
//!
//! - **数据流建好就启动**，并且有一条在本机播放设备上跑的用例，核对送进去的声音确实按实时的速度
//!   被设备取走（测试里标了 `ignore` 的那一条，改动这里之后手动跑）。
//! - **播放回调里不做会等人的事。** 设备每隔约 10 毫秒来取一批声音，回调只从缓冲里取现成的，不够
//!   就补静音；它不打开设备、不读消息、不写日志，缓冲的锁也只在一次拷贝的时间里拿着。旧后端的回调
//!   在没有声音时会原地等上最长 4 秒；回调跑在设备自己的线程上，要停它就得等这条线程空下来——而
//!   停下来的人正是会话线程，画面与键鼠会跟着停住。
//! - **关播放不等设备。** 会话线程只说一声「停」就继续收画面，数据流由播放线程自己去停。
//!
//! 缓冲的目标是「比设备多攒 100 毫秒」：网络抖一下声音不断，代价是声音晚 100 毫秒。之后迟迟没有
//! 新的声音时最多再等 50 毫秒，就把已有的放出来——短于 100 毫秒的提示音攒不满，也得出声。缓冲里
//! 攒到 250 毫秒以上，说明设备停过一阵或者两边的时钟有偏差，这时丢掉最旧的声音追回进度。

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait as _, HostTrait as _, StreamTrait as _};
use cpal::{BufferSize, StreamConfig};
use ironrdp_rdpsnd::client::RdpsndClientHandler;
use ironrdp_rdpsnd::pdu::{AudioFormat, AudioFormatFlags, PitchPdu, VolumePdu, WaveFormat};
use tracing::{debug, warn};

/// 向目标机声明的唯一一种声音格式：44.1kHz、双声道、16 位 PCM（CD 音质），不压缩。
///
/// 有声响时每路约 1.4Mbps。更省流量的是 Opus，但解码要带一个 C 语言的库，构建环境就得跟着变，所以
/// 不声明它——Windows 服务端见客户端不声明 Opus，就改送 PCM。
pub(super) const CD_QUALITY: AudioFormat = AudioFormat {
    format: WaveFormat::PCM,
    n_channels: 2,
    n_samples_per_sec: 44_100,
    n_avg_bytes_per_sec: 176_400,
    n_block_align: 4,
    bits_per_sample: 16,
    data: None,
};

/// 缓冲里攒够这么多声音才开始放。
const TARGET_LATENCY: Duration = Duration::from_millis(100);
/// 攒声音时，上一段声音之后最多再等这么久；还不来新的，就把已有的放出来。短于
/// [`TARGET_LATENCY`] 的提示音攒不满目标，不能因为这样就一直不出声。
const WAIT_FOR_MORE: Duration = Duration::from_millis(50);
/// 缓冲里的声音超过这个数就丢掉最旧的，追回进度。
const CATCH_UP_LATENCY: Duration = Duration::from_millis(250);
/// 缓冲的硬上限：播放设备打不开时声音还在进来，只能留这么多。
const MAX_LATENCY: Duration = Duration::from_secs(1);

/// 设备出问题时隔多久再试。测试把它们调短。
#[derive(Debug, Clone, Copy)]
struct Delays {
    /// 打不开设备时的重试间隔。
    cannot_open: Duration,
    /// 设备打开之后出了差错，隔多久再打开；接连出错就一次比一次等得久（见 [`Self::after_losses`]）。
    device_lost: Duration,
}

impl Delays {
    /// 重开的间隔最多翻倍这么多次：半秒翻六次是 32 秒。
    const MAX_DOUBLINGS: u32 = 6;

    fn default() -> Self {
        Self {
            cannot_open: Duration::from_secs(2),
            device_lost: Duration::from_millis(500),
        }
    }

    /// 设备接连出错第 `losses` 次之后隔多久再打开：半秒、一秒、两秒……最长 32 秒。
    ///
    /// 拔掉耳机这类事出错一次就过去了，所以头几次等得短。一个一打开就出错的设备则会被不停地
    /// 打开、拆掉：越等越久才不白占处理器，音频库在出错的路上留下的系统资源也攒不起来。
    fn after_losses(&self, losses: u32) -> Duration {
        self.device_lost
            .saturating_mul(1_u32 << losses.saturating_sub(1).min(Self::MAX_DOUBLINGS))
    }
}

/// 一路数据流正常工作了这么久之后再出错，就算新的一次事故，不与之前的出错连着数。
const SETTLED_AFTER: Duration = Duration::from_secs(10);

/// 第几次失败要写日志：头三次照记，之后每 15 次记一次（重试间隔两秒时约每半分钟一次）。
fn is_worth_logging(failures: u32) -> bool {
    failures <= 3 || failures % 15 == 0
}

/// 某种时长在这个采样率下有多少帧。
fn frames_in(rate: u32, latency: Duration) -> usize {
    let millis = u64::try_from(latency.as_millis()).unwrap_or(u64::MAX);
    usize::try_from(u64::from(rate).saturating_mul(millis) / 1000).unwrap_or(usize::MAX)
}

/// 待播放的声音与出声的节奏。会话线程往里放（[`Self::push`]），设备的播放回调往外取（[`Self::fill`]）。
struct Playout {
    /// 每帧几个采样（一个声道一个）。
    channels: usize,
    /// 攒够多少帧才开始放、超过多少帧要追进度、最多留多少帧。
    target: usize,
    /// 攒声音时，上一段声音之后最多等设备来取这么多帧。
    wait_for_more: usize,
    catch_up: usize,
    max: usize,
    buffer: Mutex<Buffer>,
    /// 已经交给设备的帧数。
    played: AtomicU64,
    /// 该交一整批声音却不够的次数；一段声音放完时也算一次。
    underruns: AtomicU64,
    /// 为了追进度丢掉的帧数。
    skipped: AtomicU64,
}

/// 缓冲里的内容。只在持锁时改动。
#[derive(Debug, Default)]
struct Buffer {
    /// 左右声道交错的采样，先来的在前。
    samples: VecDeque<i16>,
    /// 正在攒声音：攒到目标之前，交给设备的都是静音。
    priming: bool,
    /// 攒声音期间，上一段声音之后设备已经来取过多少帧：等得太久就不再等了。
    waited: usize,
}

impl Playout {
    fn new(format: &AudioFormat) -> Self {
        let rate = format.n_samples_per_sec;
        Self {
            channels: usize::from(format.n_channels.max(1)),
            target: frames_in(rate, TARGET_LATENCY).max(1),
            wait_for_more: frames_in(rate, WAIT_FOR_MORE).max(1),
            catch_up: frames_in(rate, CATCH_UP_LATENCY).max(1),
            max: frames_in(rate, MAX_LATENCY).max(1),
            buffer: Mutex::new(Buffer {
                priming: true,
                ..Buffer::default()
            }),
            played: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            skipped: AtomicU64::new(0),
        }
    }

    /// 收到一段声音，接到缓冲的末尾。只做拷贝，不会等。
    fn push(&self, data: &[u8]) {
        let mut buffer = self.buffer.lock().unwrap_or_else(PoisonError::into_inner);
        // 每个采样两个字节，低位在前。落单的最后一个字节凑不成一个采样，丢掉。
        let whole = data.len() / 2 * 2;
        buffer.samples.extend(
            data[..whole]
                .chunks_exact(2)
                .map(|pair| i16::from_le_bytes([pair[0], pair[1]])),
        );
        // 留不住的丢最旧的：设备还没打开时声音照常进来，缓冲不能无限长。
        let overflow = buffer
            .samples
            .len()
            .saturating_sub(self.max * self.channels);
        drop_oldest(&mut buffer, overflow);
        self.skipped
            .fetch_add((overflow / self.channels) as u64, Ordering::Relaxed);
        // 又来了一段声音：攒声音的等待从头算。
        buffer.waited = 0;
    }

    /// 设备来要一批声音：把这一批填满。在设备的播放线程上跑，所以只取现成的，不做任何会等人的事。
    fn fill(&self, data: &mut [i16]) {
        // 没有声音可放的位置保持静音。
        data.fill(0);
        let frames = data.len() / self.channels;
        if frames == 0 {
            return;
        }
        let mut buffer = self.buffer.lock().unwrap_or_else(PoisonError::into_inner);

        // 积压得太多：丢掉最旧的，让声音回到只比设备多攒一点点的地方。
        let buffered = buffered_frames(&buffer, self.channels);
        if buffered > self.catch_up {
            let excess = (buffered - self.target) * self.channels;
            drop_oldest(&mut buffer, excess);
            self.skipped
                .fetch_add((excess / self.channels) as u64, Ordering::Relaxed);
        }

        // 声音刚来或者中途断过：先攒一会儿再放，否则开头就是一顿一顿的。
        if buffer.priming {
            let buffered = buffered_frames(&buffer, self.channels);
            if buffered == 0 {
                buffer.waited = 0;
                return;
            }
            if buffered < self.target {
                // 还没攒够。等了多久用设备来取的帧数来计，这里不需要时钟。
                buffer.waited += frames;
                if buffer.waited < self.wait_for_more {
                    return;
                }
                // 等够了也没有后续的声音：这一段本来就比目标短，有什么就放什么。
            }
            buffer.priming = false;
            buffer.waited = 0;
        }

        let available = buffered_frames(&buffer, self.channels).min(frames) * self.channels;
        for (slot, sample) in data.iter_mut().zip(buffer.samples.drain(..available)) {
            *slot = sample;
        }
        self.played
            .fetch_add((available / self.channels) as u64, Ordering::Relaxed);
        if available < frames * self.channels {
            // 这一批没填满：声音放完了，或者到得不够快。回到攒声音的状态。
            buffer.priming = true;
            buffer.waited = 0;
            self.underruns.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn buffered_frames(buffer: &Buffer, channels: usize) -> usize {
    buffer.samples.len() / channels
}

/// 丢掉缓冲里最旧的 `samples` 个采样。
fn drop_oldest(buffer: &mut Buffer, samples: usize) {
    if samples > 0 {
        buffer.samples.drain(..samples);
    }
}

/// 播放线程与 [`Player`] 之间的消息。
#[derive(Debug)]
enum Control {
    /// 设备出了差错（多半是被拔掉了），带着原因：换一个设备重新开始。
    DeviceLost(String),
    /// 收摊。
    Stop,
}

/// 一路已经打开的播放：放着不动，设备就持续按 [`Playout`] 的节奏取声音；丢掉它，播放就停了。
trait Output: Send {}

impl Output for cpal::Stream {}

/// 打开播放设备。设备中途出错时，通过第三项说一声；播放线程据此换一个设备重来。
type Opener = Arc<
    dyn Fn(&AudioFormat, Arc<Playout>, Sender<Control>) -> Result<Box<dyn Output>, String>
        + Send
        + Sync,
>;

/// 打开本机的默认播放设备，并立刻开始播放。
///
/// 数据流建好之后要显式启动，否则设备不会来取声音——协议库自带的播放后端正是漏了这一步。
fn open_device(
    format: &AudioFormat,
    playout: Arc<Playout>,
    control: Sender<Control>,
) -> Result<Box<dyn Output>, String> {
    let device = cpal::default_host()
        .default_output_device()
        .ok_or_else(|| "本机没有默认的播放设备".to_owned())?;
    let config = StreamConfig {
        channels: format.n_channels,
        sample_rate: format.n_samples_per_sec,
        buffer_size: BufferSize::Default,
    };
    let stream = device
        .build_output_stream(
            &config,
            move |data: &mut [i16], _info: &cpal::OutputCallbackInfo| playout.fill(data),
            move |error: cpal::StreamError| {
                // 这里是设备自己的线程：只报个信，日志由播放线程去写。
                let _ = control.send(Control::DeviceLost(error.to_string()));
            },
            None,
        )
        .map_err(|error| format!("打不开本机的播放设备：{error}"))?;
    stream
        .play()
        .map_err(|error| format!("启动播放失败：{error}"))?;
    debug!("播放设备已启动，等声音到来");
    Ok(Box::new(stream))
}

/// 播放线程的主体：打开设备，守着它，直到设备出错或者被要求收摊。
///
/// `requests` 是收消息的一端；`control` 是发消息的一端再留的一份——设备中途出错时，数据流
/// 要通过它报信。
fn serve(
    format: AudioFormat,
    playout: Arc<Playout>,
    requests: Receiver<Control>,
    control: Sender<Control>,
    opener: &Opener,
    delays: Delays,
) {
    let mut failures = 0_u32;
    // 设备打开之后接连出错的次数；这一路撑过了 `SETTLED_AFTER` 再出错，就从头数。
    let mut losses = 0_u32;
    loop {
        // 「设备出错」的通知可能迟到：换设备之前先把旧的清掉，免得新数据流刚建好又被拆掉。
        while let Ok(Control::DeviceLost(_)) = requests.try_recv() {}
        // 打开的这一路数据流留在这个变量里：它被丢掉时，播放就停了。
        let output = match opener(&format, Arc::clone(&playout), control.clone()) {
            Ok(output) => output,
            Err(reason) => {
                failures = failures.saturating_add(1);
                if is_worth_logging(failures) {
                    warn!(%reason, times = failures, "远程声音放不出来，稍后再试");
                }
                // 隔一会儿再试：设备可能过一会儿才有（例如刚插上耳机）。这期间不占处理器。
                match requests.recv_timeout(delays.cannot_open) {
                    Ok(Control::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                    Ok(Control::DeviceLost(_)) | Err(RecvTimeoutError::Timeout) => continue,
                }
            }
        };
        failures = 0;
        let opened_at = Instant::now();

        // 守着数据流，直到有事发生。
        let reason = match requests.recv() {
            Ok(Control::Stop) | Err(_) => return,
            Ok(Control::DeviceLost(reason)) => reason,
        };
        // 落到这里说明设备出了差错：丢掉旧的数据流，隔一会儿换一个设备重来（越接连出错，等得
        // 越久，见 `Delays`）。不马上重开，还因为设备已经出错退出时，音频库拆这路数据流会留下一个
        // 关不掉的系统事件对象：重开得越勤，留下的越多。
        drop(output);
        losses = if opened_at.elapsed() >= SETTLED_AFTER {
            1
        } else {
            losses.saturating_add(1)
        };
        if is_worth_logging(losses) {
            warn!(%reason, times = losses, "播放远程声音的设备出错，稍后改用当前的默认设备");
        }
        match requests.recv_timeout(delays.after_losses(losses)) {
            Ok(Control::Stop) | Err(RecvTimeoutError::Disconnected) => return,
            Ok(Control::DeviceLost(_)) | Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

/// 远程声音的播放端：协议端每收到一段声音就交给它，它负责在本机的默认播放设备上放出来。
pub(super) struct Player {
    opener: Opener,
    delays: Delays,
    /// 当前这一路播放。收到第一段声音时才打开设备；被关闭之后又是 `None`。
    output: Option<Running>,
    /// 目标机指定的格式号不在声明清单里的次数。
    unknown_formats: u32,
}

/// 一路正在进行的播放。
struct Running {
    /// 这一路用的声音格式；目标机换格式时要把旧的关掉重来。
    format: AudioFormat,
    playout: Arc<Playout>,
    /// 跟播放线程打招呼的通道。
    control: Sender<Control>,
}

impl Player {
    /// 用本机的默认播放设备。
    pub(super) fn new() -> Self {
        Self::with_opener(Arc::new(open_device), Delays::default())
    }

    /// 换一种「打开播放设备」的做法（测试时用不碰设备的假设备代替），并指定设备出问题时多久重试一次。
    fn with_opener(opener: Opener, delays: Delays) -> Self {
        Self {
            opener,
            delays,
            output: None,
            unknown_formats: 0,
        }
    }

    /// 当前这一路播放的进度：（已经交给设备的帧数，该交一整批却不够的次数）。
    #[cfg(test)]
    fn progress(&self) -> Option<(u64, u64)> {
        let playout = &self.output.as_ref()?.playout;
        Some((
            playout.played.load(Ordering::Relaxed),
            playout.underruns.load(Ordering::Relaxed),
        ))
    }

    /// 按这个声音格式打开设备，起播放线程。
    fn open(&mut self, format: &AudioFormat) -> Option<Running> {
        let format = format.clone();
        let playout = Arc::new(Playout::new(&format));
        let (control, requests) = mpsc::channel();
        let opener = Arc::clone(&self.opener);
        let thread_format = format.clone();
        let thread_playout = Arc::clone(&playout);
        let thread_control = Sender::clone(&control);
        let delays = self.delays;
        // 线程的句柄随手丢掉，也就是不等待它：会话线程从头到尾不为声音停留（见模块说明）。
        std::thread::Builder::new()
            .name("rdp-audio".to_owned())
            .spawn(move || {
                serve(
                    thread_format,
                    thread_playout,
                    requests,
                    thread_control,
                    &opener,
                    delays,
                )
            })
            .ok()?;
        debug!(?format, "开始在本机播放远程声音");
        Some(Running {
            format,
            playout,
            control,
        })
    }
}

impl Default for Player {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Player {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Player")
            .field("正在播放", &self.output.is_some())
            .finish()
    }
}

impl RdpsndClientHandler for Player {
    /// 什么都不额外要求：音量由使用者在本机调，目标机不必把它的音量变化发过来。
    /// 「能放声音」这一项由协议端在协商时加上。
    fn get_flags(&self) -> AudioFormatFlags {
        AudioFormatFlags::empty()
    }

    fn get_formats(&self) -> &[AudioFormat] {
        &[CD_QUALITY]
    }

    fn wave(&mut self, format: &AudioFormat, _ts: u32, data: Cow<'_, [u8]>) {
        if self.output.as_ref().map(|running| &running.format) != Some(format) {
            // 还没打开设备，或者目标机换了格式：旧的（若有）关掉，按新格式重新打开。
            self.close();
            if !self.get_formats().contains(format) {
                self.unknown_formats = self.unknown_formats.saturating_add(1);
                if super::is_reported(self.unknown_formats) {
                    warn!(
                        format = ?format,
                        "目标机指定的声音格式不在清单里，这段声音放不出来"
                    );
                }
                return;
            }
            self.output = self.open(format);
        }
        let Some(running) = &self.output else {
            return;
        };
        running.playout.push(&data);
    }

    fn set_volume(&mut self, _volume: VolumePdu) {}

    fn set_pitch(&mut self, _pitch: PitchPdu) {}

    fn close(&mut self) {
        if let Some(running) = self.output.take() {
            // 只打招呼，不等：停下设备要多久，不该由会话线程来等。
            let _ = running.control.send(Control::Stop);
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::thread::{self, JoinHandle};

    /// 十毫秒的一批声音，按 CD 音质算。
    fn period() -> Vec<i16> {
        vec![0; frames_in(CD_QUALITY.n_samples_per_sec, Duration::from_millis(10)) * 2]
    }

    /// 把一段采样按「左声道 = 序号 + 1，右声道 = 取反」编成目标机送来的字节。
    ///
    /// 序号从 1 起：第 0 帧因此不是全零，断言不会被静音蒙混过去。
    fn encode(frames: usize) -> Vec<u8> {
        let mut bytes = Vec::new();
        for index in 1..=frames {
            bytes.extend_from_slice(&(index as i16).to_le_bytes());
            bytes.extend_from_slice(&(-(index as i16)).to_le_bytes());
        }
        bytes
    }

    /// 第 `frame` 帧在设备收到的数据里应当是什么样。
    fn frame(frame: usize) -> [i16; 2] {
        [(frame + 1) as i16, -((frame + 1) as i16)]
    }

    fn push_millis(playout: &Playout, millis: u64) {
        playout.push(&encode(frames_in(
            CD_QUALITY.n_samples_per_sec,
            Duration::from_millis(millis),
        )));
    }

    /// 取出 `data` 里第 `frame` 帧的左右声道。
    fn at(data: &[i16], frame: usize) -> [i16; 2] {
        [data[frame * 2], data[frame * 2 + 1]]
    }

    /// 攒够 100 毫秒之前交给设备的都是静音；攒够之后从头开始放，一段不丢。
    #[test]
    fn silence_comes_out_until_enough_sound_is_buffered() {
        let playout = Playout::new(&CD_QUALITY);
        push_millis(&playout, 50);

        let mut data = period();
        playout.fill(&mut data);
        assert_eq!(data, period(), "只有 50 毫秒：先不放");
        assert_eq!(playout.played.load(Ordering::Relaxed), 0);

        push_millis(&playout, 60);
        playout.fill(&mut data);
        assert_eq!(at(&data, 0), frame(0), "攒够之后从第一帧放起");
        assert_eq!(at(&data, 440), frame(440));
        assert_eq!(playout.played.load(Ordering::Relaxed), 441);
    }

    /// 声音按先来后到的顺序交给设备；放完之后设备收到静音，并且只记一次「不够」。
    #[test]
    fn sound_comes_out_in_order_and_the_end_is_one_underrun() {
        let playout = Playout::new(&CD_QUALITY);
        // 105 毫秒是 4630 帧：十整批（每批 441 帧）之后还剩 220 帧。
        push_millis(&playout, 105);
        let mut data = period();

        playout.fill(&mut data);
        assert_eq!(at(&data, 0), frame(0), "攒够之后从第一帧放起");
        assert_eq!(at(&data, 440), frame(440));
        playout.fill(&mut data);
        assert_eq!(at(&data, 0), frame(441));
        assert_eq!(at(&data, 440), frame(881));
        for _ in 0..8 {
            playout.fill(&mut data);
        }
        assert_eq!(playout.played.load(Ordering::Relaxed), 4410);
        assert_eq!(playout.underruns.load(Ordering::Relaxed), 0);

        // 剩下的 220 帧不够一整批：有的放出声，其余静音。
        playout.fill(&mut data);
        assert_eq!(at(&data, 0), frame(4410));
        assert_eq!(at(&data, 219), frame(4629));
        assert_eq!(at(&data, 220), [0, 0], "没有声音的位置是静音");
        assert_eq!(playout.played.load(Ordering::Relaxed), 4630);
        assert_eq!(playout.underruns.load(Ordering::Relaxed), 1);

        // 之后又回到攒声音的状态：再来 30 毫秒，不够目标，设备先收到静音……
        push_millis(&playout, 30);
        playout.fill(&mut data);
        assert_eq!(data, period());
        assert_eq!(playout.underruns.load(Ordering::Relaxed), 1);

        // ……等了一小会儿确实没有后续了：这一小段接着放出来，没有石沉大海。
        for _ in 0..3 {
            playout.fill(&mut data);
            assert_eq!(data, period());
        }
        playout.fill(&mut data);
        // 后来的这 30 毫秒从头放起（它自己就是从第 0 帧编起的）。
        assert_eq!(at(&data, 0), frame(0));
        assert_eq!(at(&data, 440), frame(440));
        assert_eq!(playout.underruns.load(Ordering::Relaxed), 1);
    }

    /// 短于缓冲目标的一段声音（例如 80 毫秒的提示音）攒不满目标：等一小会儿，确实没有后续了，
    /// 就把有的全放出来，一段不丢。
    #[test]
    fn a_sound_shorter_than_the_buffer_is_played_after_a_short_wait() {
        let playout = Playout::new(&CD_QUALITY);
        // 80 毫秒是 3528 帧，正好是八个十毫秒的批次。
        push_millis(&playout, 80);
        let mut data = period();

        // 接下来的四次（40 毫秒）设备来取，都是静音：还在等有没有后续的声音。
        for _ in 0..4 {
            playout.fill(&mut data);
            assert_eq!(data, period(), "等待期间交给设备的是静音");
        }
        assert_eq!(playout.played.load(Ordering::Relaxed), 0);

        // 第五次来取：等够了，从第一帧放起。
        playout.fill(&mut data);
        assert_eq!(at(&data, 0), frame(0));
        assert_eq!(at(&data, 440), frame(440));
        for _ in 0..7 {
            playout.fill(&mut data);
        }
        assert_eq!(at(&data, 0), frame(3087));
        assert_eq!(at(&data, 440), frame(3527));
        assert_eq!(
            playout.played.load(Ordering::Relaxed),
            3528,
            "80 毫秒全部放完"
        );
        assert_eq!(
            playout.underruns.load(Ordering::Relaxed),
            0,
            "放的时候没有断过"
        );

        // 放完之后设备收到静音，只记一次「不够」。
        playout.fill(&mut data);
        assert_eq!(data, period());
        playout.fill(&mut data);
        assert_eq!(playout.underruns.load(Ordering::Relaxed), 1);
    }

    /// 等待从每一段新声音到来时重新算：声音还在陆续到来时不急着放，攒够了目标再从头放。
    #[test]
    fn the_wait_restarts_whenever_more_sound_arrives() {
        let playout = Playout::new(&CD_QUALITY);
        let mut data = period();
        push_millis(&playout, 20);
        for _ in 0..4 {
            playout.fill(&mut data);
        }

        // 眼看就要等够了，又来了 20 毫秒：等待重新算。
        push_millis(&playout, 20);
        for _ in 0..4 {
            playout.fill(&mut data);
            assert_eq!(data, period(), "声音还在来，继续攒");
        }
        assert_eq!(playout.played.load(Ordering::Relaxed), 0);

        // 最后凑够了目标：从头放，中间没有断过。
        push_millis(&playout, 80);
        playout.fill(&mut data);
        assert_eq!(at(&data, 0), frame(0));
        assert_eq!(at(&data, 440), frame(440));
        assert_eq!(playout.underruns.load(Ordering::Relaxed), 0);
    }

    /// 积压得太多时丢掉最旧的，让声音回到只比设备多攒一点点的位置。
    #[test]
    fn a_backlog_drops_the_oldest_sound_to_catch_up() {
        let playout = Playout::new(&CD_QUALITY);
        push_millis(&playout, 300);
        let mut data = period();

        playout.fill(&mut data);
        assert_eq!(
            at(&data, 0),
            frame(8_820),
            "最旧的 200 毫秒被丢掉，从 200 毫秒处接着放，只剩比设备多 100 毫秒"
        );
        assert_eq!(playout.skipped.load(Ordering::Relaxed), 8_820);
        assert_eq!(
            at(&data, 440),
            frame(9_260),
            "这一批还是连续的，中间没有缺帧"
        );
        // 丢完之后不再积压：接下来的一批紧跟着上一批。
        playout.fill(&mut data);
        assert_eq!(at(&data, 0), frame(9_261));
    }

    /// 设备打不开时声音还在进来：缓冲不会超过上限，丢的是最旧的。
    #[test]
    fn the_buffer_never_grows_past_its_limit() {
        // 采样值取序号除以 32000 的余数，免得超出 16 位能表示的范围。
        let sample = |index: usize| (index % 32_000) as i16;
        let mut bytes = Vec::new();
        for index in 0..132_300 {
            bytes.extend_from_slice(&sample(index).to_le_bytes());
            bytes.extend_from_slice(&sample(index).to_le_bytes());
        }
        let playout = Playout::new(&CD_QUALITY);
        playout.push(&bytes);

        let buffer = playout
            .buffer
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert_eq!(buffered_frames(&buffer, 2), 44_100, "只留 1000 毫秒");
        assert_eq!(
            buffer.samples.front(),
            Some(&24_200),
            "最旧的 2000 毫秒被丢掉"
        );
        assert_eq!(buffer.samples.back(), Some(&4_299), "最新的一帧还在");
        assert_eq!(playout.skipped.load(Ordering::Relaxed), 88_200);
    }

    /// 落单的最后一个字节凑不成一个采样，丢掉；它不会挤到下一段声音的前面。
    #[test]
    fn a_lone_trailing_byte_is_dropped() {
        let playout = Playout::new(&CD_QUALITY);
        playout.push(&[1, 0, 2, 0, 9]);
        playout.push(&[3, 0, 4, 0]);

        let buffer = playout
            .buffer
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert_eq!(
            buffer.samples.iter().copied().collect::<Vec<_>>(),
            [1, 2, 3, 4]
        );
    }

    // ---- 下面用一个不碰设备的「假设备」核对播放线程的来去 -------------------------------

    /// 假设备的行为由测试指定，并记下它被打开、被丢下的时刻。
    #[derive(Debug, Default)]
    struct Plan {
        /// 头几次打开要失败。
        failures: u32,
        opened: Vec<Instant>,
        /// 每一路假数据流被丢下的时刻。
        dropped: Vec<Instant>,
        /// 假数据流停下要花的时间。
        drop_delay: Duration,
        /// 打开之后隔多久报告「设备出错」。
        lose_after: Option<Duration>,
    }

    type SharedPlan = Arc<Mutex<Plan>>;

    fn plan(target: &SharedPlan) -> std::sync::MutexGuard<'_, Plan> {
        target.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 一路假数据流：带着一条模拟设备的线程，每隔 10 毫秒取走一批声音。
    #[derive(Debug)]
    struct FakeOutput {
        shared: SharedPlan,
        stop: Arc<AtomicBool>,
        /// 模拟设备的那条线程；停下来之后才把它交出来（`join` 要拿走它）。
        device: Option<JoinHandle<()>>,
    }

    impl Drop for FakeOutput {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(device) = self.device.take() {
                let _ = device.join();
            }
            thread::sleep(plan(&self.shared).drop_delay);
            plan(&self.shared).dropped.push(Instant::now());
        }
    }

    impl Output for FakeOutput {}

    /// 假的「打开设备」：按 [`Plan`] 的安排成功、失败，或者在打开之后报告设备出错。
    fn fake_opener(shared: SharedPlan) -> Opener {
        Arc::new(
            move |_format: &AudioFormat, playout: Arc<Playout>, control: Sender<Control>| {
                let mut script = plan(&shared);
                if script.failures > 0 {
                    script.failures -= 1;
                    return Err("本机没有默认的播放设备".to_owned());
                }
                script.opened.push(Instant::now());
                let lose_after = script.lose_after;
                drop(script);

                let stop = Arc::new(AtomicBool::new(false));
                let device = {
                    let stop = Arc::clone(&stop);
                    thread::spawn(move || {
                        let mut data = period();
                        while !stop.load(Ordering::Relaxed) {
                            playout.fill(&mut data);
                            thread::sleep(Duration::from_millis(10));
                        }
                    })
                };
                if let Some(after) = lose_after {
                    thread::spawn(move || {
                        thread::sleep(after);
                        let _ = control.send(Control::DeviceLost("设备被拔掉了".to_owned()));
                    });
                }
                Ok(Box::new(FakeOutput {
                    shared: Arc::clone(&shared),
                    stop,
                    device: Some(device),
                }) as Box<dyn Output>)
            },
        )
    }

    /// 等到 `done` 成立，最多等两秒；等不到就说明出了问题。
    fn wait_until(done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !done() {
            assert!(Instant::now() < deadline, "等了两秒也没有等到");
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// 测试用的播放端：设备出问题时都只等 20 毫秒，免得用例拖沓。
    fn fake_player(shared: &SharedPlan) -> Player {
        Player::with_opener(
            fake_opener(Arc::clone(shared)),
            Delays {
                cannot_open: seconds(20),
                device_lost: seconds(20),
            },
        )
    }

    fn wave(player: &mut Player, millis: u64) {
        player.wave(
            &CD_QUALITY,
            0,
            Cow::Owned(encode(frames_in(
                CD_QUALITY.n_samples_per_sec,
                Duration::from_millis(millis),
            ))),
        );
    }

    fn seconds(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    /// 收到第一段声音才打开设备；被关闭之后再收到声音，重新打开一路。
    #[test]
    fn the_device_opens_on_the_first_sound_and_reopens_after_closing() {
        let shared: SharedPlan = Arc::default();
        let mut player = fake_player(&shared);
        assert!(plan(&shared).opened.is_empty(), "没有声音就不碰设备");

        wave(&mut player, 20);
        wait_until(|| plan(&shared).opened.len() == 1);

        player.close();
        wait_until(|| plan(&shared).dropped.len() == 1);
        assert!(player.progress().is_none(), "关闭之后没有进行中的播放");

        wave(&mut player, 20);
        wait_until(|| plan(&shared).opened.len() >= 2);
        assert_eq!(plan(&shared).opened.len(), 2, "新的声音重新打开设备");
        drop(player);
        wait_until(|| plan(&shared).dropped.len() == 2);
    }

    /// 停下设备要一秒钟也不关会话线程的事：关闭立刻返回，设备稍后自己停下。
    #[test]
    fn closing_does_not_wait_for_a_slow_device() {
        let shared: SharedPlan = Arc::default();
        plan(&shared).drop_delay = seconds(1_000);
        let mut player = fake_player(&shared);
        wave(&mut player, 20);
        wait_until(|| !plan(&shared).opened.is_empty());

        let started = Instant::now();
        player.close();
        assert!(
            started.elapsed() < seconds(200),
            "关闭用了 {:?}，会话线程不该等设备",
            started.elapsed()
        );
        assert_eq!(plan(&shared).dropped.len(), 0, "设备还没有停");

        wait_until(|| plan(&shared).dropped.len() == 1);
    }

    /// 设备中途出错：换成当前可用的设备重新开始，声音接着放。
    #[test]
    fn a_lost_device_is_replaced() {
        let shared: SharedPlan = Arc::default();
        // 设备打开 100 毫秒之后出错。
        plan(&shared).lose_after = Some(seconds(100));
        let mut player = fake_player(&shared);
        // 150 毫秒的声音：出错的那个设备最多来得及放 100 毫秒，剩下的要靠新换的设备放完。
        let total =
            u64::try_from(frames_in(CD_QUALITY.n_samples_per_sec, seconds(150))).expect("帧数不大");
        wave(&mut player, 150);

        wait_until(|| plan(&shared).opened.len() == 2);
        wait_until(|| plan(&shared).dropped.len() == 1);
        wait_until(|| player.progress().is_some_and(|(played, _)| played >= total));
    }

    /// 设备出错之后不是立刻重开，而是先隔一小会儿；这时等的是「设备出错」的间隔，不是「打不开
    /// 设备」的那个长间隔。
    #[test]
    fn a_lost_device_is_not_reopened_at_once() {
        let shared: SharedPlan = Arc::default();
        // 设备打开 30 毫秒之后出错。
        plan(&shared).lose_after = Some(seconds(30));
        let mut player = Player::with_opener(
            fake_opener(Arc::clone(&shared)),
            Delays {
                cannot_open: seconds(5_000),
                device_lost: seconds(150),
            },
        );
        wave(&mut player, 20);

        wait_until(|| plan(&shared).dropped.len() == 1);
        wait_until(|| plan(&shared).opened.len() == 2);
        // 分两句取：同一句里拿两次同一把锁，第二次会等第一次放手，而第一次要等这一句结束。
        let reopened_at = plan(&shared).opened[1];
        let dropped_at = plan(&shared).dropped[0];
        let reopened_after = reopened_at - dropped_at;
        assert!(
            reopened_after >= seconds(150),
            "设备出错之后只隔了 {reopened_after:?} 就重开了"
        );
    }

    /// 设备接连出错时，重开的间隔一次比一次长，长到上限就不再变。
    #[test]
    fn the_wait_before_reopening_doubles_until_it_reaches_its_limit() {
        let delays = Delays::default();
        assert_eq!(delays.after_losses(0), seconds(500));
        assert_eq!(delays.after_losses(1), seconds(500));
        assert_eq!(delays.after_losses(2), seconds(1_000));
        assert_eq!(delays.after_losses(3), seconds(2_000));
        assert_eq!(delays.after_losses(6), seconds(16_000));
        assert_eq!(delays.after_losses(7), seconds(32_000));
        assert_eq!(delays.after_losses(8), seconds(32_000));
        assert_eq!(delays.after_losses(u32::MAX), seconds(32_000));
    }

    /// 设备一时打不开：隔一会儿再试，这期间收到的声音不会让播放端出错，设备回来之后照常放。
    #[test]
    fn a_device_that_will_not_open_is_retried() {
        let shared: SharedPlan = Arc::default();
        plan(&shared).failures = 2;
        let mut player = fake_player(&shared);

        wave(&mut player, 30);
        wait_until(|| plan(&shared).opened.len() == 1);
        wave(&mut player, 120);
        wait_until(|| player.progress().is_some_and(|(played, _)| played > 0));
    }

    /// 目标机指定的格式号不在清单里：不打开设备，播放端照常可用。
    #[test]
    fn an_unknown_format_number_opens_nothing() {
        let shared: SharedPlan = Arc::default();
        let mut player = fake_player(&shared);

        let mut unknown = CD_QUALITY.clone();
        unknown.n_channels = 1;
        player.wave(&unknown, 0, Cow::Borrowed(&[0; 16]));
        assert!(plan(&shared).opened.is_empty());
        assert!(player.progress().is_none());

        wave(&mut player, 20);
        wait_until(|| plan(&shared).opened.len() == 1);
    }

    /// 只声明 CD 音质，不额外要求音量与音调。
    #[test]
    fn only_cd_quality_is_offered_and_nothing_else_is_requested() {
        let player = Player::new();
        assert_eq!(player.get_flags(), AudioFormatFlags::empty());
        assert_eq!(player.get_formats(), std::slice::from_ref(&CD_QUALITY));
        assert!(player.output.is_none(), "建播放端不碰设备，收到声音才打开");
    }

    /// 真的打开本机的默认播放设备，送一段静音过去（听不见任何东西），核对三件事：设备按实时的
    /// 速度取走声音、全部取完、关闭不等设备。
    ///
    /// 默认跳过：它会动本机的音频设备。改动播放端之后手动跑一次，日志里应当出现
    /// 「播放设备已启动，等声音到来」：
    /// `cargo test -p rdp_wall_rdp the_real_device -- --ignored --nocapture`
    #[test]
    #[ignore = "会打开本机的默认播放设备"]
    fn the_real_device_takes_the_sound_at_real_time_pace() {
        let _ = tracing_subscriber::fmt()
            .with_test_writer()
            .with_max_level(tracing::Level::DEBUG)
            .try_init();
        let rate = CD_QUALITY.n_samples_per_sec;
        // 200 毫秒的静音（采样全是零），分两段给。一次给得再多会被当成积压丢掉最旧的（见上面的用例）。
        // 这条用例只数交给设备的帧数，不看内容，所以送真正的静音；内容对不对由上面的用例核对。
        let total = frames_in(rate, seconds(200));
        let silence = || Cow::Owned(vec![0u8; frames_in(rate, seconds(100)) * 4]);
        let mut player = Player::new();
        for _ in 0..2 {
            player.wave(&CD_QUALITY, 0, silence());
        }
        let started = Instant::now();

        wait_until(|| player.progress().is_some_and(|(played, _)| played > 0));
        wait_until(|| {
            player
                .progress()
                .is_some_and(|(played, _)| played >= total as u64)
        });
        let elapsed = started.elapsed();
        assert!(
            elapsed >= seconds(180),
            "200 毫秒的声音 {elapsed:?} 就取完了：设备取声音不该比实时还快"
        );
        let (played, underruns) = player.progress().expect("这一路还在播放");
        assert_eq!(played, total as u64, "全部取完，一段没丢");
        assert_eq!(underruns, 1, "只有声音放完的那一次");

        // 关闭：会话线程不该为设备停留。
        let started = Instant::now();
        player.close();
        assert!(
            started.elapsed() < seconds(500),
            "关闭用了 {:?}",
            started.elapsed()
        );
    }
}
