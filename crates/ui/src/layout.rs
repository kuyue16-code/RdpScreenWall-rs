const MIN_TILE_WIDTH: f32 = 26.0;
const MIN_READABLE_WIDTH: f32 = 160.0;

use std::time::Duration;

/// 尺寸要连续保持这么久才发请求：拖动窗口边框期间每帧都是新尺寸，而每一次请求都要付一次重新激活。
pub const RESIZE_QUIET_PERIOD: Duration = Duration::from_millis(300);

/// 等回音的上限。目标机不支持动态分辨率时不会有任何回应，不能让界面从此不再请求。
pub const RESIZE_REPLY_TIMEOUT: Duration = Duration::from_secs(3);

/// 变化超过上次请求尺寸的 5%（且不少于 32 像素）才值得重新激活一次。
const RESIZE_TOLERANCE_PERCENT: u32 = 5;
const RESIZE_TOLERANCE_FLOOR: u32 = 32;

/// 标题栏那行指标画到什么程度。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricsLevel {
    /// 延迟 + 帧率 + 带宽。
    Full,
    /// 砍掉带宽，只留延迟和帧率。
    Compact,
    /// 整行不画，标题栏退回只显示尺寸。
    Hidden,
}

/// 完整三个指标要占的右侧宽度（px）。
const FULL_METRICS_WIDTH: f32 = 150.0;
/// 窄格子只放两个指标时的宽度（px）。
const COMPACT_METRICS_WIDTH: f32 = 96.0;
/// 标题栏右侧原本只有尺寸那一串，隐藏指标时按它留位。
const NO_METRICS_WIDTH: f32 = 64.0;

/// 格子至少这么宽才画得下三个指标（再窄就要吃掉主机名那半边）。
///
/// 按默认窗口宽度算：4 列约 298px、5 列约 238px、7 列不到 190px，所以这组阈值是「4 列看全、
/// 5–6 列看延迟和帧率、更挤就什么都不显示」，而不是随手挑的两个数。
const FULL_METRICS_MIN_TILE: f32 = 280.0;
/// 格子至少这么宽还值得画两个指标。
const COMPACT_METRICS_MIN_TILE: f32 = 190.0;

/// 现在放得下几个指标。格子宽度是按列数从窗口宽度算出来的，列数一开大格子就很窄。
pub fn metrics_level(tile_width: f32) -> MetricsLevel {
    if !tile_width.is_finite() {
        return MetricsLevel::Hidden;
    }
    if tile_width >= FULL_METRICS_MIN_TILE {
        MetricsLevel::Full
    } else if tile_width >= COMPACT_METRICS_MIN_TILE {
        MetricsLevel::Compact
    } else {
        MetricsLevel::Hidden
    }
}

/// 指标那一块要在标题栏右侧占多宽。
pub fn metrics_block_width(level: MetricsLevel) -> f32 {
    match level {
        MetricsLevel::Full => FULL_METRICS_WIDTH,
        MetricsLevel::Compact => COMPACT_METRICS_WIDTH,
        MetricsLevel::Hidden => NO_METRICS_WIDTH,
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TileLayout {
    pub columns: u32,
    pub tile_width: f32,
    pub tile_height: f32,
    pub body_height: f32,
}

fn ratio(aspect_ratio: &str) -> f32 {
    if aspect_ratio == "4:3" {
        4.0 / 3.0
    } else {
        16.0 / 9.0
    }
}

pub fn compute_tile_layout(
    available_width: f32,
    available_height: f32,
    columns: u32,
    aspect_ratio: &str,
    tile_count: usize,
    gap: f32,
    header_height: f32,
) -> TileLayout {
    let columns = columns.clamp(1, 20);
    let ratio = ratio(aspect_ratio);
    let mut tile_width =
        ((available_width - columns as f32 * gap) / columns as f32).max(MIN_TILE_WIDTH);
    let mut body_height = (tile_width - 2.0) / ratio;

    let rows = (tile_count.max(1) as f32 / columns as f32).ceil();
    let needed_height = rows * (body_height + header_height + 1.0 + gap);
    if needed_height > available_height {
        let per_row = (available_height / rows - gap - header_height - 1.0).max(1.0);
        let width_from_height = per_row * ratio + 2.0;
        tile_width = width_from_height
            .min(tile_width)
            .max(MIN_READABLE_WIDTH.min(tile_width));
        body_height = (tile_width - 2.0) / ratio;
    }

    TileLayout {
        columns,
        tile_width,
        tile_height: body_height + header_height + 1.0,
        body_height,
    }
}

/// 画面按比例完整放进区域时的矩形（相对区域左上角，居中留边）。
///
/// 区域或画面量不出尺寸（0 / NaN）时返回零矩形：宁可什么都不画，也不能让 NaN 传进绘制坐标。
pub fn fit_rect(
    frame_width: u32,
    frame_height: u32,
    area_width: f32,
    area_height: f32,
) -> (f32, f32, f32, f32) {
    if frame_width == 0
        || frame_height == 0
        || !area_width.is_finite()
        || !area_height.is_finite()
        || area_width <= 0.0
        || area_height <= 0.0
    {
        return (0.0, 0.0, 0.0, 0.0);
    }
    let scale = (area_width / frame_width as f32).min(area_height / frame_height as f32);
    let width = frame_width as f32 * scale;
    let height = frame_height as f32 * scale;
    (
        (area_width - width) / 2.0,
        (area_height - height) / 2.0,
        width,
        height,
    )
}

/// 「动态分辨率」模式下要让远端改成的尺寸；其它显示模式一律不改。
///
/// 「只有放大查看时才改远端分辨率」这条规则由调用位置保证：屏幕墙里格子很小，让每台远端都缩到
/// 格子尺寸会把画面糊成一团。
pub fn resize_target(
    mode: rdp_wall_core::model::DisplayMode,
    area_width: f32,
    area_height: f32,
) -> Option<(u32, u32)> {
    use rdp_wall_core::model::DisplayMode;
    if mode != DisplayMode::Dynamic {
        return None;
    }
    if !area_width.is_finite() || !area_height.is_finite() || area_width < 1.0 || area_height < 1.0
    {
        return None;
    }
    Some((area_width.floor() as u32, area_height.floor() as u32))
}

/// 这个候选尺寸值不值得现在发一次动态分辨率请求。
///
/// 改远端分辨率走的是 Deactivate All → 重新激活，实测每次约 350ms 收不到任何画面；拖动窗口边框
/// 时每帧都会量出一个新尺寸，不加节流就是一场连续冻结。三个条件缺一不可：尺寸已经停下来、与上次
/// 请求的差值超过容差、而且没有请求在等回音。
pub fn should_request_resize(
    mode: rdp_wall_core::model::DisplayMode,
    candidate: (u32, u32),
    stable_for: Duration,
    last_sent: Option<(u32, u32)>,
    waiting_for: Option<Duration>,
) -> bool {
    use rdp_wall_core::model::DisplayMode;
    if mode != DisplayMode::Dynamic {
        return false;
    }
    if last_sent == Some(candidate) {
        return false;
    }
    if let Some(previous) = last_sent {
        if within_tolerance(previous, candidate) {
            return false;
        }
    }
    if waiting_for.is_some_and(|waited| waited < RESIZE_REPLY_TIMEOUT) {
        return false;
    }
    stable_for >= RESIZE_QUIET_PERIOD
}

/// 差值是否小到可以直接把现有画面缩放过去。
fn within_tolerance(previous: (u32, u32), candidate: (u32, u32)) -> bool {
    let (width, height) = (
        previous.0.abs_diff(candidate.0),
        previous.1.abs_diff(candidate.1),
    );
    let width_limit = (previous.0 * RESIZE_TOLERANCE_PERCENT / 100).max(RESIZE_TOLERANCE_FLOOR);
    let height_limit = (previous.1 * RESIZE_TOLERANCE_PERCENT / 100).max(RESIZE_TOLERANCE_FLOOR);
    width <= width_limit && height <= height_limit
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdp_wall_core::model::DisplayMode;

    #[test]
    fn fit_rect_keeps_aspect_and_centers() {
        let (x, y, width, height) = fit_rect(1920, 1080, 800.0, 800.0);
        assert_eq!((x, y, width, height), (0.0, 175.0, 800.0, 450.0));
    }

    #[test]
    fn fit_rect_centers_a_portrait_frame() {
        let (x, y, width, height) = fit_rect(1080, 1920, 800.0, 800.0);
        assert_eq!((x, y, width, height), (175.0, 0.0, 450.0, 800.0));
    }

    #[test]
    fn fit_rect_never_divides_by_zero() {
        assert_eq!(fit_rect(1920, 1080, 0.0, 500.0), (0.0, 0.0, 0.0, 0.0));
        assert_eq!(fit_rect(0, 1080, 800.0, 500.0), (0.0, 0.0, 0.0, 0.0));
    }

    #[test]
    fn dynamic_mode_requests_the_picture_area_size() {
        assert_eq!(
            resize_target(DisplayMode::Dynamic, 1024.6, 700.2),
            Some((1024, 700))
        );
    }

    #[test]
    fn fit_and_scroll_modes_never_change_the_remote_size() {
        assert_eq!(resize_target(DisplayMode::Fit, 1024.0, 700.0), None);
        assert_eq!(resize_target(DisplayMode::Scroll, 1024.0, 700.0), None);
    }

    #[test]
    fn a_region_that_cannot_be_measured_is_not_a_resize_request() {
        assert_eq!(resize_target(DisplayMode::Dynamic, 0.0, 700.0), None);
        assert_eq!(resize_target(DisplayMode::Dynamic, f32::NAN, 700.0), None);
    }

    #[test]
    fn tiles_fit_columns_and_keep_aspect() {
        let layout = compute_tile_layout(1200.0, 800.0, 4, "16:9", 8, 12.0, 40.0);
        assert_eq!(layout.columns, 4);
        assert!(layout.tile_width > 0.0);
        assert!((layout.body_height - (layout.tile_width - 2.0) / (16.0 / 9.0)).abs() < 1.0);
    }

    #[test]
    fn width_is_shrunk_when_rows_overflow_height() {
        let narrow = compute_tile_layout(1200.0, 800.0, 4, "16:9", 8, 12.0, 40.0);
        let cramped = compute_tile_layout(1200.0, 300.0, 4, "16:9", 8, 12.0, 40.0);
        assert!(cramped.tile_width <= narrow.tile_width);
    }

    #[test]
    fn columns_are_clamped_to_1_and_20() {
        assert_eq!(
            compute_tile_layout(1200.0, 800.0, 0, "16:9", 4, 12.0, 40.0).columns,
            1
        );
        assert_eq!(
            compute_tile_layout(1200.0, 800.0, 99, "16:9", 4, 12.0, 40.0).columns,
            20
        );
    }

    #[test]
    fn four_three_ratio_is_supported() {
        let layout = compute_tile_layout(1200.0, 800.0, 2, "4:3", 2, 12.0, 40.0);
        assert!((layout.body_height - (layout.tile_width - 2.0) / (4.0 / 3.0)).abs() < 1.0);
    }

    fn stable(secs: u64, millis: u64) -> Duration {
        Duration::new(secs, millis as u32 * 1_000_000)
    }

    /// 拖动窗口边框时每帧都会量到一个新尺寸，而每次改远端分辨率都要付一次重新激活（实测约
    /// 350ms 没有画面）。所以尺寸还在变的时候一个都不发，等它停下来。
    #[test]
    fn a_resize_waits_until_the_area_stops_changing() {
        assert!(
            !should_request_resize(DisplayMode::Dynamic, (1200, 800), stable(0, 50), None, None),
            "尺寸才稳定 50ms，远端还在上一次重新激活里，不能发"
        );
        assert!(should_request_resize(
            DisplayMode::Dynamic,
            (1200, 800),
            stable(0, 400),
            None,
            None
        ));
    }

    #[test]
    fn the_same_size_is_never_requested_twice() {
        assert!(!should_request_resize(
            DisplayMode::Dynamic,
            (1200, 800),
            stable(9, 0),
            Some((1200, 800)),
            None
        ));
    }

    /// 重新激活很贵，差几个像素换来 1:1 完全不值得：画面本来就是按比例绘制的。
    #[test]
    fn a_small_difference_is_not_worth_a_reactivation() {
        assert!(!should_request_resize(
            DisplayMode::Dynamic,
            (1210, 806),
            stable(9, 0),
            Some((1200, 800)),
            None
        ));
    }

    #[test]
    fn a_large_difference_is_worth_the_reactivation() {
        assert!(should_request_resize(
            DisplayMode::Dynamic,
            (1000, 700),
            stable(9, 0),
            Some((1200, 800)),
            None
        ));
    }

    /// 上一个请求还没落地就再发一次，服务端要连着做两次重新激活，画面会连续冻住。
    #[test]
    fn a_request_in_flight_blocks_the_next_one() {
        assert!(!should_request_resize(
            DisplayMode::Dynamic,
            (1000, 700),
            stable(9, 0),
            Some((1200, 800)),
            Some(stable(0, 100))
        ));
    }

    /// 目标机不支持动态分辨率时不会有任何回音，不能因此永远不再请求。
    #[test]
    fn a_stuck_request_does_not_block_forever() {
        assert!(should_request_resize(
            DisplayMode::Dynamic,
            (1000, 700),
            stable(9, 0),
            Some((1200, 800)),
            Some(stable(4, 0))
        ));
    }

    #[test]
    fn only_the_dynamic_mode_asks_for_a_new_remote_size() {
        assert!(!should_request_resize(
            DisplayMode::Fit,
            (1000, 700),
            stable(9, 0),
            None,
            None
        ));
        assert!(!should_request_resize(
            DisplayMode::Scroll,
            (1000, 700),
            stable(9, 0),
            None,
            None
        ));
    }

    /// 列数开到 6 以上格子就只有 200px 出头，三个指标挤不下，先砍带宽。
    #[test]
    fn a_narrow_tile_drops_the_bandwidth_first() {
        assert_eq!(metrics_level(520.0), MetricsLevel::Full);
        assert_eq!(metrics_level(240.0), MetricsLevel::Compact);
        assert_eq!(metrics_level(120.0), MetricsLevel::Hidden);
    }

    #[test]
    fn an_unmeasurable_tile_width_shows_no_metrics() {
        assert_eq!(metrics_level(f32::NAN), MetricsLevel::Hidden);
        assert_eq!(metrics_level(0.0), MetricsLevel::Hidden);
    }

    /// 指标隐藏时右侧要退回原来的宽度，不然标题栏白白空出一截。
    #[test]
    fn the_header_reserves_room_for_whatever_it_shows() {
        assert!(
            metrics_block_width(MetricsLevel::Full) > metrics_block_width(MetricsLevel::Compact)
        );
        assert!(
            metrics_block_width(MetricsLevel::Compact) > metrics_block_width(MetricsLevel::Hidden)
        );
    }
}
