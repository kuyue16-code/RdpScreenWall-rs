use std::path::{Path, PathBuf};
use std::sync::Arc;

use egui::{
    Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Stroke, TextStyle,
    Visuals,
};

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

/// 真加粗字族的名字（`FontFamily::Name` 的键，由 [`apply_fonts`] 注册）。
///
/// egui 的 `.strong()` 只是把文字颜色调亮，**不会**换字重；中文界面里标题、行名
/// 这些层级要靠这个族才有真正的「加粗」效果。缺字重时它会自动落回普通字族，
/// 所以调用点不需要判断平台。
const BOLD_FAMILY: &str = "RdpWall Bold";

/// 真加粗的字族，配合 `RichText::family(theme::bold_family())` 使用。
pub fn bold_family() -> FontFamily {
    FontFamily::Name(BOLD_FAMILY.into())
}

/// 对话框里的小节标题（设置窗口与添加 / 编辑主机共用同一套层级感）。
pub fn section(ui: &mut egui::Ui, title: &str) {
    ui.label(
        egui::RichText::new(title)
            .strong()
            .family(bold_family())
            .color(TEXT),
    );
}

/// 统一的字号刻度：所有调用点引用这里的常量，层级全项目一致、一处可调。
pub mod size {
    /// 次级元信息：版本号、列表第二行地址、格子指标、快捷键提示。
    pub const CAPTION: f32 = 11.0;
    /// 辅助文字：工具栏标签、计数、输入提示、状态小字。
    pub const AUX: f32 = 12.0;
    /// 正文：输入框、普通标签、格子标题。
    pub const BODY: f32 = 13.0;
    /// 强调正文：列表行主机名、对话框字段标签、放大视图副标题。
    pub const SUBHEAD: f32 = 14.0;
    /// 品牌 / 页面级标题：侧栏「RDP 屏幕墙」、放大视图主机名。
    pub const BRAND: f32 = 17.0;
    /// 窗口级标题（`TextStyle::Heading`，egui 的窗口标题走这个）。
    pub const HEADING: f32 = 20.0;
    /// 对话框横幅大标题。
    pub const HEADLINE: f32 = 23.0;
    /// 对话框内小字 / 正文：比主窗口大一档，填表不用眯眼。
    pub const DIALOG_SMALL: f32 = 13.5;
    pub const DIALOG_BODY: f32 = 15.5;
    /// 字距：给小节标题与全大写式标签一点呼吸感。中文取 0.5px 已足够醒目，不宜更大。
    pub const TRACK: f32 = 0.5;
}

/// Windows 字体目录（本项目以 Windows 为主）。找不到时返回 `None`，整套界面退回
/// egui 内置字体也能正常显示。
fn font_dir() -> Option<PathBuf> {
    let root = std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("WINDIR"))
        .unwrap_or_else(|| "C:\\Windows".into());
    let dir = PathBuf::from(root).join("Fonts");
    dir.is_dir().then_some(dir)
}

/// 读取一个字体面；`index` 用于在 `.ttc` 字体集合里挑出想要的那一款。
fn face(dir: &Path, file: &str, index: u32) -> Option<Arc<FontData>> {
    let bytes = std::fs::read(dir.join(file)).ok()?;
    let mut data = FontData::from_owned(bytes);
    data.index = index;
    Some(Arc::new(data))
}

/// 只保留真正注册成功的面，避免字体链里引用不存在的名字。
fn installed(fonts: &FontDefinitions, names: &[&str]) -> Vec<String> {
    names
        .iter()
        .copied()
        .filter(|name| fonts.font_data.contains_key(*name))
        .map(str::to_owned)
        .collect()
}

/// 安装系统字体并定义全局字号刻度。在 `apply_theme` 旁边调用一次即可。
///
/// 拉丁字母用 **Segoe UI**、中文用**微软雅黑 UI**（`msyh*.ttc` 的第 1 面：UI 版为
/// 界面排版调过行距与重心），逐字回退链自动分工——拉丁取 Segoe，中文取雅黑，
/// 这是 Windows 中文软件的标准搭配。加粗必须单列一族（见 [`bold_family`]）：egui 的
/// `.strong()` 只提亮颜色、没有合成粗体，真正的字重要靠加载 Bold 面。
/// 等宽优先 **Cascadia Mono**（Win11 自带），退回 **Consolas**：延迟 / 帧率 / IP 这类
/// 跳动的数字用等宽才不会让整行宽度来回抖。
pub fn apply_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();

    if let Some(dir) = font_dir() {
        for (name, file, index) in [
            ("Segoe UI", "segoeui.ttf", 0),
            ("MS YaHei UI", "msyh.ttc", 1),
            ("Segoe UI Bold", "segoeuib.ttf", 0),
            ("MS YaHei UI Bold", "msyhbd.ttc", 1),
            ("Cascadia Mono", "CascadiaMono.ttf", 0),
            ("Consolas", "consola.ttf", 0),
        ] {
            if let Some(data) = face(&dir, file, index) {
                fonts.font_data.insert(name.to_owned(), data);
            }
        }

        // 挂到两条默认链的最前面；Ubuntu-Light / 图标字体留在链尾继续兜底。
        let heads = installed(&fonts, &["Segoe UI", "MS YaHei UI"]);
        if !heads.is_empty() {
            let mut chain = heads;
            let tail = std::mem::take(fonts.families.entry(FontFamily::Proportional).or_default());
            chain.extend(tail);
            fonts.families.insert(FontFamily::Proportional, chain);
        }
        let heads = installed(&fonts, &["Cascadia Mono", "Consolas", "MS YaHei UI"]);
        if !heads.is_empty() {
            let mut chain = heads;
            let tail = std::mem::take(fonts.families.entry(FontFamily::Monospace).or_default());
            chain.extend(tail);
            fonts.families.insert(FontFamily::Monospace, chain);
        }
    }

    // 粗体族：Bold 面缺失时退回同名常规面，保证「换字重」至少「字体不换」。
    let mut bold = installed(&fonts, &["Segoe UI Bold", "MS YaHei UI Bold"]);
    let mut tail = fonts
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    tail.retain(|name| !bold.contains(name));
    bold.append(&mut tail);
    fonts.families.insert(bold_family(), bold);

    ctx.set_fonts(fonts);

    // 字号刻度。`Small` 从 egui 默认的 9 提到 11：中文 9pt 几乎不可读（原生提示气泡
    // 用的就是它）。窗口标题（Heading）直接落在粗体族上，对话框标题因此有了真加粗。
    // 0.38 的样式按主题分深浅两份，而主题偏好是跟随系统的——两份都要写，
    // 理由同 `apply_theme` 里深浅两套 visuals 的注释。
    let scale = |style: &mut egui::Style| {
        style
            .text_styles
            .insert(TextStyle::Small, FontId::proportional(size::CAPTION));
        style
            .text_styles
            .insert(TextStyle::Body, FontId::proportional(size::BODY));
        style
            .text_styles
            .insert(TextStyle::Button, FontId::proportional(size::BODY));
        style
            .text_styles
            .insert(TextStyle::Monospace, FontId::monospace(size::AUX));
        style.text_styles.insert(
            TextStyle::Heading,
            FontId::new(size::HEADING, bold_family()),
        );
    };
    ctx.style_mut_of(egui::Theme::Dark, scale);
    ctx.style_mut_of(egui::Theme::Light, scale);
}

/// 带「已开启 / 已关闭」状态文字的勾选框。
///
/// 暗色主题里方块中的勾不够显眼：文字旁直接写出这个开关现在开着还是关着。
/// 返回 `Response`，调用方照常按 `.changed()` 判断有没有被改。
pub fn checkbox_with_state(
    ui: &mut egui::Ui,
    value: &mut bool,
    text: impl Into<egui::WidgetText>,
) -> egui::Response {
    ui.horizontal(|ui| {
        let response = ui.checkbox(value, text);
        let (state, color) = if *value {
            ("已开启", SUCCESS)
        } else {
            ("已关闭", TEXT_FAINT)
        };
        ui.label(egui::RichText::new(state).size(size::AUX).color(color));
        response
    })
    .inner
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
