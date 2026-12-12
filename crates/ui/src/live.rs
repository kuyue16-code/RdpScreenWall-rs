//! 会话画面与状态的桥：把引擎的帧、状态搬到 egui 的纹理与状态栏文案。
//!
//! 引擎那边是「一台主机一条线程 + watch 帧通道」，egui 这边是「每帧重建界面」，节奏完全不同。
//! 这里每帧做三件事：把积压的状态变化取干、把比上次新的那一帧换成纹理、在确实有新画面时主动唤醒
//! 重绘——不然使用者不动窗口就不会重绘，画面会停在旧帧上。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use eframe::egui;
use rdp_wall_core::model::RdpProfile;
use rdp_wall_rdp::StatusReceiver;
use rdp_wall_rdp::command::SessionCommand;
use rdp_wall_rdp::engine::{Engine, FrameReceiver, StatsReceiver};
use rdp_wall_rdp::frame::Frame;
use rdp_wall_rdp::manager::{ConnectError, DisconnectOutcome};
use rdp_wall_rdp::session::{SessionParams, SessionStatus, StatusUpdate};
use rdp_wall_rdp::stats::SessionStats;

use crate::layout::MetricsLevel;

/// 指标一秒一跳，界面要按同样的节奏醒过来一次。
const STATS_REPAINT_AFTER: Duration = Duration::from_millis(1_100);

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

/// 悬停时把上下行拆开：屏幕上那一个带宽是两者之和，不说明容易被看成只有下行。
pub fn metrics_tooltip(stats: &SessionStats, unit: BitrateUnit) -> String {
    format!(
        "下行 {} · 上行 {}",
        format_bitrate(stats.rx_bps, unit),
        format_bitrate(stats.tx_bps, unit)
    )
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
/// 尺寸变了必须重建纹理：`TextureHandle::set` 只能原地换同尺寸的内容，而动态分辨率会改尺寸。
struct Picture {
    seq: u64,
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
}

impl Live {
    pub fn new() -> Self {
        let engine = Engine::new();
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
        }
    }

    /// 发起连接。同一台主机重复请求由引擎挡下，界面把原因显示出来。
    pub fn connect(
        &mut self,
        profile: &RdpProfile,
        accept_invalid_certificate: bool,
    ) -> Result<(), ConnectError> {
        let params = SessionParams {
            host_id: profile.id.clone(),
            host: profile.host.clone(),
            port: profile.port as u16,
            username: profile.username.clone(),
            password: profile.password.clone(),
            width: profile.desktop_width as u16,
            height: profile.desktop_height as u16,
            accept_invalid_certificate,
        };
        // 帧通道按主机复用，重连后拿到的还是同一条，这里只是确保本端订阅过。
        let receiver = self.engine.frames(&profile.id);
        self.receivers.entry(profile.id.clone()).or_insert(receiver);
        self.resizes.remove(&profile.id);
        self.stats_of.remove(&profile.id);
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
            if !receiver.has_changed().unwrap_or(false) {
                continue;
            }
            let borrowed = receiver.borrow_and_update();
            let Some(frame) = borrowed.as_ref() else {
                continue;
            };
            if upload(&mut self.pictures, ctx, host_id, frame) {
                painted = true;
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

/// 把一帧搬到纹理上，返回画面是否真的更新了。
fn upload(
    pictures: &mut HashMap<String, Picture>,
    ctx: &egui::Context,
    host_id: &str,
    frame: &Arc<Frame>,
) -> bool {
    let resolution = [usize::from(frame.width), usize::from(frame.height)];
    match pictures.get_mut(host_id) {
        Some(picture) if picture.seq == frame.seq => false,
        Some(picture) if picture.texture.resolution() == resolution => {
            picture.seq = frame.seq;
            picture
                .texture
                .set(color_image(frame), egui::TextureOptions::LINEAR);
            true
        }
        _ => {
            let texture = ctx.load_texture(
                format!("rdp-{host_id}"),
                color_image(frame),
                egui::TextureOptions::LINEAR,
            );
            pictures.insert(
                host_id.to_owned(),
                Picture {
                    seq: frame.seq,
                    texture,
                },
            );
            true
        }
    }
}

fn color_image(frame: &Frame) -> egui::ColorImage {
    // 远程画面是不透明的 RGBA32，按「未预乘」解释即可。
    egui::ColorImage::from_rgba_unmultiplied(
        [usize::from(frame.width), usize::from(frame.height)],
        &frame.pixels,
    )
}

#[cfg(test)]
mod tests {
    use super::status_dot_color;
    use super::status_text;
    use super::{
        BitrateUnit, connect_label, format_bitrate, format_latency, metrics_text, metrics_tooltip,
    };
    use crate::layout::MetricsLevel;
    use crate::theme;
    use rdp_wall_rdp::SessionStatus;
    use rdp_wall_rdp::error::{SessionError, describe};
    use rdp_wall_rdp::stats::SessionStats;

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
            metrics_tooltip(&stats(None, 0, 375_000, 125_000), BitrateUnit::Megabits),
            "下行 3.0Mbps · 上行 1.0Mbps"
        );
        assert_eq!(
            metrics_tooltip(&stats(None, 0, 375_000, 125_000), BitrateUnit::Megabytes),
            "下行 375KB/s · 上行 125KB/s"
        );
    }
}
