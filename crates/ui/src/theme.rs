use egui::{Color32, CornerRadius, Stroke, Visuals};

pub const BG: Color32 = Color32::from_rgb(8, 13, 19);
pub const SIDEBAR: Color32 = Color32::from_rgb(13, 19, 27);
pub const SURFACE: Color32 = Color32::from_rgb(18, 25, 34);
pub const SURFACE_2: Color32 = Color32::from_rgb(26, 35, 47);
pub const BORDER: Color32 = Color32::from_rgb(52, 66, 82);
pub const BORDER_SOFT: Color32 = Color32::from_rgb(34, 45, 58);
pub const TEXT: Color32 = Color32::from_rgb(226, 232, 240);
pub const TEXT_DIM: Color32 = Color32::from_rgb(148, 163, 184);
pub const TEXT_FAINT: Color32 = Color32::from_rgb(100, 116, 139);
pub const ACCENT: Color32 = Color32::from_rgb(56, 189, 248);
// 会话状态点：连接中用琥珀，已连接用绿。
pub const SUCCESS: Color32 = Color32::from_rgb(52, 211, 153);
pub const WARNING: Color32 = Color32::from_rgb(251, 191, 36);
pub const DANGER: Color32 = Color32::from_rgb(248, 113, 113);

/// 对话框里的小节标题（设置窗口与添加 / 编辑主机共用同一套层级感）。
pub fn section(ui: &mut egui::Ui, title: &str) {
    ui.label(egui::RichText::new(title).strong().color(TEXT));
}

pub fn apply_theme(ctx: &egui::Context) {
    let mut visuals = Visuals::dark();
    visuals.panel_fill = BG;
    visuals.window_fill = SURFACE;
    visuals.extreme_bg_color = BG;
    visuals.widgets.inactive.bg_fill = SURFACE_2;
    visuals.widgets.hovered.bg_fill = SURFACE_2;
    visuals.widgets.active.bg_fill = SURFACE_2;
    visuals.widgets.inactive.weak_bg_fill = SURFACE;
    visuals.widgets.inactive.corner_radius = CornerRadius::same(6);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(6);
    visuals.widgets.active.corner_radius = CornerRadius::same(6);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_SOFT);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, BORDER);
    visuals.selection.bg_fill = ACCENT.gamma_multiply(0.25);
    // egui 0.38 的 `set_visuals` 只改写「当前生效的那一套」样式，而默认主题偏好是
    // `ThemePreference::System`：应用创建时系统主题尚未上报，这里会写进深色样式，
    // 第一帧拿到系统（浅色）主题后就会整体退回未改写的浅色样式，界面变白。
    // 因此深浅两套样式都写入，保证无论系统是深色还是浅色，界面都是这套暗色主题。
    // 不调用 `set_theme`：那会让 eframe 把原生标题栏也同步成深色，在本机会出现
    // 「浅色标题栏 + 白色标题文字」，标题反而看不清。
    ctx.set_visuals_of(egui::Theme::Dark, visuals.clone());
    ctx.set_visuals_of(egui::Theme::Light, visuals);
}
