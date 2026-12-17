//! 一路会话的实时指标：延迟、帧率、上下行带宽。
//!
//! 三样都不在 RDP 协议里。RDP 没有 ping，客户端侧唯一可信的往返时延是传输层自己维护的那个样本，
//! 所以延迟和线路字节都问 Windows 要：对这条连接发一次 `SIO_TCP_INFO`，`TCP_INFO_v0` 同时给出
//! RTT 与收发字节数——一次系统调用拿到两个方向的真实线路量，比在应用层自己数 TLS 字节更准，也省掉
//! 一层流包装。帧率只能自己数，在送帧那一刻点一格。
//!
//! 采样由会话循环里的一个 [`STATS_INTERVAL`] 定时器驱动，算完直接广播出去。本模块不保存历史，界面
//! 卡住若干秒后取到的仍是最新一段的数。

use std::os::windows::io::AsSocket;
use std::sync::Arc;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::broadcast;
use tracing::debug;
use windows::Win32::Foundation::{CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE};
use windows::Win32::Networking::WinSock::{
    SIO_TCP_INFO, SOCKET, TCP_INFO_v0, WSAGetLastError, WSAIoctl,
};

/// 「本进程」那个伪句柄。`GetCurrentProcess()` 在头文件里是宏，`windows` 没有导出它，值就是 -1。
fn this_process() -> HANDLE {
    HANDLE(-1isize as *mut core::ffi::c_void)
}

/// 指标采样周期：一秒一次足够看出趋势，再快界面也只是多画几帧。
pub const STATS_INTERVAL: Duration = Duration::from_secs(1);

/// 一段耗时在一个窗口里的平均与最大值（微秒）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Timing {
    pub avg_us: u32,
    pub max_us: u32,
}

/// 会话线程一侧的耗时累计：同线程读写，不需要原子量。
#[derive(Debug, Default)]
pub struct TimingWindow {
    sum_us: u64,
    count: u64,
    max_us: u64,
}

impl TimingWindow {
    pub fn record(&mut self, elapsed: Duration) {
        let micros = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
        self.sum_us = self.sum_us.saturating_add(micros);
        self.count = self.count.saturating_add(1);
        self.max_us = self.max_us.max(micros);
    }

    /// 结算并清空；没有样本时两个数都是 0。
    pub fn take(&mut self) -> Timing {
        let timing = Timing {
            avg_us: u32::try_from(self.sum_us.checked_div(self.count).unwrap_or(0))
                .unwrap_or(u32::MAX),
            max_us: u32::try_from(self.max_us).unwrap_or(u32::MAX),
        };
        *self = Self::default();
        timing
    }
}

/// 写循环与会话循环分处两处，这一格整窗上锁。
///
/// 三个数必须同窗结算：各自原子交换的话，记的一方可能刚好插在中间，结算出来的是「和」配上
/// 另一个窗口的「个数」，平均值能凭空超过最大值。
#[derive(Debug, Default)]
pub struct SharedTiming {
    window: Mutex<TimingWindow>,
    /// 读回（显卡表面 → 内存 → 拆平面）的耗时，与解码分开记。
    readback: Mutex<TimingWindow>,
}

impl SharedTiming {
    pub fn record(&self, elapsed: Duration) {
        self.lock().record(elapsed);
    }

    pub fn take(&self) -> Timing {
        self.lock().take()
    }

    /// 记一次读回耗时（解码线程里量到的「锁表面 + 拆平面」）。
    pub fn record_readback(&self, elapsed: Duration) {
        self.readback
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .record(elapsed);
    }

    pub fn take_readback(&self) -> Timing {
        self.readback
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    fn lock(&self) -> MutexGuard<'_, TimingWindow> {
        // 锁里只有计数运算，没有会 panic 的东西；万一被毒化了，里面的数照样是对的。
        self.window.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// 一个窗口里各段的耗时。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StageTimings {
    /// 协议库解一包画面的耗时。
    pub decode: Timing,
    /// 从决定发布到把快照交给界面。
    pub publish: Timing,
    /// 输入事件从界面产生到写进连接。
    pub input: Timing,
    /// 解码线程实测的每帧硬解耗时（没有硬解、或这一秒没有解码时两个数都是 0）。
    pub hardware_decode: Timing,
    /// 解码线程实测的每帧读回耗时（显卡表面 → 内存 → 拆平面）。
    ///
    /// 硬解里最贵的一步：1080p 一帧实测 7–10ms，真正的显卡解码只有 0.4ms 左右。
    pub hardware_readback: Timing,
}

/// 一段采样窗口末了上，这一路会话的指标。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionStats {
    /// TCP 往返时延（微秒）。系统还没给出样本、或这条连接问不到时为 `None`。
    pub rtt_us: Option<u32>,
    /// 这个窗口内送给界面的帧数。
    pub fps: u16,
    /// 下行线路字节速率（字节/秒）。
    pub rx_bps: u64,
    /// 上行线路字节速率（字节/秒）。
    pub tx_bps: u64,
    /// 这次连接实际使用的画质与线路设置。
    pub setup: LinkSetup,
    /// 这一秒各段的耗时。
    pub timings: StageTimings,
}

/// 这次连接实际使用的画质与线路设置。
///
/// 画质在连接时一次定下，中途不变；把它随每条指标带给界面，使用者不必去翻日志就能确认
/// 设置有没有生效（「自动」选了哪一档、压缩是不是被自动关掉了）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkSetup {
    /// 画质档位的名字；「自动」在这里已经换算成具体档位。
    pub quality: &'static str,
    /// 请求的颜色深度（位）。
    pub color_depth: u8,
    /// 是否向服务端启用了线路压缩。
    pub compression: bool,
    /// 这一路是否向服务端要了图形管线（MS-RDPEGFX）。
    pub graphics_pipeline: bool,
    /// 服务端是否真的确认了图形管线能力集（「要了」不等于「拿到了」）。
    pub graphics_pipeline_active: bool,
    /// 本机是否真的建出了硬件 H.264 解码器。
    pub hardware_decode_available: bool,
    /// 硬解可用/不可用的短原因（界面提示里直接显示）。
    pub hardware_decode_note: &'static str,
}

/// 指标采样通知。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatsUpdate {
    pub host_id: String,
    pub stats: SessionStats,
}

/// 把累计量换算成每秒速率。窗口不足 1ms（定时器首次触发那一下）按 1ms 算，免得除出一个天量速率。
fn per_second(now: u64, before: u64, elapsed: Duration) -> u64 {
    let delta = now.saturating_sub(before);
    if delta == 0 {
        return 0;
    }
    let micros = elapsed.as_micros().max(1_000);
    ((delta as u128 * 1_000_000) / micros).min(u64::MAX as u128) as u64
}

/// 上一次读到的线路累计字节。
#[derive(Debug, Clone, Copy)]
struct WireTotals {
    bytes_in: u64,
    bytes_out: u64,
}

/// 从前后两次 `TCP_INFO` 算出这一段的延迟与速率。
///
/// 第一次只有现值、没有前值，算不出速率，只能报 0：宁可少说一个数，也不要把整条连接的累计字节
/// 当成「这一秒收了多少」。
fn window(
    info: Option<TCP_INFO_v0>,
    previous: Option<WireTotals>,
    elapsed: Duration,
) -> (Option<u32>, u64, u64) {
    let rtt_us = info.and_then(|info| (info.RttUs > 0).then_some(info.RttUs));
    let rates = match (info, previous) {
        (Some(info), Some(previous)) => (
            per_second(info.BytesIn, previous.bytes_in, elapsed),
            per_second(info.BytesOut, previous.bytes_out, elapsed),
        ),
        _ => (0, 0),
    };
    (rtt_us, rates.0, rates.1)
}

/// 把累计计数换算成每秒指标的那个窗口，同时是这一路指标的唯一出口。
pub struct Sampler {
    host_id: String,
    sink: broadcast::Sender<StatsUpdate>,
    /// 连接句柄；复制失败时这一路只剩帧率可看。
    probe: Option<TcpProbe>,
    /// 本窗口内送出的帧数。与会话循环同线程，不需要原子量。
    frames: u64,
    last: Option<WireTotals>,
    since: Instant,
    /// 原样带进每一条指标里。
    setup: LinkSetup,
    decode: TimingWindow,
    publish: TimingWindow,
    input: Arc<SharedTiming>,
    hardware_decode: Arc<SharedTiming>,
}

impl Sampler {
    pub fn new(
        host_id: String,
        sink: broadcast::Sender<StatsUpdate>,
        probe: Option<TcpProbe>,
        started_at: Instant,
        setup: LinkSetup,
        input: Arc<SharedTiming>,
        hardware_decode: Arc<SharedTiming>,
    ) -> Self {
        Self {
            host_id,
            sink,
            probe,
            frames: 0,
            last: None,
            since: started_at,
            setup,
            decode: TimingWindow::default(),
            publish: TimingWindow::default(),
            input,
            hardware_decode,
        }
    }

    /// 记一次解码耗时。
    pub fn record_decode(&mut self, elapsed: Duration) {
        self.decode.record(elapsed);
    }

    /// 记一次发布耗时。
    pub fn record_publish(&mut self, elapsed: Duration) {
        self.publish.record(elapsed);
    }

    /// 点一格「向界面送出了一帧」。
    pub fn count_frame(&mut self) {
        self.frames += 1;
    }

    /// 图形管线的支持情况会随会话推进变化（能力集在协商时确认、硬解后端异步建），
    /// 每次结算前刷新一次，界面才不会把「本机要了」误读成「远端同意了」。
    pub fn set_gfx_status(
        &mut self,
        requested: bool,
        remote_confirmed: bool,
        local_h264: bool,
        note: &'static str,
    ) {
        self.setup.graphics_pipeline = requested;
        self.setup.graphics_pipeline_active = remote_confirmed;
        self.setup.hardware_decode_available = local_h264;
        self.setup.hardware_decode_note = note;
    }

    /// 结算窗口并把这一秒的指标广播出去。没有订阅者时丢掉就算了，指标不是状态。
    pub fn publish(&mut self, now: Instant) {
        let stats = self.sample(now);
        let _ = self.sink.send(StatsUpdate {
            host_id: self.host_id.clone(),
            stats,
        });
    }

    /// 结算从上一次到现在这一段，并把窗口推到 `now`。
    fn sample(&mut self, now: Instant) -> SessionStats {
        let elapsed = now.saturating_duration_since(self.since);
        let info = self.probe.as_ref().and_then(TcpProbe::info);
        let (rtt_us, rx_bps, tx_bps) = window(info, self.last, elapsed);
        let stats = SessionStats {
            rtt_us,
            fps: u16::try_from(per_second(self.frames, 0, elapsed)).unwrap_or(u16::MAX),
            rx_bps,
            tx_bps,
            setup: self.setup,
            timings: StageTimings {
                decode: self.decode.take(),
                publish: self.publish.take(),
                input: self.input.take(),
                hardware_decode: self.hardware_decode.take(),
                hardware_readback: self.hardware_decode.take_readback(),
            },
        };
        self.last = info.map(|info| WireTotals {
            bytes_in: info.BytesIn,
            bytes_out: info.BytesOut,
        });
        self.frames = 0;
        self.since = now;
        stats
    }
}

/// 连接建立时复制出来的那条 socket，用来问 Windows 要这条连接的 RTT 与线路字节。
///
/// 句柄必须是复制来的：原句柄归 TLS 流持有，这边借用它跨不过会话循环的每次读取。探针只活在本
/// 线程，因此不必是 `Send`。
pub struct TcpProbe {
    handle: HANDLE,
}

impl TcpProbe {
    /// 从连接用的流上复制一个句柄（std 与 tokio 的流都行）。复制失败不算错误：那一路只是看不到
    /// 延迟和带宽。
    pub fn clone_from<S: AsSocket>(stream: &S) -> Option<Self> {
        use std::os::windows::io::AsRawSocket;

        let mut duplicate = HANDLE::default();
        // SAFETY: 源句柄是本次调用期间有效的本进程 socket，目标句柄写进上面这个变量；
        // `DUPLICATE_SAME_ACCESS` 表示沿用源句柄的访问权限，不申请额外权限。
        let copied = unsafe {
            DuplicateHandle(
                this_process(),
                HANDLE(stream.as_socket().as_raw_socket() as *mut _),
                this_process(),
                &mut duplicate,
                0,
                false,
                DUPLICATE_SAME_ACCESS,
            )
        };
        // 复制失败时目标句柄可能是脏值，`is_invalid` 一并挡掉空句柄与 -1/-2。
        (copied.is_ok() && !duplicate.is_invalid()).then_some(Self { handle: duplicate })
    }

    /// 取一次这条连接的 TCP 统计。系统调用失败时返回 `None`。
    fn info(&self) -> Option<TCP_INFO_v0> {
        let mut info = TCP_INFO_v0::default();
        let mut returned = 0u32;
        // 输入参数是「要哪个版本的结构」那个 DWORD，不能省：省了系统调用直接以 `WSAEINVAL`
        // (10022) 拒掉，界面上就成了延迟永远 `--`、带宽永远 0。
        let version = 0u32;
        // SAFETY: 句柄由本结构持有并在整个调用期间有效；输入是 `u32` 版本号、输出是
        // `TCP_INFO_v0` 本体，两个缓冲区的大小都与类型一致；没有用重叠 I/O，所以 overlapped
        // 与 completion 例程都传空。
        let ok = unsafe {
            WSAIoctl(
                SOCKET(self.handle.0 as usize),
                SIO_TCP_INFO,
                Some(&version as *const u32 as *const core::ffi::c_void),
                core::mem::size_of::<u32>() as u32,
                Some(&mut info as *mut _ as *mut core::ffi::c_void),
                core::mem::size_of::<TCP_INFO_v0>() as u32,
                &mut returned,
                None,
                None,
            )
        };
        if ok != 0 {
            // 静默失败过一次，就别再让它静默：每秒一条只在实际开着 tracing 时看得见。
            let error = unsafe { WSAGetLastError() };
            debug!(?error, "读取 TCP 连接统计失败");
            return None;
        }
        (returned > 0).then_some(info)
    }
}

impl Drop for TcpProbe {
    fn drop(&mut self) {
        // 复制来的句柄必须还回去，否则每次重连都漏一个。
        let _ = unsafe { CloseHandle(self.handle) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 采样器与它的广播接收端。没人订阅时广播是丢掉的，要用到它的测试得留一份。
    fn sampler(probe: Option<TcpProbe>) -> (Sampler, broadcast::Receiver<StatsUpdate>, Instant) {
        let (sink, receiver) = broadcast::channel::<StatsUpdate>(8);
        let started = Instant::now();
        let sampler = Sampler::new(
            "win10-1".to_owned(),
            sink,
            probe,
            started,
            LinkSetup {
                quality: "高清",
                color_depth: 24,
                compression: true,
                graphics_pipeline: true,
                graphics_pipeline_active: true,
                hardware_decode_available: true,
                hardware_decode_note: "可用",
            },
            Arc::new(SharedTiming::default()),
            Arc::new(SharedTiming::default()),
        );
        (sampler, receiver, started)
    }

    fn totals(bytes_in: u64, bytes_out: u64) -> WireTotals {
        WireTotals {
            bytes_in,
            bytes_out,
        }
    }

    fn info(rtt_us: u32, bytes_in: u64, bytes_out: u64) -> TCP_INFO_v0 {
        TCP_INFO_v0 {
            RttUs: rtt_us,
            BytesIn: bytes_in,
            BytesOut: bytes_out,
            ..Default::default()
        }
    }

    #[test]
    fn a_full_second_of_activity_becomes_a_rate() {
        let previous = totals(1_000_000, 250_000);
        let (rtt_us, rx, tx) = window(
            Some(info(4_500, 3_000_000, 500_000)),
            Some(previous),
            Duration::from_secs(1),
        );
        assert_eq!(rtt_us, Some(4_500));
        assert_eq!(rx, 2_000_000);
        assert_eq!(tx, 250_000);
    }

    /// 第一次采样没有前值，把整条连接的累计字节当成「这一秒收的」会是几十倍的假速率。
    #[test]
    fn the_first_window_reports_no_rate() {
        let (rtt_us, rx, tx) = window(
            Some(info(4_500, 90_000_000, 9_000_000)),
            None,
            Duration::from_secs(1),
        );
        assert_eq!(rtt_us, Some(4_500), "延迟不需要前值，照样能报");
        assert_eq!((rx, tx), (0, 0));
    }

    /// 连接刚起步时内核给的 RTT 样本是 0，显示成「0ms」比不显示更误导。
    #[test]
    fn a_zero_rtt_sample_is_not_a_measurement() {
        let (rtt_us, _rx, _tx) = window(
            Some(info(0, 10, 10)),
            Some(totals(0, 0)),
            Duration::from_secs(1),
        );
        assert_eq!(rtt_us, None);
    }

    #[test]
    fn a_session_without_a_probe_has_nothing_but_frames() {
        let (mut sampler, _receiver, started) = sampler(None);
        sampler.count_frame();
        let stats = sampler.sample(started + Duration::from_secs(1));
        assert_eq!(stats.rtt_us, None);
        assert_eq!((stats.rx_bps, stats.tx_bps), (0, 0));
        assert_eq!(stats.fps, 1);
        // 连接时定下的画质与压缩设置原样带在每一条指标里，界面用它提示这次用的是哪一档。
        assert_eq!(stats.setup.quality, "高清");
        assert_eq!(stats.setup.color_depth, 24);
        assert!(stats.setup.compression);
    }

    /// 窗口是滑动的：上一秒数过的帧不能重复算进这一秒。
    #[test]
    fn the_frame_window_resets_after_it_is_read() {
        let (mut sampler, _receiver, started) = sampler(None);
        sampler.count_frame();
        sampler.publish(started);
        assert_eq!(sampler.sample(started + Duration::from_secs(1)).fps, 0);
    }

    /// 定时器第一次触发几乎不耗时，直接除会把速率放大成假数。
    #[test]
    fn an_empty_window_never_divides_by_zero() {
        let (mut sampler, _receiver, started) = sampler(None);
        sampler.count_frame();
        assert_eq!(
            sampler.sample(started).fps,
            1_000,
            "一个帧摊到不足 1ms 的窗口"
        );
        assert_eq!(sampler.sample(started).fps, 0);
    }

    #[test]
    fn publishing_reaches_the_subscriber() {
        let (mut sampler, mut receiver, started) = sampler(None);
        sampler.count_frame();

        sampler.publish(started + Duration::from_secs(1));
        let update = receiver.try_recv().expect("采样要广播出去");
        assert_eq!(update.host_id, "win10-1");
        assert_eq!(update.stats.fps, 1);
    }

    /// 真发一次系统调用。探针曾经每秒都被拒（`WSAEINVAL`）而失败是静默的，界面上只表现为
    /// 延迟 `--`、带宽 0；只测纯逻辑抓不到这一类问题，所以要拿一条真实连接量一次。
    #[test]
    fn the_probe_reads_back_the_connection_it_was_given() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("本地监听");
        let address = listener.local_addr().expect("本地地址");
        let client = std::net::TcpStream::connect(address).expect("本地连接");
        let (_server, _) = listener.accept().expect("接受这条连接");

        let probe = TcpProbe::clone_from(&client).expect("复制连接句柄");
        let info = probe.info().expect("TCP_INFO 要能取回来");
        assert!(info.Mss > 0, "Mss 还是 0 说明结构根本没被填，调用没被接受");
    }

    #[test]
    fn per_second_handles_a_counter_that_went_backwards() {
        assert_eq!(per_second(10, 20, Duration::from_secs(1)), 0);
        assert_eq!(per_second(0, 0, Duration::ZERO), 0);
    }

    #[test]
    fn a_timing_window_averages_and_keeps_the_maximum() {
        let mut window = TimingWindow::default();
        window.record(Duration::from_micros(100));
        window.record(Duration::from_micros(300));
        assert_eq!(
            window.take(),
            Timing {
                avg_us: 200,
                max_us: 300
            }
        );
        assert_eq!(window.take(), Timing::default(), "结算后要清空");
    }

    #[test]
    fn an_empty_timing_window_reports_zero() {
        assert_eq!(TimingWindow::default().take(), Timing::default());
    }

    #[test]
    fn a_shared_timing_survives_being_recorded_from_another_thread() {
        let timing = Arc::new(SharedTiming::default());
        let other = Arc::clone(&timing);
        std::thread::spawn(move || other.record(Duration::from_micros(500)))
            .join()
            .expect("线程");
        assert_eq!(
            timing.take(),
            Timing {
                avg_us: 500,
                max_us: 500
            }
        );
        assert_eq!(timing.take(), Timing::default());
    }

    /// 结算与记录并发时，结算出来的三个数必须出自同一个窗口。
    #[test]
    fn a_shared_timing_never_reports_a_torn_snapshot() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let timing = Arc::new(SharedTiming::default());
        let stop = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicBool::new(false));
        let producer = {
            let timing = Arc::clone(&timing);
            let stop = Arc::clone(&stop);
            let ready = Arc::clone(&ready);
            std::thread::spawn(move || {
                ready.store(true, Ordering::Relaxed);
                while !stop.load(Ordering::Relaxed) {
                    timing.record(Duration::from_micros(500));
                }
            })
        };
        // 新线程要过一阵才真正跑起来：不等到它开工，结算这一侧可能一个样本都没撞上。
        while !ready.load(Ordering::Relaxed) {
            std::hint::spin_loop();
        }

        // 每个样本都是 500 微秒：只要和与个数取自同一窗口，平均就不可能超过最大。
        for _ in 0..100_000 {
            let sample = timing.take();
            assert!(sample.avg_us <= sample.max_us, "平均超过最大：{sample:?}");
            assert!(sample.max_us <= 500, "最大值被夸大了：{sample:?}");
        }

        stop.store(true, Ordering::Relaxed);
        producer.join().expect("线程");
        let rest = timing.take();
        assert!(rest.avg_us <= rest.max_us, "平均超过最大：{rest:?}");
    }

    #[test]
    fn stage_timings_reach_the_published_stats() {
        let (mut sampler, mut receiver, started) = sampler(None);
        sampler.record_decode(Duration::from_micros(800));
        sampler.record_publish(Duration::from_micros(200));
        sampler.publish(started + Duration::from_secs(1));
        let update = receiver.try_recv().expect("采样要广播出去");
        assert_eq!(
            update.stats.timings.decode,
            Timing {
                avg_us: 800,
                max_us: 800
            }
        );
        assert_eq!(
            update.stats.timings.publish,
            Timing {
                avg_us: 200,
                max_us: 200
            }
        );
        assert_eq!(
            update.stats.timings.input,
            Timing::default(),
            "还没有输入样本"
        );
        assert_eq!(
            update.stats.timings.hardware_decode,
            Timing::default(),
            "还没有硬解样本"
        );
    }

    #[test]
    fn hardware_decode_timings_come_from_another_thread() {
        let (mut sampler, mut receiver, started) = sampler(None);
        let hardware = Arc::new(SharedTiming::default());
        let other = Arc::clone(&hardware);
        std::thread::spawn(move || other.record(Duration::from_micros(1_200)))
            .join()
            .expect("线程");
        sampler.hardware_decode = hardware;

        sampler.publish(started + Duration::from_secs(1));
        let update = receiver.try_recv().expect("采样要广播出去");
        assert_eq!(
            update.stats.timings.hardware_decode,
            Timing {
                avg_us: 1_200,
                max_us: 1_200
            }
        );
    }
}
