//! 会话画面与状态的桥：把引擎的帧、状态搬到 egui 的纹理与状态栏文案。
//!
//! 引擎那边是「一台主机一条线程 + watch 帧通道」，egui 这边是「每帧重建界面」，节奏完全不同。
//! 这里每帧做三件事：把积压的状态变化取干、把比上次新的那一帧换成纹理、在确实有新画面时主动唤醒
//! 重绘——不然使用者不动窗口就不会重绘，画面会停在旧帧上。
//!
//! 反方向也有一次叫醒：会话线程每发布一帧就通过引擎里登记的回调请求重绘（见 [`Live::new`]）。
//! 没有它，远端静止一会儿之后的第一下变化要等到下一次定时重绘才上屏。
//!
//! 纹理只重传变化的那一块：会话侧每次发布都按「这一帧改了画面上哪块区域」打包出一份快照（见
//! `rdp_wall_rdp::frame`），这里直接拿快照上传，不再回读会话线程的整帧缓冲。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

use eframe::egui;
use rdp_wall_core::model::{
    AppSettings, GraphicsCodec as GraphicsCodecSetting, PictureQuality, RdpProfile, RefreshRate,
};
use rdp_wall_rdp::GraphicsCodec;
use rdp_wall_rdp::StatusReceiver;
use rdp_wall_rdp::command::SessionCommand;
use rdp_wall_rdp::engine::{Engine, FrameReceiver, StatsReceiver};
use rdp_wall_rdp::frame::Upload;
use rdp_wall_rdp::manager::{ConnectError, DisconnectOutcome};
use rdp_wall_rdp::pacing::Refresh;
use rdp_wall_rdp::quality::{QualityChoice, QualityLevel};
use rdp_wall_rdp::session::{SessionParams, SessionStatus, StatusUpdate};
use rdp_wall_rdp::stats::{SessionStats, Timing};

use crate::layout::MetricsLevel;

/// 指标一秒一跳，界面要按同样的节奏醒过来一次。
const STATS_REPAINT_AFTER: Duration = Duration::from_millis(1_100);

/// 外部重绘请求的合并窗口（毫秒）：一个窗口内来的多次请求只触发一次重绘。
///
/// 默认 16ms（约 60Hz）：比大多数显示器的刷新周期略短，既不会让画面明显变迟，又能把
/// 多路同屏时每秒几百次的请求压到每秒最多 60 次。打开「低延迟显示」时收到 8ms：
/// 画面最多晚半个节拍而不是一个。
static REPAINT_WINDOW_MS: AtomicU64 = AtomicU64::new(16);

/// 启动时按设置调整合并窗口。
pub fn set_repaint_window_ms(ms: u64) {
    REPAINT_WINDOW_MS.store(ms, std::sync::atomic::Ordering::Relaxed);
}

/// 上一次外部重绘请求的时刻；用来按 [`REPAINT_MERGE_WINDOW`] 合并请求。
static LAST_REPAINT: Mutex<Option<Instant>> = Mutex::new(None);

/// 会话线程「有新画面了」时叫醒界面，但按节拍合并。
///
/// 会话线程每帧都会调一次。多路同屏时这是每秒几百次，而 egui 每次重绘都要重走整个界面；
/// 拖动窗口时系统本身也在连续重绘，叠加起来就是「挪一下窗口 CPU 很高」。
///
/// 合并的代价是画面最多晚一个节拍（约 16ms），与「固定帧率」模式一致。
/// 注意用 `request_repaint`（立刻重绘）而不是 `request_repaint_after`：后者是「最晚多久之后
/// 重绘」，在界面本来就醒着的时候不会额外触发重绘，起不到合并作用。
fn request_repaint_throttled(ctx: &egui::Context) {
    let now = Instant::now();
    let window =
        Duration::from_millis(REPAINT_WINDOW_MS.load(std::sync::atomic::Ordering::Relaxed));
    let mut last = LAST_REPAINT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let due = match *last {
        Some(at) => now.saturating_duration_since(at) >= window,
        None => true,
    };
    if !due {
        return;
    }
    *last = Some(now);
    drop(last);
    ctx.request_repaint();
}

/// 状态栏里显示这一路会话状态的那句话。
pub fn status_text(name: &str, status: &SessionStatus) -> String {
    match status {
        SessionStatus::Connecting => format!("「{name}」连接中"),
        SessionStatus::Connected { width, height } => format!("「{name}」已连接 {width}×{height}"),
        SessionStatus::Closed => format!("「{name}」已结束"),
        SessionStatus::Failed(detail) => format!("「{name}」连接失败：{}", detail.message),
    }
}

/// 格子里那枚状态点的颜色。
///
/// 状态点太小，只能靠颜色区分：没连过的用中性灰，连接中用琥珀，已连接用绿，失败用红。
pub fn status_dot_color(status: Option<&SessionStatus>) -> egui::Color32 {
    match status {
        Some(SessionStatus::Connecting) => crate::theme::WARNING,
        Some(SessionStatus::Connected { .. }) => crate::theme::SUCCESS,
        Some(SessionStatus::Failed(_)) => crate::theme::DANGER,
        Some(SessionStatus::Closed) | None => crate::theme::TEXT_FAINT,
    }
}

/// 这一路现在该给什么连接按钮；正在连接、或已经有画面在等的都不给。
pub fn connect_label(status: Option<&SessionStatus>) -> Option<&'static str> {
    match status {
        None => Some("连接"),
        Some(SessionStatus::Closed) | Some(SessionStatus::Failed(_)) => Some("重新连接"),
        Some(SessionStatus::Connecting) | Some(SessionStatus::Connected { .. }) => None,
    }
}

/// 标题栏那行指标。`Compact` 砍掉带宽，`Hidden` 返回空串（格子太窄）。
pub fn metrics_text(stats: &SessionStats, level: MetricsLevel, unit: BitrateUnit) -> String {
    let latency = format_latency(stats.rtt_us);
    let frames = format!("{}fps", stats.fps);
    match level {
        MetricsLevel::Full => format!(
            "{latency} · {frames} · {}",
            format_bitrate(stats.rx_bps + stats.tx_bps, unit)
        ),
        MetricsLevel::Compact => format!("{latency} · {frames}"),
        MetricsLevel::Hidden => String::new(),
    }
}

/// 会话线程那边结算出来的一段耗时：那一秒里一帧都没有时两个数都是 0，显示成占位符。
///
/// 这四个字段没有 `Option` 包着，「0」在这里只能是「窗口里没有帧」，不是「量到了 0」。
fn format_stage_timing(timing: Timing) -> String {
    if timing.max_us == 0 {
        "--".to_owned()
    } else {
        format_latency(Some(timing.avg_us))
    }
}

/// 「硬解」这一格专用：`--` 在这里太容易读成「不支持」，而本机支持却没帧
/// （服务端没下发 H.264）是另一回事。三种状态分开说清楚：
/// 不可用 / 本秒无帧 / 实测毫秒数。
fn format_hardware_timing(available: bool, timing: Timing) -> String {
    if !available {
        "不可用".to_owned()
    } else if timing.max_us == 0 {
        "本秒无帧".to_owned()
    } else {
        format_latency(Some(timing.avg_us))
    }
}

/// 界面上量到的这一帧上屏耗时：`None` 才是「这一路还没有任何上传样本」。
///
/// `Some` 一律按数值显示——不足 1 微秒会被整微秒截成 0，那是量到的数，不是「没量到」；
/// 把两者都写成 `--` 会让一次真实的上传把上一帧的数冲掉。
fn format_upload_timing(timing: Option<Timing>) -> String {
    match timing {
        None => "--".to_owned(),
        Some(timing) => format_latency(Some(timing.avg_us)),
    }
}

/// 一帧从「解包」到「上屏」各段耗时之和（窗口内的平均值相加）。
///
/// 不含「输入」：键鼠走独立线程，不在这一帧的链路上。各段的 `max` 不会同时发生，
/// 所以这里把 `max` 也直接相加，表示最坏情况的上界而不是实测值。
fn total_timing(stats: &SessionStats, upload: Option<Timing>) -> Timing {
    let parts = [
        stats.timings.decode,
        stats.timings.hardware_decode,
        stats.timings.hardware_readback,
        stats.timings.publish,
        upload.unwrap_or_default(),
    ];
    let sum = |pick: fn(&Timing) -> u32| -> u64 { parts.iter().map(|t| u64::from(pick(t))).sum() };
    Timing {
        avg_us: u32::try_from(sum(|t| t.avg_us)).unwrap_or(u32::MAX),
        max_us: u32::try_from(sum(|t| t.max_us)).unwrap_or(u32::MAX),
    }
}

/// 悬停时把上下行拆开：屏幕上那一个带宽是两者之和，不说明容易被看成只有下行。
///
/// 顺带报出这一路连接实际谈定的画质、线路压缩与图形管线。
///
/// 图形管线特别拆成三句：「本机要了」「本机硬解建没建起来」「远端有没有确认能力集」——
/// 只说「已开启」会让人误以为远端真的下发 H.264 了。
///
/// 固定四行排版：带宽画质 / 图形管线 / 本机硬解 / 五段耗时。行都不长，窄提示框里也不会
/// 折出孤字（「远端已支持」被拆成两行那种）。
pub fn metrics_tooltip(stats: &SessionStats, upload: Option<Timing>, unit: BitrateUnit) -> String {
    let (graphics, local) = if !stats.setup.graphics_pipeline {
        ("图形管线：未启用".to_owned(), "本机硬解：不可用".to_owned())
    } else {
        (
            format!(
                "图形管线：已请求 · 远端{}",
                if stats.setup.graphics_pipeline_active {
                    "已支持"
                } else {
                    "未确认"
                }
            ),
            if stats.setup.hardware_decode_note == "可用" {
                "本机硬解：可用".to_owned()
            } else {
                "本机硬解：不可用".to_owned()
            },
        )
    };
    let hard = format_hardware_timing(
        stats.setup.hardware_decode_available,
        stats.timings.hardware_decode,
    );
    format!(
        "下行 {} · 上行 {} · 画质 {}（{} 位色）· 线路压缩{}\n{}\n{}\n解码 {} · 硬解 {} · 读回 {} · 发布 {} · 输入 {} · 上屏 {} · 总计 {}",
        format_bitrate(stats.rx_bps, unit),
        format_bitrate(stats.tx_bps, unit),
        stats.setup.quality,
        stats.setup.color_depth,
        if stats.setup.compression {
            "已开启"
        } else {
            "已关闭"
        },
        graphics,
        local,
        format_stage_timing(stats.timings.decode),
        hard,
        format_stage_timing(stats.timings.hardware_readback),
        format_stage_timing(stats.timings.publish),
        format_stage_timing(stats.timings.input),
        format_upload_timing(upload),
        format_stage_timing(total_timing(stats, upload)),
    )
}

/// 放大视图标题旁的字段，按固定顺序返回，调用方逐列渲染做对齐：
/// 下行 / 上行 / 解码 / 硬解 / 读回 / 发布 / 输入 / 上屏。
///
/// 画质、线路压缩、图形管线与本机硬解的可用性不在这行（标题空间有限），仍看悬停提示与格子。
pub fn metrics_fields(
    stats: &SessionStats,
    upload: Option<Timing>,
    unit: BitrateUnit,
) -> Vec<String> {
    vec![
        format!("下行 {}", format_bitrate(stats.rx_bps, unit)),
        format!("上行 {}", format_bitrate(stats.tx_bps, unit)),
        format!("解码 {}", format_stage_timing(stats.timings.decode)),
        format!(
            "硬解 {}",
            format_hardware_timing(
                stats.setup.hardware_decode_available,
                stats.timings.hardware_decode
            )
        ),
        format!(
            "读回 {}",
            format_stage_timing(stats.timings.hardware_readback)
        ),
        format!("发布 {}", format_stage_timing(stats.timings.publish)),
        format!("输入 {}", format_stage_timing(stats.timings.input)),
        format!("上屏 {}", format_upload_timing(upload)),
        format!("总计 {}", format_stage_timing(total_timing(stats, upload))),
    ]
}

/// 设置里的画质 → 连接参数。「自动」原样交给会话，由它按连接时的往返延迟挑档位。
pub fn quality_of(setting: PictureQuality) -> QualityChoice {
    match setting {
        PictureQuality::Smooth => QualityChoice::Fixed(QualityLevel::Smooth),
        PictureQuality::High => QualityChoice::Fixed(QualityLevel::High),
        PictureQuality::Ultra => QualityChoice::Fixed(QualityLevel::Ultra),
        PictureQuality::Original => QualityChoice::Fixed(QualityLevel::Original),
        PictureQuality::Auto => QualityChoice::Auto,
    }
}

/// 设置里的画面刷新率与「固定帧率」→ 节拍参数。刷新率选了「自动」就是不设上限，
/// 这时「固定帧率」没有对象，不起作用。
pub fn refresh_of(rate: RefreshRate, fixed: bool) -> Refresh {
    match rate.hertz() {
        Some(hertz) => Refresh::capped(hertz, fixed),
        None => Refresh::Auto,
    }
}

/// 设置里的「图形管线编码」→ 连接参数。AVC444 交 YUV 平面（服务端硬件编码的前提），
/// AVC420 自己换算成 RGBA、读回量减半。
pub fn graphics_codec_of(setting: GraphicsCodecSetting) -> GraphicsCodec {
    match setting {
        GraphicsCodecSetting::Avc444 => GraphicsCodec::Avc444,
        GraphicsCodecSetting::Avc420 => GraphicsCodec::Avc420,
    }
}

/// 延迟文案。局域网常见的是 1–3ms，取整就全成了「1ms」，所以 10ms 以下保留一位小数。
pub fn format_latency(rtt_us: Option<u32>) -> String {
    match rtt_us {
        None => "--".to_owned(),
        Some(us) if us < 10_000 => format!("{:.1}ms", f64::from(us) / 1_000.0),
        Some(us) => format!("{}ms", us / 1_000),
    }
}

/// 带宽显示单位（设置在「屏幕墙 → 带宽单位」）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitrateUnit {
    /// 兆比特每秒：网络工具的惯例，默认。
    Megabits,
    /// 兆字节每秒：和文件传输速度同一把尺子。
    Megabytes,
}

impl BitrateUnit {
    /// 配置文件里的字符串 → 单位；认不了的按默认 Mbps（`AppSettings::normalize` 同样兜底）。
    pub fn from_setting(raw: &str) -> Self {
        if raw == rdp_wall_core::model::BANDWIDTH_UNIT_MB_PER_SEC {
            Self::Megabytes
        } else {
            Self::Megabits
        }
    }
}

/// 带宽文案。Mbps 按比特说（网络惯例，档位记号与设置里的「Mbps」保持一致），不到 1Mb/s
/// 退回 Kbps；MB/s 按字节说，不到 1MB/s 退回 KB/s——两种单位各自的「小数值退回小单位」
/// 规则一致，读的人不用换算。
pub fn format_bitrate(bytes_per_sec: u64, unit: BitrateUnit) -> String {
    match unit {
        BitrateUnit::Megabits => {
            const KILOBIT: f64 = 1_000.0;
            const MEGABIT: f64 = 1_000_000.0;
            let bits = bytes_per_sec as f64 * 8.0;
            if bits >= MEGABIT {
                format!("{:.1}Mbps", bits / MEGABIT)
            } else if bits >= KILOBIT {
                format!("{:.0}Kbps", bits / KILOBIT)
            } else {
                format!("{bits:.0}bps")
            }
        }
        BitrateUnit::Megabytes => {
            const KILOBYTE: f64 = 1_000.0;
            const MEGABYTE: f64 = 1_000_000.0;
            let bytes = bytes_per_sec as f64;
            if bytes >= MEGABYTE {
                format!("{:.1}MB/s", bytes / MEGABYTE)
            } else if bytes >= KILOBYTE {
                format!("{:.0}KB/s", bytes / KILOBYTE)
            } else {
                format!("{bytes:.0}B/s")
            }
        }
    }
}

/// 一路会话在界面侧的纹理。
///
/// 尺寸变了必须重建纹理：`TextureHandle::set` / `set_partial` 只能原地改同尺寸的内容，而
/// 动态分辨率会改尺寸。重新激活还会让帧号从头数，所以重建的判断要连代际号一起比。
struct Picture {
    /// 纹理上已经是第几帧的画面；下一帧只需上传从这一帧之后变过的区域。
    seq: u64,
    /// 这张纹理属于第几代帧缓冲。代际一变就整幅重建，避免跨代的帧号把更新判成「没有新画面」。
    epoch: u64,
    texture: egui::TextureHandle,
}

/// 一路会话的动态分辨率节流状态。
///
/// 改远端分辨率要付一次重新激活（实测约 350ms 收不到画面），所以「量到尺寸」和「该发请求」是两件事：
/// 尺寸得先停下来，且不能和上一个请求叠在一起。
struct ResizeWatch {
    /// 画面区上一次量到的尺寸。
    area: (u32, u32),
    /// 这个尺寸是从什么时候开始保持的。
    seen_at: std::time::Instant,
    /// 上一次发出去的尺寸：去重与容差的基准。
    sent: Option<(u32, u32)>,
    /// 发出去之后到服务端回报新尺寸之间的时刻。
    waiting_since: Option<std::time::Instant>,
}

impl ResizeWatch {
    fn new(area: (u32, u32), now: std::time::Instant) -> Self {
        Self {
            area,
            seen_at: now,
            sent: None,
            waiting_since: None,
        }
    }
}

pub struct Live {
    engine: Engine,
    statuses: StatusReceiver,
    status_of: HashMap<String, SessionStatus>,
    /// 指标通道。与状态分开：状态要参与连接记账和失败弹窗，每秒一条数字会污染它。
    samples: StatsReceiver,
    stats_of: HashMap<String, SessionStats>,
    receivers: HashMap<String, FrameReceiver>,
    pictures: HashMap<String, Picture>,
    /// 动态分辨率的节流状态：已经请求过的尺寸不再重复发。
    resizes: HashMap<String, ResizeWatch>,
    /// 最近一帧的上传耗时，指标提示里显示。
    upload_of: HashMap<String, Timing>,
}

impl Live {
    pub fn new(ctx: &egui::Context) -> Self {
        // 会话线程每发布一帧就请求一次重绘。`request_repaint` 可以从任何线程调用；界面正忙着
        // 绘制时来的请求会并入下一帧，不会堆积。
        //
        // 但「每帧都请求」在多路同屏时会变成重绘风暴：N 路 × 每秒帧数 = 每秒几百次请求，
        // 而 egui 每次重绘都要重新走完整个界面（布局、文字、纹理上传）。拖动窗口时系统本身
        // 也在连续重绘，两者叠加就是「挪一下窗口 CPU 就很高」。
        //
        // 这里按显示刷新率合并：一个节拍内来的多次请求只触发一次重绘。画面最多晚一个节拍
        // （约 16ms），与「固定帧率」模式的代价一致。
        let ctx = ctx.clone();
        let wake = Arc::new(move || request_repaint_throttled(&ctx));
        let engine = Engine::with_wake(wake);
        let statuses = engine.subscribe_status();
        let samples = engine.subscribe_stats();
        Self {
            engine,
            statuses,
            status_of: HashMap::new(),
            samples,
            stats_of: HashMap::new(),
            receivers: HashMap::new(),
            pictures: HashMap::new(),
            resizes: HashMap::new(),
            upload_of: HashMap::new(),
        }
    }

    /// 发起连接。同一台主机重复请求由引擎挡下，界面把原因显示出来。
    ///
    /// 画质、画面刷新率与「固定帧率」取自设置，在这次连接里生效（改了设置要重连才换）。
    /// 主机属性里的「颜色深度」是上限：画质档位要的色深比它高时，按主机说的来。
    pub fn connect(
        &mut self,
        profile: &RdpProfile,
        settings: &AppSettings,
    ) -> Result<(), ConnectError> {
        let params = SessionParams {
            host_id: profile.id.clone(),
            host: profile.host.clone(),
            port: profile.port as u16,
            username: profile.username.clone(),
            password: profile.password.clone(),
            width: profile.desktop_width as u16,
            height: profile.desktop_height as u16,
            accept_invalid_certificate: settings.accept_certificate_warnings,
            quality: quality_of(settings.picture_quality),
            color_depth_cap: u16::try_from(profile.color_depth).unwrap_or(32),
            refresh: refresh_of(settings.refresh_rate, settings.fixed_frame_rate),
            compression: true,
            audio: settings.audio_playback,
            graphics_pipeline: settings.graphics_pipeline,
            hardware_decode_limit: settings.hardware_decode_limit,
            graphics_codec: graphics_codec_of(settings.graphics_codec),
        };
        // 帧通道按主机复用，重连后拿到的还是同一条，这里只是确保本端订阅过。
        let receiver = self.engine.frames(&profile.id);
        self.receivers.entry(profile.id.clone()).or_insert(receiver);
        self.resizes.remove(&profile.id);
        self.stats_of.remove(&profile.id);
        // 新会话从零开始计时：上一条连接留下的上屏耗时不该挂在这条新连接上。
        self.upload_of.remove(&profile.id);
        self.engine.connect(params)
    }

    pub fn disconnect(&mut self, host_id: &str) -> DisconnectOutcome {
        self.engine.disconnect(host_id)
    }

    pub fn status(&self, host_id: &str) -> Option<&SessionStatus> {
        self.status_of.get(host_id)
    }

    /// 这一路的当前画面纹理；没有画面（未连接或已结束）时为 `None`。
    pub fn picture(&self, host_id: &str) -> Option<&egui::TextureHandle> {
        self.pictures.get(host_id).map(|picture| &picture.texture)
    }

    /// 这一路最近一秒的指标；没有会话在跑时为 `None`。
    pub fn stats(&self, host_id: &str) -> Option<&SessionStats> {
        self.stats_of.get(host_id)
    }

    /// 这一路最近一帧从取快照到纹理上传完成的耗时。
    ///
    /// 没有真的上传的帧不更新它：画面静止、或纹理上已经是这一帧时，提示里的「上屏」要保持上一次的数，
    /// 而不是闪成占位符。`Some` 里即使两个数都是 0（不足 1 微秒被整微秒截断）也是量到的结果。
    pub fn upload_timing(&self, host_id: &str) -> Option<Timing> {
        self.upload_of.get(host_id).copied()
    }

    /// 转发一条输入指令；会话不在时返回 `false`，调用方直接丢弃这次事件。
    pub fn send(&self, host_id: &str, command: SessionCommand) -> bool {
        self.engine.send(host_id, command)
    }

    /// 放大视图里把画面区量到的尺寸报上来，该不该发给远端由 [`layout::should_request_resize`] 决定。
    ///
    /// 每帧都要调：拖动窗口边框时这里会连续收到新尺寸，节流的意义就是别让它们一个个发出去。
    pub fn request_resize(
        &mut self,
        host_id: &str,
        mode: rdp_wall_core::model::DisplayMode,
        width: u32,
        height: u32,
    ) {
        if width > u32::from(u16::MAX) || height > u32::from(u16::MAX) {
            return;
        }
        let now = std::time::Instant::now();
        let target = (width, height);
        let watch = self
            .resizes
            .entry(host_id.to_owned())
            .or_insert_with(|| ResizeWatch::new(target, now));
        if watch.area != target {
            watch.area = target;
            watch.seen_at = now;
        }

        let waiting_for = watch
            .waiting_since
            .map(|sent_at| now.duration_since(sent_at));
        if !crate::layout::should_request_resize(
            mode,
            target,
            now.duration_since(watch.seen_at),
            watch.sent,
            waiting_for,
        ) {
            return;
        }

        let command = SessionCommand::Resize {
            width: width as u16,
            height: height as u16,
        };
        if self.engine.send(host_id, command) {
            watch.sent = Some(target);
            watch.waiting_since = Some(now);
        }
    }

    /// 每帧调用：取走状态变化、指标采样与新画面，返回本帧取到的状态变化（界面用它写状态栏、弹失败详情）。
    ///
    /// 只搬「最新一帧」：会话任务只保留最后一帧，界面卡住时旧帧本来就已经被覆盖，追帧没有意义。指标
    /// 也是一台只留最近一秒。
    pub fn pump(&mut self, ctx: &egui::Context) -> Vec<StatusUpdate> {
        let updates = self.statuses.drain();
        for update in &updates {
            // 会话一结束就把纹理丢掉：留着最后一帧会让人以为画面还在动。
            if matches!(
                update.status,
                SessionStatus::Closed | SessionStatus::Failed(_)
            ) {
                self.pictures.remove(&update.host_id);
                self.resizes.remove(&update.host_id);
                // 指标同理：连接都没了还在跳「12ms · 24fps」，那是骗人的。
                self.stats_of.remove(&update.host_id);
                self.upload_of.remove(&update.host_id);
            }
            // 服务端报回新尺寸，说明上一次请求已经落地，可以接受下一次了。
            if matches!(update.status, SessionStatus::Connected { .. }) {
                if let Some(watch) = self.resizes.get_mut(&update.host_id) {
                    watch.waiting_since = None;
                }
            }
            self.status_of
                .insert(update.host_id.clone(), update.status.clone());
        }

        for update in self.samples.drain() {
            self.stats_of.insert(update.host_id, update.stats);
        }

        let mut painted = false;
        for (host_id, receiver) in self.receivers.iter_mut() {
            // 表要在取快照之前起：上屏耗时按设计文档的定义是「界面取帧到纹理上传完成」，取帧本身算在内。
            let started = std::time::Instant::now();
            let Some(snapshot) = receiver.take() else {
                continue;
            };
            let resolution = [usize::from(snapshot.width), usize::from(snapshot.height)];
            let rebuilt = self.pictures.get(host_id).is_none_or(|existing| {
                existing.epoch != snapshot.epoch || existing.texture.resolution() != resolution
            });
            if rebuilt && !snapshot.is_full() {
                // 换代或换尺寸却只拿到一块：先请会话线程发整幅，这一帧不画。
                receiver.request_full();
                continue;
            }
            let updated = upload(&mut self.pictures, ctx, host_id, &snapshot);
            if updated {
                painted = true;
                // 只在这一帧真的上传了才结算：没有新画面的帧、纹理上已经是这一帧的帧都保留上一次的值，
                // 否则提示里的「上屏」会闪成占位符。这一帧只有一次采样，平均与最大是同一个数。
                let micros = u32::try_from(started.elapsed().as_micros()).unwrap_or(u32::MAX);
                self.upload_of.insert(
                    host_id.clone(),
                    Timing {
                        avg_us: micros,
                        max_us: micros,
                    },
                );
            }
        }
        if painted {
            ctx.request_repaint();
        } else if !self.stats_of.is_empty() {
            // 指标每秒一跳，而空闲的连接一帧都不会送来：不自己安排一次醒来，那几个数就冻在屏幕上了。
            ctx.request_repaint_after(STATS_REPAINT_AFTER);
        }
        updates
    }
}

/// 把一块快照搬到纹理上，返回画面是否真的更新了。
///
/// 快照自带紧凑打包的像素，界面不再回读会话线程的整帧缓冲，也就没有锁可等。
/// 远程画面是不透明的 RGBA32，按「未预乘」解释。
fn upload(
    pictures: &mut HashMap<String, Picture>,
    ctx: &egui::Context,
    host_id: &str,
    upload: &Upload,
) -> bool {
    let resolution = [usize::from(upload.width), usize::from(upload.height)];
    let linear = egui::TextureOptions::LINEAR;

    match pictures.get_mut(host_id) {
        // 纹理上已经是这一帧。
        Some(existing) if existing.epoch == upload.epoch && existing.seq == upload.seq => false,
        // 同一次激活、尺寸没变：只上传快照盖住的那一块。
        Some(existing)
            if existing.epoch == upload.epoch && existing.texture.resolution() == resolution =>
        {
            existing.seq = upload.seq;
            existing.texture.set_partial(
                [upload.region.left as usize, upload.region.top as usize],
                egui::ColorImage::from_rgba_unmultiplied(
                    [
                        upload.region.width() as usize,
                        upload.region.height() as usize,
                    ],
                    &upload.pixels,
                ),
                linear,
            );
            true
        }
        // 第一帧、远端改了分辨率，或重新激活换了代：整幅上传成一张新纹理。
        _ => {
            let texture = ctx.load_texture(
                format!("rdp-{host_id}"),
                egui::ColorImage::from_rgba_unmultiplied(resolution, &upload.pixels),
                linear,
            );
            pictures.insert(
                host_id.to_owned(),
                Picture {
                    seq: upload.seq,
                    epoch: upload.epoch,
                    texture,
                },
            );
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Instant;

    use super::status_dot_color;
    use super::status_text;
    use super::{
        BitrateUnit, Live, connect_label, format_bitrate, format_latency, metrics_fields,
        metrics_text, metrics_tooltip, quality_of, refresh_of, upload,
    };
    use crate::layout::MetricsLevel;
    use crate::theme;
    use rdp_wall_core::model::{PictureQuality, RefreshRate};
    use rdp_wall_rdp::SessionStatus;
    use rdp_wall_rdp::error::{SessionError, describe};
    use rdp_wall_rdp::frame::{FrameBuffer, FrameSink, Region, Upload};
    use rdp_wall_rdp::pacing::Refresh;
    use rdp_wall_rdp::quality::{QualityChoice, QualityLevel};
    use rdp_wall_rdp::stats::LinkSetup;
    use rdp_wall_rdp::stats::SessionStats;
    use rdp_wall_rdp::stats::Timing;

    #[test]
    fn an_unknown_status_shows_the_neutral_dot() {
        assert_eq!(status_dot_color(None), theme::TEXT_FAINT);
    }

    #[test]
    fn each_session_state_has_its_own_dot_color() {
        let connecting = status_dot_color(Some(&SessionStatus::Connecting));
        let connected = status_dot_color(Some(&SessionStatus::Connected {
            width: 1,
            height: 1,
        }));
        let failed = status_dot_color(Some(&SessionStatus::Failed(describe(&SessionError::Tls {
            reason: "x".to_owned(),
        }))));

        assert_eq!(connecting, theme::WARNING);
        assert_eq!(connected, theme::SUCCESS);
        assert_eq!(failed, theme::DANGER);
        assert_ne!(connecting, connected, "连接中与已连接必须看得出区别");
        assert_ne!(
            status_dot_color(None),
            connected,
            "未连接与已连接必须看得出区别"
        );
    }

    #[test]
    fn connecting_status_names_the_host_and_says_connecting() {
        assert_eq!(
            status_text("win10-1", &SessionStatus::Connecting),
            "「win10-1」连接中"
        );
    }

    #[test]
    fn connected_status_shows_the_remote_picture_size() {
        assert_eq!(
            status_text(
                "win10-1",
                &SessionStatus::Connected {
                    width: 1280,
                    height: 1024
                }
            ),
            "「win10-1」已连接 1280×1024"
        );
    }

    #[test]
    fn closed_status_does_not_sound_like_an_error() {
        assert_eq!(
            status_text("win10-1", &SessionStatus::Closed),
            "「win10-1」已结束"
        );
    }

    #[test]
    fn failed_status_carries_the_readable_failure_message() {
        let detail = describe(&SessionError::Auth {
            reason: "credentials rejected".to_owned(),
        });
        assert_eq!(
            status_text("win10-1", &SessionStatus::Failed(detail.clone())),
            format!("「win10-1」连接失败：{}", detail.message)
        );
    }

    fn stats(rtt_us: Option<u32>, fps: u16, rx_bps: u64, tx_bps: u64) -> SessionStats {
        SessionStats {
            rtt_us,
            fps,
            rx_bps,
            tx_bps,
            setup: LinkSetup {
                quality: "高清",
                color_depth: 24,
                compression: true,
                graphics_pipeline: true,
                graphics_pipeline_active: true,
                hardware_decode_available: true,
                hardware_decode_note: "可用",
            },
            timings: rdp_wall_rdp::stats::StageTimings::default(),
        }
    }

    #[test]
    fn a_host_without_a_session_offers_to_connect() {
        assert_eq!(connect_label(None), Some("连接"));
    }

    #[test]
    fn a_finished_or_failed_session_offers_to_connect_again() {
        assert_eq!(
            connect_label(Some(&SessionStatus::Closed)),
            Some("重新连接")
        );
        let detail = describe(&SessionError::Protocol {
            reason: "connection reset".to_owned(),
        });
        assert_eq!(
            connect_label(Some(&SessionStatus::Failed(detail))),
            Some("重新连接")
        );
    }

    /// 会话还在跑的时候再点连接只是被引擎挡回来，按钮摆在那儿反而像是没连上。
    #[test]
    fn a_running_session_has_no_connect_button() {
        assert_eq!(connect_label(Some(&SessionStatus::Connecting)), None);
        assert_eq!(
            connect_label(Some(&SessionStatus::Connected {
                width: 1,
                height: 1
            })),
            None
        );
    }

    #[test]
    fn a_short_latency_keeps_one_decimal() {
        assert_eq!(format_latency(Some(2_400)), "2.4ms");
        assert_eq!(format_latency(Some(45_300)), "45ms");
    }

    /// 「0ms」看着像是本机，实际上只是内核还没建立样本。
    #[test]
    fn an_unmeasured_latency_shows_a_placeholder() {
        assert_eq!(format_latency(None), "--");
    }

    #[test]
    fn bandwidth_switches_unit_at_a_megabit() {
        // 记号与设置里的「Mbps」一致；小值退 Kbps / bps，不再用「Mb/s」这种两套写法混着来。
        assert_eq!(format_bitrate(437_500, BitrateUnit::Megabits), "3.5Mbps");
        assert_eq!(format_bitrate(2_000, BitrateUnit::Megabits), "16Kbps");
        assert_eq!(format_bitrate(100, BitrateUnit::Megabits), "800bps");
    }

    /// MB/s 档按字节计：和文件管理器里的传输速度对得上，不用再心算 ×8；
    /// 阶梯与 Mbps 档同构——不到 1 个整单位就退回小单位。
    #[test]
    fn megabyte_unit_divides_by_eight_and_keeps_the_same_ladder() {
        // 同一份流量：Mbps 档 3.5Mb/s（=437_500 B/s），MB/s 档还没到 1MB，退回 KB/s。
        assert_eq!(format_bitrate(437_600, BitrateUnit::Megabytes), "438KB/s");
        assert_eq!(format_bitrate(2_500_000, BitrateUnit::Megabytes), "2.5MB/s");
        assert_eq!(format_bitrate(2_000, BitrateUnit::Megabytes), "2KB/s");
        assert_eq!(format_bitrate(100, BitrateUnit::Megabytes), "100B/s");
    }

    #[test]
    fn unit_setting_falls_back_to_megabits() {
        assert_eq!(BitrateUnit::from_setting("Mbps"), BitrateUnit::Megabits);
        assert_eq!(BitrateUnit::from_setting("MB/s"), BitrateUnit::Megabytes);
        assert_eq!(BitrateUnit::from_setting("乱写的"), BitrateUnit::Megabits);
    }

    #[test]
    fn full_metrics_show_all_three_numbers() {
        assert_eq!(
            metrics_text(
                &stats(Some(12_400), 24, 300_000, 137_500),
                MetricsLevel::Full,
                BitrateUnit::Megabits
            ),
            "12ms · 24fps · 3.5Mbps"
        );
        assert_eq!(
            metrics_text(
                &stats(Some(12_400), 24, 300_000, 137_500),
                MetricsLevel::Full,
                BitrateUnit::Megabytes
            ),
            "12ms · 24fps · 438KB/s"
        );
    }

    #[test]
    fn compact_metrics_drop_the_bandwidth() {
        assert_eq!(
            metrics_text(
                &stats(Some(2_400), 30, 300_000, 0),
                MetricsLevel::Compact,
                BitrateUnit::Megabits
            ),
            "2.4ms · 30fps"
        );
    }

    #[test]
    fn hidden_metrics_are_not_drawn_at_all() {
        assert_eq!(
            metrics_text(
                &stats(Some(2_400), 30, 0, 0),
                MetricsLevel::Hidden,
                BitrateUnit::Megabits
            ),
            ""
        );
    }

    /// 屏幕上只有一个带宽数，它是两个方向之和；不拆开说，人会把 3.5Mb/s 全看成下行。
    #[test]
    fn the_tooltip_splits_the_two_directions() {
        assert_eq!(
            metrics_tooltip(
                &stats(None, 0, 375_000, 125_000),
                None,
                BitrateUnit::Megabits
            ),
            "下行 3.0Mbps · 上行 1.0Mbps · 画质 高清（24 位色）· 线路压缩已开启\n图形管线：已请求 · 远端已支持\n本机硬解：可用\n解码 -- · 硬解 本秒无帧 · 读回 -- · 发布 -- · 输入 -- · 上屏 -- · 总计 --"
        );
        assert_eq!(
            metrics_tooltip(
                &stats(None, 0, 375_000, 125_000),
                None,
                BitrateUnit::Megabytes
            ),
            "下行 375KB/s · 上行 125KB/s · 画质 高清（24 位色）· 线路压缩已开启\n图形管线：已请求 · 远端已支持\n本机硬解：可用\n解码 -- · 硬解 本秒无帧 · 读回 -- · 发布 -- · 输入 -- · 上屏 -- · 总计 --"
        );
    }

    /// 连接时谈定的画质、压缩与图形管线状态要能从悬停提示里看到：「自动」最后选了哪一档、
    /// 压缩与图形管线是不是被自动关掉了，别处没有地方看。
    #[test]
    fn the_tooltip_reports_the_negotiated_quality_and_compression() {
        let mut sample = stats(None, 0, 0, 0);
        sample.setup = LinkSetup {
            quality: "流畅",
            color_depth: 16,
            compression: false,
            graphics_pipeline: false,
            graphics_pipeline_active: false,
            hardware_decode_available: false,
            hardware_decode_note: "没有显卡解码器",
        };
        assert_eq!(
            metrics_tooltip(&sample, None, BitrateUnit::Megabits),
            "下行 0bps · 上行 0bps · 画质 流畅（16 位色）· 线路压缩已关闭\n图形管线：未启用\n本机硬解：不可用\n解码 -- · 硬解 不可用 · 读回 -- · 发布 -- · 输入 -- · 上屏 -- · 总计 --"
        );
    }

    /// 设置里的每一档画质都有对应的连接参数；「自动」原样交过去，由会话按往返延迟挑档位。
    #[test]
    fn every_quality_setting_maps_to_a_connection_choice() {
        assert_eq!(
            quality_of(PictureQuality::Smooth),
            QualityChoice::Fixed(QualityLevel::Smooth)
        );
        assert_eq!(
            quality_of(PictureQuality::High),
            QualityChoice::Fixed(QualityLevel::High)
        );
        assert_eq!(
            quality_of(PictureQuality::Ultra),
            QualityChoice::Fixed(QualityLevel::Ultra)
        );
        assert_eq!(
            quality_of(PictureQuality::Original),
            QualityChoice::Fixed(QualityLevel::Original)
        );
        assert_eq!(quality_of(PictureQuality::Auto), QualityChoice::Auto);
    }

    /// 设置里的每一档刷新率都换算成同一个数（Hz）；选了「自动」就是不设上限，这时「固定帧率」
    /// 没有对象。
    #[test]
    fn every_refresh_setting_becomes_a_cap_in_hertz() {
        for (rate, hertz) in [
            (RefreshRate::Hz30, 30),
            (RefreshRate::Hz60, 60),
            (RefreshRate::Hz144, 144),
            (RefreshRate::Hz240, 240),
            (RefreshRate::Hz360, 360),
        ] {
            assert_eq!(
                refresh_of(rate, false),
                Refresh::capped(hertz, false),
                "{hertz}Hz"
            );
            assert_eq!(
                refresh_of(rate, true),
                Refresh::capped(hertz, true),
                "{hertz}Hz 固定帧率"
            );
        }
        assert_eq!(refresh_of(RefreshRate::Auto, false), Refresh::Auto);
        assert_eq!(
            refresh_of(RefreshRate::Auto, true),
            Refresh::Auto,
            "没有上限时无从固定"
        );
    }

    /// 把 `region` 涂成一种颜色（红绿蓝三个分量相同，不透明）。
    fn paint(image: &mut [u8], width: u16, region: Region, value: u8) {
        let row = region.width() as usize * 4;
        for y in region.top..region.bottom {
            let at = y as usize * usize::from(width) * 4 + region.left as usize * 4;
            for pixel in image[at..at + row].chunks_exact_mut(4) {
                pixel[0] = value;
                pixel[1] = value;
                pixel[2] = value;
                pixel[3] = 0xFF;
            }
        }
    }

    /// 一幅纯色的画面。
    fn solid(width: u16, height: u16, value: u8) -> Vec<u8> {
        let mut image = vec![0u8; usize::from(width) * usize::from(height) * 4];
        paint(
            &mut image,
            width,
            Region::full(u32::from(width), u32::from(height)),
            value,
        );
        image
    }

    /// `region` 里的像素按行紧密排列抄出来——纹理收到的那一块应当长这样。
    fn crop(image: &[u8], width: u16, region: Region) -> Vec<u8> {
        let mut out = Vec::new();
        for y in region.top..region.bottom {
            let at = y as usize * usize::from(width) * 4 + region.left as usize * 4;
            out.extend_from_slice(&image[at..at + region.width() as usize * 4]);
        }
        out
    }

    /// 会话线程发一帧：记下变化区域、同步进缓冲、生成快照。
    fn send(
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

    /// 界面从槽里取走最新的一块快照。
    fn take(sink: &FrameSink) -> Arc<Upload> {
        sink.take().expect("槽里有快照")
    }

    /// 纹理管理器里积压的更新：每条是「整幅」（位置为 `None`）或「画面上某个位置起的一块」。
    fn pending_updates(
        ctx: &egui::Context,
        texture: &egui::TextureHandle,
    ) -> Vec<(Option<[usize; 2]>, egui::ColorImage)> {
        // 取出全部积压的更新，留下要看的这一张纹理的；其余显式清空——egui 要求更新被处理过
        // （或明确清掉）之后才能丢弃，直接丢会在调试版里报错。
        let mut pending = ctx.tex_manager().write().take_delta();
        let updates = pending
            .set
            .remove(&texture.id())
            .unwrap_or_default()
            .into_iter()
            .map(|delta| {
                let egui::ImageData::Color(image) = delta.image;
                (delta.pos, (*image).clone())
            })
            .collect();
        pending.clear();
        updates
    }

    /// 只把变化的那一块搬上纹理，位置和像素都要对得上。egui 的纹理管理不需要真的图形环境，
    /// 这里在离线状态下核对它收到的每一次更新。
    ///
    /// 远端画面拿不到，这块逻辑只能这样验证：会话侧的帧缓冲是真的，界面侧的上传函数也是真的，
    /// 中间只差显卡驱动那一步。
    #[test]
    fn only_what_changed_is_uploaded_to_the_texture() {
        let ctx = egui::Context::default();
        let (width, height) = (8u16, 6u16);
        let mut image = solid(width, height, 0x10);
        let mut buffer = FrameBuffer::new(width, height);
        let sink = FrameSink::new();
        let mut pictures = HashMap::new();
        let full = Region::full(u32::from(width), u32::from(height));

        // 第一帧：整幅上传成一张新纹理。
        let _ = send(&mut buffer, &sink, &image, full);
        let first = take(&sink);
        assert!(upload(&mut pictures, &ctx, "host", &first));
        let texture = pictures["host"].texture.clone();
        let updates = pending_updates(&ctx, &texture);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].0, None, "第一帧是整幅");
        assert_eq!(
            updates[0].1,
            egui::ColorImage::from_rgba_unmultiplied([8, 6], &image)
        );

        // 第二帧只变了一块：只上传那一块，位置就是它在画面上的位置。
        let patch = Region::new(2, 1, 5, 3);
        paint(&mut image, width, patch, 0x99);
        let _ = send(&mut buffer, &sink, &image, patch);
        let second = take(&sink);
        assert_eq!(second.region, patch);
        assert!(upload(&mut pictures, &ctx, "host", &second));
        assert_eq!(
            pending_updates(&ctx, &texture),
            vec![(
                Some([2, 1]),
                egui::ColorImage::from_rgba_unmultiplied([3, 2], &crop(&image, width, patch))
            )]
        );

        // 界面忙了一阵、跳过了两帧：两块变过的地方在会话侧并成一块，一起补上。
        let skipped_first = Region::new(0, 4, 2, 5);
        let skipped_second = Region::new(6, 0, 8, 1);
        paint(&mut image, width, skipped_first, 0x44);
        let _ = send(&mut buffer, &sink, &image, skipped_first);
        paint(&mut image, width, skipped_second, 0x55);
        let _ = send(&mut buffer, &sink, &image, skipped_second);
        let latest = take(&sink);
        let both = skipped_first.union(skipped_second);
        assert_eq!(latest.region, both, "界面跳过的两块要一起补上");
        assert!(upload(&mut pictures, &ctx, "host", &latest));
        assert_eq!(
            pending_updates(&ctx, &texture),
            vec![(
                Some([0, 0]),
                egui::ColorImage::from_rgba_unmultiplied([8, 5], &crop(&image, width, both))
            )]
        );

        // 同一帧再看一次：槽里已经没有新快照，纹理上也是这一帧，什么都不上传。
        assert!(sink.take().is_none(), "取走之后槽是空的");
        assert!(!upload(&mut pictures, &ctx, "host", &latest));
        assert!(pending_updates(&ctx, &texture).is_empty());

        // 远端改了分辨率：旧纹理的尺寸对不上，整幅换成一张新纹理。
        let (wide, tall) = (10u16, 4u16);
        let resized = solid(wide, tall, 0x77);
        let mut resized_buffer = FrameBuffer::new(wide, tall);
        let _ = send(
            &mut resized_buffer,
            &sink,
            &resized,
            Region::full(u32::from(wide), u32::from(tall)),
        );
        let frame = take(&sink);
        assert!(upload(&mut pictures, &ctx, "host", &frame));
        let new_texture = pictures["host"].texture.clone();
        assert_ne!(new_texture.id(), texture.id(), "换了一张新纹理");
        let updates = pending_updates(&ctx, &new_texture);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].0, None, "新纹理整幅上传");
        assert_eq!(updates[0].1.resolution(), [10, 4]);

        // 收尾：纹理句柄丢弃时还会登记一条「释放」，同样要清掉才能丢下纹理管理器。
        drop(pictures);
        drop(texture);
        drop(new_texture);
        ctx.tex_manager().write().take_delta().clear();
    }

    /// 重新激活会换一代帧缓冲、帧号从头数：界面必须整幅重建，而不是因为「帧号比记的小」
    /// 就把新画面当成旧画面丢掉（真机上表现为画面冻住）。
    #[test]
    fn a_new_epoch_rebuilds_the_texture_even_at_the_same_resolution() {
        let ctx = egui::Context::default();
        let (width, height) = (6u16, 4u16);
        let sink = FrameSink::new();
        let mut pictures = HashMap::new();
        let full = Region::full(u32::from(width), u32::from(height));

        let mut first_buffer = FrameBuffer::new(width, height);
        let image_a = solid(width, height, 0x21);
        let _ = send(&mut first_buffer, &sink, &image_a, full);
        let first = take(&sink);
        assert!(upload(&mut pictures, &ctx, "host", &first));
        let texture = pictures["host"].texture.clone();

        // 模拟重新激活：新的帧缓冲，代际不同、帧号从 1 起，尺寸一样。
        let mut second_buffer = FrameBuffer::new(width, height);
        let image_b = solid(width, height, 0x42);
        let _ = send(&mut second_buffer, &sink, &image_b, full);
        let second = take(&sink);
        assert!(
            upload(&mut pictures, &ctx, "host", &second),
            "换代必须更新纹理"
        );

        let new_texture = pictures["host"].texture.clone();
        assert_ne!(new_texture.id(), texture.id(), "换代要换一张新纹理");
        let updates = pending_updates(&ctx, &new_texture);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].0, None, "换代是整幅上传");
        assert_eq!(
            updates[0].1,
            egui::ColorImage::from_rgba_unmultiplied([6, 4], &image_b)
        );

        drop(pictures);
        drop(texture);
        drop(new_texture);
        ctx.tex_manager().write().take_delta().clear();
    }

    #[test]
    fn the_tooltip_reports_every_stage_when_all_are_measured() {
        let mut stats = stats(Some(1_200), 30, 375_000, 125_000);
        stats.timings.decode = Timing {
            avg_us: 800,
            max_us: 1_200,
        };
        stats.timings.publish = Timing {
            avg_us: 200,
            max_us: 300,
        };
        stats.timings.input = Timing {
            avg_us: 1_500,
            max_us: 2_000,
        };
        let text = metrics_tooltip(
            &stats,
            Some(Timing {
                avg_us: 400,
                max_us: 600,
            }),
            BitrateUnit::Megabits,
        );
        assert!(text.contains("解码 0.8ms"), "{text}");
        assert!(text.contains("硬解 本秒无帧"), "{text}");
        assert!(text.contains("发布 0.2ms"), "{text}");
        assert!(text.contains("输入 1.5ms"), "{text}");
        assert!(text.contains("上屏 0.4ms"), "{text}");
    }

    #[test]
    fn a_stage_without_samples_shows_a_placeholder() {
        let stats = stats(Some(1_200), 30, 375_000, 125_000);
        let text = metrics_tooltip(&stats, None, BitrateUnit::Megabits);
        assert!(text.contains("解码 --"), "{text}");
        assert!(text.contains("上屏 --"), "{text}");
    }

    /// 「请求了图形管线」不等于「本机硬解能用」也不等于「远端同意」——三件事分开写。
    #[test]
    fn graphics_pipeline_hint_names_local_and_remote_support() {
        let mut stats = stats(Some(1_200), 30, 375_000, 125_000);
        stats.setup.hardware_decode_available = false;
        stats.setup.hardware_decode_note = "没有显卡解码器";
        stats.setup.graphics_pipeline_active = false;
        let text = metrics_tooltip(&stats, None, BitrateUnit::Megabits);
        assert!(
            text.contains("图形管线：已请求 · 远端未确认") && text.contains("本机硬解：不可用"),
            "{text}"
        );

        stats.setup.hardware_decode_available = true;
        stats.setup.hardware_decode_note = "可用";
        stats.setup.graphics_pipeline_active = true;
        let text = metrics_tooltip(&stats, None, BitrateUnit::Megabits);
        assert!(
            text.contains("图形管线：已请求 · 远端已支持") && text.contains("本机硬解：可用"),
            "{text}"
        );
    }

    /// 硬解这一格：`--` 太容易读成「不支持」，三种状态要说清楚。
    #[test]
    fn hardware_timing_distinguishes_unavailable_no_frames_and_measured() {
        let mut stats = stats(Some(1_200), 30, 375_000, 125_000);
        stats.setup.hardware_decode_available = false;
        stats.timings.hardware_decode = Timing::default();
        assert!(metrics_tooltip(&stats, None, BitrateUnit::Megabits).contains("硬解 不可用"));

        stats.setup.hardware_decode_available = true;
        assert!(metrics_tooltip(&stats, None, BitrateUnit::Megabits).contains("硬解 本秒无帧"));

        stats.timings.hardware_decode = Timing {
            avg_us: 1_300,
            max_us: 1_500,
        };
        let text = metrics_tooltip(&stats, None, BitrateUnit::Megabits);
        assert!(text.contains("硬解 1.3ms"), "{text}");
        assert!(!text.contains("本秒无帧"), "{text}");
    }

    /// 放大视图标题旁的字段：固定顺序、每项单行，逐列渲染做对齐。
    #[test]
    fn metrics_fields_follow_the_title_order() {
        let mut stats = stats(Some(1_200), 30, 375_000, 125_000);
        stats.setup.quality = "原画";
        stats.setup.color_depth = 32;
        stats.setup.hardware_decode_available = false;
        stats.setup.hardware_decode_note = "没有显卡解码器";
        stats.timings.hardware_decode = Timing::default();
        let fields = metrics_fields(&stats, None, BitrateUnit::Megabits);
        assert_eq!(fields.len(), 9);
        assert!(fields[0].starts_with("下行 "), "{:?}", fields[0]);
        assert!(fields[1].starts_with("上行 "), "{:?}", fields[1]);
        assert!(fields[2].starts_with("解码 "), "{:?}", fields[2]);
        assert_eq!(fields[3], "硬解 不可用");
        assert!(fields[4].starts_with("读回 "), "{:?}", fields[4]);
        assert!(fields[5].starts_with("发布 "), "{:?}", fields[5]);
        assert!(fields[6].starts_with("输入 "), "{:?}", fields[6]);
        assert!(fields[7].starts_with("上屏 "), "{:?}", fields[7]);
        assert!(fields[8].starts_with("总计 "), "{:?}", fields[8]);
        assert!(
            !fields
                .iter()
                .any(|f| f.contains("画质") || f.contains("压缩")),
            "画质与线路压缩已不在标题行：{fields:?}"
        );
        for field in &fields {
            assert!(!field.contains('\n'), "字段要单行：{field}");
        }
    }

    /// 上传耗时是整微秒截断的，一次真的上传完全可能量出 0：`Some` 里装着的是量到的数，
    /// 只有 `None` 才是「这一路还没有上传过」。两者都写成占位符，真实的上传就会把上一帧的数冲掉。
    #[test]
    fn an_upload_faster_than_a_microsecond_is_still_a_measurement() {
        let stats = stats(Some(1_200), 30, 375_000, 125_000);
        let text = metrics_tooltip(&stats, Some(Timing::default()), BitrateUnit::Megabits);
        assert!(text.contains("上屏 0.0ms"), "{text}");
        assert!(!text.contains("上屏 --"), "{text}");
        // 会话线程那三段没有 `Option` 包着，0 仍然只表示「这一秒没有帧」。
        assert!(text.contains("解码 --"), "{text}");
    }

    /// 画面静止的那几帧没有新快照：上屏耗时要保持上一次的值，不能被这一帧冲掉。
    #[test]
    fn a_frame_without_a_new_snapshot_keeps_the_last_upload_timing() {
        let ctx = egui::Context::default();
        let mut live = Live::new(&ctx);
        let sink = FrameSink::new();
        live.receivers.insert("host".to_owned(), sink.subscribe());

        // 画面取大一些：一次整幅上传要真的花掉几微秒，断言「有样本」才不会撞上时钟精度。
        let (width, height) = (256u16, 256u16);
        let mut buffer = FrameBuffer::new(width, height);
        let image = solid(width, height, 0x10);
        let _ = send(
            &mut buffer,
            &sink,
            &image,
            Region::full(u32::from(width), u32::from(height)),
        );

        live.pump(&ctx);
        let uploaded = live
            .upload_timing("host")
            .expect("这一帧真的上传了，应当记下耗时");
        assert!(uploaded.max_us > 0, "上屏耗时应当有样本：{uploaded:?}");

        // 槽里已经没有新快照：这一帧不能再往「最近一帧」里写空值。
        live.pump(&ctx);
        assert_eq!(
            live.upload_timing("host"),
            Some(uploaded),
            "没有新画面的帧要保留上一次的上屏耗时"
        );

        drop(live);
        ctx.tex_manager().write().take_delta().clear();
    }

    /// 只有真的上传了才记：换代或换尺寸却只拿到一小块时这一帧不画，也就不该留下一个空的「上屏」。
    #[test]
    fn a_frame_that_uploads_nothing_records_no_timing() {
        let ctx = egui::Context::default();
        let mut live = Live::new(&ctx);
        let sink = FrameSink::new();
        live.receivers.insert("host".to_owned(), sink.subscribe());

        let (width, height) = (16u16, 12u16);
        let mut buffer = FrameBuffer::new(width, height);
        let mut image = solid(width, height, 0x20);
        // 先把整幅同步进缓冲并取走（不让它和下一块并成整幅），再只发一小块。
        let full = Region::full(u32::from(width), u32::from(height));
        let _ = send(&mut buffer, &sink, &image, full);
        assert!(take(&sink).is_full(), "第一帧是整幅");
        let patch = Region::new(1, 1, 4, 4);
        paint(&mut image, width, patch, 0x99);
        let _ = send(&mut buffer, &sink, &image, patch);

        // 界面上还没有纹理，只拿到一小块不能画：这一帧要请会话线程补整幅，不上传。
        live.pump(&ctx);
        assert_eq!(
            live.upload_timing("host"),
            None,
            "没有上传的帧不该记上屏耗时"
        );

        drop(live);
        ctx.tex_manager().write().take_delta().clear();
    }

    /// 纹理上已经是这一帧时 `upload(...)` 返回 `false`：这一帧没有真的上传，既不该记耗时，
    /// 更不该把上一帧保留的值冲掉。
    #[test]
    fn a_frame_the_texture_already_has_records_no_timing() {
        let ctx = egui::Context::default();
        let mut live = Live::new(&ctx);
        let sink = FrameSink::new();
        live.receivers.insert("host".to_owned(), sink.subscribe());

        // 画面取大一些：一次整幅上传要真的花掉几微秒，保留的值才和「不上传的那一帧」量得出来的东西分得开。
        let (width, height) = (256u16, 256u16);
        let mut buffer = FrameBuffer::new(width, height);
        let image = solid(width, height, 0x10);
        let full = Region::full(u32::from(width), u32::from(height));
        let _ = send(&mut buffer, &sink, &image, full);

        live.pump(&ctx);
        let uploaded = live
            .upload_timing("host")
            .expect("这一帧真的上传了，应当记下耗时");
        assert!(uploaded.max_us > 0, "上屏耗时应当有样本：{uploaded:?}");

        // 会话线程把同一幅画面（代际与帧号都没变）又发了一遍：界面上纹理已经是这一帧，不上传。
        let _ = sink.publish(buffer.picture(), full);
        live.pump(&ctx);
        assert_eq!(
            live.upload_timing("host"),
            Some(uploaded),
            "没有真的上传的帧不能冲掉上一次的上屏耗时"
        );

        drop(live);
        ctx.tex_manager().write().take_delta().clear();
    }

    /// 一帧真的上传了就要留下样本，提示里不能是占位符——哪怕这次上传快到量出来是 0。
    #[test]
    fn a_real_upload_always_leaves_a_sample() {
        let ctx = egui::Context::default();
        let mut live = Live::new(&ctx);
        let sink = FrameSink::new();
        live.receivers.insert("host".to_owned(), sink.subscribe());

        // 画面取到最小：整幅上传几乎不花时间，量到的耗时很可能被整微秒截成 0。
        let (width, height) = (2u16, 2u16);
        let mut buffer = FrameBuffer::new(width, height);
        let image = solid(width, height, 0x30);
        let _ = send(
            &mut buffer,
            &sink,
            &image,
            Region::full(u32::from(width), u32::from(height)),
        );

        live.pump(&ctx);
        let timing = live.upload_timing("host").expect("真的上传了就要留下样本");
        let text = metrics_tooltip(
            &stats(Some(1_200), 30, 375_000, 125_000),
            Some(timing),
            BitrateUnit::Megabits,
        );
        assert!(!text.contains("上屏 --"), "{text}");

        drop(live);
        ctx.tex_manager().write().take_delta().clear();
    }
}
