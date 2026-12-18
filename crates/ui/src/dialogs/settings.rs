//! 「设置」窗口：全局的界面与连接选项，改动立刻写回配置文件。
//!
//! 只放 Rust 引擎当前真正会读的开关。`低带宽模式`、`断线自动重连`、`位图缓存` 在配置里保留着，
//! 但会话引擎还没接入它们，摆在这里会是个骗人的开关，等多路渲染一并接入时再放进来。
//!
//! 排版沿用「添加 / 编辑主机」对话框那套语言：每一节是一张卡片（节标题 + 若干条设置），
//! 每条是「标签在上、控件在下」，多选项走等宽分段选择器而不是一排零散的勾选文字。字号在
//! 对话框内部统一放大一档（见 [`bump_text_sizes`]），小屏也不必眯眼。

use eframe::egui;
use rdp_wall_core::model::{
    BANDWIDTH_UNIT_MB_PER_SEC, BANDWIDTH_UNIT_MBPS, GraphicsCodec, PictureQuality, RefreshRate,
};

use crate::app::App;
use crate::sidebar;
use crate::theme;

/// 每行数量允许的范围，与工具栏和 `AppSettings::normalize` 保持一致。
const MIN_COLUMNS: u32 = 1;
const MAX_COLUMNS: u32 = 20;
const RATIOS: [&str; 2] = ["16:9", "4:3"];
/// 网速单位可选值，与 `AppSettings::normalize` 认的那两个一致。
const BANDWIDTH_UNITS: [&str; 2] = [BANDWIDTH_UNIT_MBPS, BANDWIDTH_UNIT_MB_PER_SEC];

/// 内容区宽度：卡片与分段控件都按它排版，窗口因此始终是这个宽度，不会随内容忽宽忽窄。
const CONTENT_WIDTH: f32 = 560.0;

/// 对话框内部字号：比主界面大一档，读起来不用眯眼（与主机对话框同源）。
const LABEL_SIZE: f32 = 14.0;
const HELPER_SIZE: f32 = 12.0;
const SECTION_TITLE_SIZE: f32 = 15.5;

/// 说明小字：比标签淡一档、小一号，放在每一条下面解释它到底做了什么。
fn caption(text: impl Into<String>) -> egui::RichText {
    egui::RichText::new(text)
        .size(HELPER_SIZE)
        .color(theme::TEXT_FAINT)
}

/// 对话框内把正文与小字放大一档；只影响这个子树，不动全局刻度。
fn bump_text_sizes(ui: &mut egui::Ui) {
    let style = ui.style_mut();
    style.text_styles.insert(
        egui::TextStyle::Small,
        egui::FontId::proportional(HELPER_SIZE),
    );
    style.text_styles.insert(
        egui::TextStyle::Body,
        egui::FontId::proportional(LABEL_SIZE),
    );
    style.text_styles.insert(
        egui::TextStyle::Button,
        egui::FontId::proportional(LABEL_SIZE),
    );
}

/// 节标题：一根主色小竖条 + 粗体标题（+ 可选说明），给每一节定一个清晰的起点。
fn section_header(ui: &mut egui::Ui, title: &str, hint: &str) {
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        let bar = egui::vec2(3.0, 16.0);
        let (rect, _) = ui.allocate_exact_size(bar, egui::Sense::hover());
        ui.painter().rect_filled(rect, 1.5, theme::ACCENT);
        ui.add_space(6.0);
        ui.label(
            egui::RichText::new(title)
                .strong()
                .family(theme::bold_family())
                .size(SECTION_TITLE_SIZE)
                .color(theme::TEXT),
        );
    });
    if !hint.is_empty() {
        ui.add_space(1.0);
        ui.label(caption(hint));
    }
    ui.add_space(6.0);
}

/// 一张设置卡片：暗色底 + 细边 + 圆角，把一节的若干条攒成视觉整体。
fn card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::NONE
        .fill(theme::SURFACE_2)
        .corner_radius(10.0)
        .stroke(egui::Stroke::new(1.0, theme::BORDER_SOFT))
        .inner_margin(egui::Margin::symmetric(16, 12))
        .show(ui, |ui| {
            // 卡片自己决定宽度：填满内容区，分段控件才能均分。
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

/// 一条设置：标签在上、控件在下；`helper` 非空时在控件下面补一行说明。
fn setting(ui: &mut egui::Ui, label: &str, helper: &str, control: impl FnOnce(&mut egui::Ui)) {
    ui.label(
        egui::RichText::new(label)
            .size(LABEL_SIZE)
            .color(theme::TEXT),
    );
    ui.add_space(6.0);
    control(ui);
    if !helper.is_empty() {
        ui.add_space(5.0);
        ui.label(caption(helper));
    }
}

/// 等宽分段选择器：选中那段填成主色、文字转深色；返回被点中的下标。
///
/// 比一排 `selectable_label` 更像「设置项」，也把选项之间的关系画成了整体。
fn segmented(ui: &mut egui::Ui, choices: &[(&str, bool)]) -> Option<usize> {
    const GAP: f32 = 6.0;
    let item = segmented_item_width(ui.available_width(), choices.len(), GAP);
    let mut picked = None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = GAP;
        for (index, (text, active)) in choices.iter().enumerate() {
            let text = egui::RichText::new(*text).size(LABEL_SIZE);
            let button = if *active {
                egui::Button::new(text.strong().family(theme::bold_family()).color(theme::BG))
                    .fill(theme::ACCENT)
            } else {
                egui::Button::new(text.color(theme::TEXT_DIM))
                    .fill(theme::SURFACE)
                    .stroke(egui::Stroke::new(1.0, theme::BORDER_SOFT))
            };
            if ui.add(button.min_size(egui::vec2(item, 34.0))).clicked() {
                picked = Some(index);
            }
        }
    });
    picked
}

/// 分段控件的单段宽度：N 段与 N−1 道间隙刚好铺满；窄到铺不下时按 40px 兜底，
/// 宁可横向溢出也不产生负宽度（负宽度会让 egui 的布局崩掉）。
fn segmented_item_width(width: f32, count: usize, gap: f32) -> f32 {
    let count = count as f32;
    ((width - gap * (count - 1.0)) / count).max(40.0)
}

/// 数量步进器：− 值 +，三块等高，值用粗体、定宽居中，连按也不会左右跳。
/// 返回增量（−1 / +1 / 0），由调用方写回设置。
fn stepper(ui: &mut egui::Ui, value: u32) -> i32 {
    let height = 34.0;
    let mut delta = 0;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        // 减号
        if ui
            .add_enabled(
                value > MIN_COLUMNS,
                egui::Button::new("−").min_size(egui::vec2(38.0, height)),
            )
            .clicked()
        {
            delta = -1;
        }
        // 数值：定宽避免个位/十位切换时整行抖动。
        let (rect, _) = ui.allocate_exact_size(egui::vec2(56.0, height), egui::Sense::hover());
        ui.painter().rect_filled(rect, 6.0, theme::SURFACE);
        ui.painter().rect_stroke(
            rect,
            6.0,
            egui::Stroke::new(1.0, theme::BORDER_SOFT),
            egui::StrokeKind::Inside,
        );
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            value.to_string(),
            egui::FontId::new(15.0, theme::bold_family()),
            theme::TEXT,
        );
        // 加号
        if ui
            .add_enabled(
                value < MAX_COLUMNS,
                egui::Button::new("+").min_size(egui::vec2(38.0, height)),
            )
            .clicked()
        {
            delta = 1;
        }
    });
    delta
}

/// 一个快捷键芯片：圆角小方块里一行等宽字，读起来像真正的键帽。
fn kbd(ui: &mut egui::Ui, text: &str) {
    let font = egui::FontId::monospace(11.5);
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font, theme::TEXT);
    let pad = egui::vec2(7.0, 3.0);
    let (rect, _) = ui.allocate_exact_size(galley.size() + pad * 2.0, egui::Sense::hover());
    ui.painter().rect_filled(rect, 5.0, theme::SURFACE);
    ui.painter().rect_stroke(
        rect,
        5.0,
        egui::Stroke::new(1.0, theme::BORDER),
        egui::StrokeKind::Inside,
    );
    ui.painter().galley(rect.min + pad, galley, theme::TEXT);
}

/// 一行快捷键说明：左侧若干键帽（`keys`），右侧一句作用。
fn shortcut_row(ui: &mut egui::Ui, keys: &[&str], action: &str) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for (index, key) in keys.iter().enumerate() {
            if index > 0 {
                ui.label(caption("+"));
            }
            kbd(ui, key);
        }
        ui.add_space(8.0);
        ui.label(
            egui::RichText::new(action)
                .size(LABEL_SIZE)
                .color(theme::TEXT_DIM),
        );
    });
}

/// 设置窗口左侧菜单的分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsTab {
    /// 屏幕墙怎么排。
    #[default]
    Wall,
    /// 启动、证书与声音。
    Connection,
    /// 画质、刷新率与渲染方式。
    Display,
    /// 数据文件位置。
    Config,
    /// 快捷键。
    Shortcuts,
}

impl SettingsTab {
    /// 菜单里的全部分类，按显示顺序排列。
    pub const ALL: [Self; 5] = [
        Self::Wall,
        Self::Connection,
        Self::Display,
        Self::Config,
        Self::Shortcuts,
    ];

    /// 菜单里的名字。
    pub fn label(self) -> &'static str {
        match self {
            Self::Wall => "屏幕墙",
            Self::Connection => "连接",
            Self::Display => "画面与传输",
            Self::Config => "配置",
            Self::Shortcuts => "快捷键",
        }
    }

    /// 这一页顶部的说明。
    pub fn hint(self) -> &'static str {
        match self {
            Self::Wall => "主机在墙上怎么排、指标用什么单位。",
            Self::Connection => "启动、证书与声音的默认行为。",
            Self::Display => "画质、刷新率与渲染方式；多数改动重连或重启后才生效。",
            Self::Config => "数据文件放在哪，以及打开它的入口。",
            Self::Shortcuts => "主界面与放大视图都可用。",
        }
    }
}

/// 左侧菜单的宽度。
const MENU_WIDTH: f32 = 132.0;

/// 左侧菜单的一项：选中时淡主色底 + 主色粗体文字，未选中时透明底、次级文字色。
fn menu_item(ui: &mut egui::Ui, label: &str, selected: bool) -> egui::Response {
    let (fill, color) = if selected {
        (theme::ACCENT.gamma_multiply(0.16), theme::ACCENT)
    } else {
        (egui::Color32::TRANSPARENT, theme::TEXT_DIM)
    };
    let mut text = egui::RichText::new(label).size(LABEL_SIZE).color(color);
    if selected {
        text = text.family(theme::bold_family());
    }
    ui.add(
        egui::Button::new(text)
            .fill(fill)
            .stroke(egui::Stroke::NONE)
            .corner_radius(8.0)
            .min_size(egui::vec2(MENU_WIDTH, 36.0)),
    )
}

pub fn show(app: &mut App, ctx: &egui::Context) {
    if !app.settings_open {
        return;
    }

    let mut open = true;
    // 「关闭」按钮不能直接写 `open`：`.open(&mut open)` 已经把它的可变借用交给窗口了。
    let mut close_requested = false;
    let mut changed = false;
    // 设置项不少，窗口尽量占满可用高度：小屏时靠滚动，大屏时一屏看全，不必频繁上下拖。
    let viewport_height = ctx.viewport_rect().height();
    // 窗口高度不跟着屏幕拉满：内容少时只占它自己那么高，内容多时最多到 560，再多的靠滚动。
    let body_max = (viewport_height - 96.0).clamp(320.0, 560.0);
    egui::Window::new("设置")
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        // 首次布局时 egui 先按这个大小给窗口留地方，再按内容收缩。宽度是左菜单 + 右内容。
        .default_size([
            MENU_WIDTH + CONTENT_WIDTH + 60.0,
            (body_max + 74.0).min(viewport_height - 32.0),
        ])
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .show(ctx, |ui| {
            bump_text_sizes(ui);
            // 菜单样式：左侧分类、右侧当前分类的内容，不用把整页设置从头滚到尾。
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.set_width(MENU_WIDTH);
                    ui.add_space(2.0);
                    for tab in SettingsTab::ALL {
                        if menu_item(ui, tab.label(), app.settings_tab == tab).clicked() {
                            app.settings_tab = tab;
                        }
                        ui.add_space(2.0);
                    }
                });
                ui.add_space(4.0);
                // 横向布局里 ScrollArea 的可用高度会塌成内容高度，窗口跟着缩成一小条：
                // 先明确占一块 `CONTENT_WIDTH × body_max` 的竖排区域，滚动区才有完整的高度。
                ui.allocate_ui_with_layout(
                    egui::vec2(CONTENT_WIDTH, body_max),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("settings-page")
                            .auto_shrink([false, false])
                            .max_height(body_max)
                            .show(ui, |ui| {
                                ui.set_width(CONTENT_WIDTH);
                                // ScrollArea 的内容 ui 会继承外层的布局——包一层 vertical，
                                // 否则每条设置会被摆成一行。
                                ui.vertical(|ui| {
                                    ui.add_space(2.0);
                                    ui.label(caption("改动立即保存到配置文件，无需手动应用。"));
                                    section_header(
                                        ui,
                                        app.settings_tab.label(),
                                        app.settings_tab.hint(),
                                    );
                                    match app.settings_tab {
                                        SettingsTab::Wall => page_wall(app, ui, &mut changed),
                                        SettingsTab::Connection => {
                                            page_connection(app, ui, &mut changed)
                                        }
                                        SettingsTab::Display => page_display(app, ui, &mut changed),
                                        SettingsTab::Config => page_config(app, ui, &mut changed),
                                        SettingsTab::Shortcuts => {
                                            page_shortcuts(app, ui, &mut changed)
                                        }
                                    }
                                });
                            });
                    },
                );
            });

            // ── 底部 ─────────────────────────────────────────────────
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!("RDP 屏幕墙 v{}", rdp_wall_core::version()))
                        .monospace()
                        .size(HELPER_SIZE)
                        .color(theme::TEXT_FAINT),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new("关闭")
                                    .strong()
                                    .family(theme::bold_family())
                                    .color(theme::BG),
                            )
                            .min_size(egui::vec2(96.0, 34.0))
                            .fill(theme::ACCENT),
                        )
                        .clicked()
                    {
                        close_requested = true;
                    }
                });
            });
            ui.add_space(2.0);
        });

    if changed {
        app.dirty = true;
        sidebar::persist(app);
        if !app.dirty {
            app.status = "设置已保存".into();
        }
    }
    if !open || close_requested {
        app.settings_open = false;
    }
}

/// 「屏幕墙」页：主机在墙上怎么排、指标用什么单位。
fn page_wall(app: &mut App, ui: &mut egui::Ui, changed: &mut bool) {
    card(ui, |ui| {
        setting(
            ui,
            "每行数量",
            "列数越多单格越窄，指标会先砍带宽再隐藏。",
            |ui| {
                let delta = stepper(ui, app.data.settings.columns);
                if delta != 0 {
                    app.data.settings.columns = (app.data.settings.columns as i32 + delta)
                        .clamp(MIN_COLUMNS as i32, MAX_COLUMNS as i32)
                        as u32;
                    *changed = true;
                }
            },
        );
        ui.add_space(10.0);
        ui.separator();
        ui.add_space(10.0);
        setting(
            ui,
            "窗口比例",
            "每格的画面宽高比，随窗口宽度自适应。",
            |ui| {
                let choices: Vec<(&str, bool)> = RATIOS
                    .iter()
                    .map(|ratio| (*ratio, app.data.settings.aspect_ratio == *ratio))
                    .collect();
                if let Some(index) = segmented(ui, &choices) {
                    app.data.settings.aspect_ratio = RATIOS[index].to_owned();
                    *changed = true;
                }
            },
        );
        ui.add_space(10.0);
        ui.separator();
        ui.add_space(10.0);
        setting(
            ui,
            "网速单位",
            "Mbps 是网络惯例（比特）；MB/s 与文件传输速度同一把尺子（字节）。",
            |ui| {
                let choices: Vec<(&str, bool)> = BANDWIDTH_UNITS
                    .iter()
                    .map(|unit| (*unit, app.data.settings.bandwidth_unit == *unit))
                    .collect();
                if let Some(index) = segmented(ui, &choices) {
                    app.data.settings.bandwidth_unit = BANDWIDTH_UNITS[index].to_owned();
                    *changed = true;
                }
            },
        );
    });
}

/// 「连接」页：启动、证书与声音的默认行为。
fn page_connection(app: &mut App, ui: &mut egui::Ui, changed: &mut bool) {
    card(ui, |ui| {
        if theme::checkbox_with_state(
            ui,
            &mut app.data.settings.auto_connect_on_startup,
            egui::RichText::new("启动时自动连接全部主机").size(LABEL_SIZE),
        )
        .changed()
        {
            *changed = true;
        }
        ui.add_space(6.0);
        if theme::checkbox_with_state(
            ui,
            &mut app.data.settings.accept_certificate_warnings,
            egui::RichText::new("自动接受远程主机的证书警告").size(LABEL_SIZE),
        )
        .changed()
        {
            *changed = true;
        }
        ui.add_space(4.0);
        ui.label(caption("关掉后，证书不受信任的主机会在连接时直接报错。"));

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(10.0);
        if theme::checkbox_with_state(
            ui,
            &mut app.data.settings.audio_playback,
            egui::RichText::new("播放远程主机的声音").size(LABEL_SIZE),
        )
        .changed()
        {
            *changed = true;
        }
        ui.add_space(4.0);
        ui.label(caption(concat!(
            "远程主机上正在播放的声音在本机的默认播放设备上出声。所有已连接的主机都会",
            "出声，分不出是哪一台；改动后重连才生效。"
        )));
    });
}

/// 「画面与传输」页：画质、刷新率与渲染方式。
fn page_display(app: &mut App, ui: &mut egui::Ui, changed: &mut bool) {
    card(ui, |ui| {
        setting(
            ui,
            "画质",
            concat!(
                "流畅 16 位色 · 高清 24 位色 · 超清 32 位色 · 原画 32 位色，并保留墙纸、主题等桌面特效。",
                "图形管线开启时，颜色深度与是否有损由服务端编码器决定，这一档的作用会变小。"
            ),
            |ui| {
                let choices: Vec<(&str, bool)> = PictureQuality::ALL
                    .iter()
                    .map(|quality| {
                        (
                            quality.label(),
                            app.data.settings.picture_quality == *quality,
                        )
                    })
                    .collect();
                if let Some(index) = segmented(ui, &choices) {
                    app.data.settings.picture_quality = PictureQuality::ALL[index];
                    *changed = true;
                }
            },
        );
        ui.add_space(10.0);
        ui.separator();
        ui.add_space(10.0);
        setting(
            ui,
            "画面刷新率",
            "刷新率是上限而不是目标：远端画面只在变化时更新，通常每秒 30–40 帧。",
            |ui| {
                let choices: Vec<(&str, bool)> = RefreshRate::ALL
                    .iter()
                    .map(|rate| (rate.label(), app.data.settings.refresh_rate == *rate))
                    .collect();
                if let Some(index) = segmented(ui, &choices) {
                    app.data.settings.refresh_rate = RefreshRate::ALL[index];
                    *changed = true;
                }
            },
        );
        ui.add_space(10.0);
        ui.separator();
        ui.add_space(10.0);
        // 刷新率为「自动」时不限帧，没有帧率可固定：开关留在原处，但不可选。
        let rate_is_capped = app.data.settings.refresh_rate != RefreshRate::Auto;
        ui.add_enabled_ui(rate_is_capped, |ui| {
            if theme::checkbox_with_state(
                ui,
                &mut app.data.settings.fixed_frame_rate,
                egui::RichText::new("固定帧率").size(LABEL_SIZE),
            )
            .changed()
            {
                *changed = true;
            }
        });
        ui.add_space(4.0);
        if rate_is_capped {
            ui.label(caption(
                "各路画面按同一节拍出帧、步调一致，画面最多晚一个刷新周期。",
            ));
        } else {
            ui.label(caption("刷新率为「自动」时不限帧，没有帧率可固定。"));
        }
        ui.add_space(10.0);
        ui.separator();
        ui.add_space(10.0);
        if theme::checkbox_with_state(
            ui,
            &mut app.data.settings.hardware_acceleration,
            egui::RichText::new("硬件加速").size(LABEL_SIZE),
        )
        .changed()
        {
            *changed = true;
        }
        ui.add_space(4.0);
        ui.label(caption(concat!(
            "开：本机这个程序的界面（窗口、文字、把远端画面贴上去的纹理合成）由本机显卡来画；",
            "关：改用软件渲染（由处理器画界面，不占用显卡）——显卡驱动不兼容时的退路。",
            "它只管本机界面绘制，跟远端画面的解码（「图形管线」的硬解）无关；下次启动生效。"
        )));
        // 本次运行实际用的是哪一个：开关有没有生效，看这一行就行。
        if let Some(rendering) = &app.rendering {
            ui.add_space(4.0);
            ui.label(caption(format!("本次运行：{rendering}")));
        }
        ui.add_space(10.0);
        // 渲染后端：不再自动判断，由使用者按实际表现选。
        ui.label(egui::RichText::new("渲染后端").size(LABEL_SIZE));
        ui.add_space(2.0);
        let current = app.data.settings.render_backend;
        let selected = egui::ComboBox::from_id_salt("render-backend")
            .selected_text(current.label())
            .show_ui(ui, |ui| {
                for choice in rdp_wall_core::model::RenderBackend::ALL {
                    ui.selectable_value(
                        &mut app.data.settings.render_backend,
                        choice,
                        choice.label(),
                    );
                }
            });
        if selected.response.changed() {
            *changed = true;
        }
        ui.add_space(4.0);
        ui.label(caption(concat!(
            "界面绘制走哪套显卡接口。带虚拟显示器（远控软件）或远程会话里，",
            "DirectX 12 可能让界面空闲时持续重绘、占用大量处理器；",
            "遇到这种情况换 Vulkan。改完重启程序生效。"
        )));
        ui.add_space(10.0);
        if theme::checkbox_with_state(
            ui,
            &mut app.data.settings.low_latency_display,
            egui::RichText::new("低延迟显示（关闭垂直同步）").size(LABEL_SIZE),
        )
        .changed()
        {
            *changed = true;
        }
        ui.add_space(4.0);
        ui.label(caption(concat!(
            "画面一到就上屏，不再等下一个刷新周期（60Hz 下最多省 16.7ms），",
            "同时把界面重绘的合并窗口从 16ms 收到 8ms。代价是可能出现撕裂。",
            "改完重启程序生效。"
        )));
        ui.add_space(10.0);
        ui.separator();
        ui.add_space(10.0);
        if theme::checkbox_with_state(
            ui,
            &mut app.data.settings.graphics_pipeline,
            egui::RichText::new("图形管线（显卡编码与硬解）").size(LABEL_SIZE),
        )
        .changed()
        {
            *changed = true;
        }
        ui.add_space(4.0);
        ui.label(caption(concat!(
                            "开：连接时向服务端请求 MS-RDPEGFX 图形管线——远端用它的显卡把画面编成 H.264，本机用显卡解码，延迟更低、占用更少。",
                            "关：不走图形管线，退回老的位图路径（ClearCodec / progressive，全程 CPU）。",
                            "远端没有显卡或本机没有能走显卡的 H.264 解码器时这一路不宣告 AVC，服务端也退回 ClearCodec / progressive。",
                            "改动后重连才生效；本机硬解是否建起来、远端有没有确认能力集，连上后悬停格子可见。"
                        )));
        ui.add_space(10.0);
        // 编码选择：AVC444 交 YUV 平面（服务端硬件编码的前提），AVC420 读回省一半。
        ui.label(egui::RichText::new("图形管线编码").size(LABEL_SIZE));
        ui.add_space(2.0);
        let codec_now = app.data.settings.graphics_codec;
        let codec_picked = egui::ComboBox::from_id_salt("graphics-codec")
            .selected_text(codec_now.label())
            .show_ui(ui, |ui| {
                for choice in GraphicsCodec::ALL {
                    ui.selectable_value(
                        &mut app.data.settings.graphics_codec,
                        choice,
                        choice.label(),
                    );
                }
            });
        if codec_picked.response.changed() {
            *changed = true;
        }
        ui.add_space(4.0);
        ui.label(caption(concat!(
                            "AVC444（默认）：两路 H.264 合成 4:4:4；Windows 的 RDP 服务端只在客户端宣告这一档时才启用 H.264 硬件编码。",
                            "AVC420：单路 4:2:0，本机读回量减半；但 Windows 10 服务端不认这一档，会退回 ClearCodec 光栅（不给 H.264 码流）——",
                            "这时「硬解」显示「本秒无帧」、「读回」是 --，画面走 CPU 的光栅路径。只适合 Windows Server / xrdp 等认 AVC420 的服务端。",
                            "改动后重连才生效。"
                        )));
        ui.add_space(10.0);
        ui.separator();
        ui.add_space(10.0);
        setting(
            ui,
            "硬解路数上限",
            "同时最多几路会话用显卡解码（默认 10）；超出的那一路不宣告 AVC，服务端退回 ClearCodec / progressive（由本机软件解码）。改动后重连才生效。",
            |ui| {
                // 轨道默认用 widgets.inactive.bg_fill（SURFACE_2），与卡片底色
                // 一模一样，整条看不见。这里把它换成 BORDER，并打开已选部分的
                // 填充色（selection.bg_fill 默认是 25% 透明的 ACCENT，太淡）。
                ui.scope(|ui| {
                    let visuals = ui.visuals_mut();
                    visuals.widgets.inactive.bg_fill = theme::BORDER;
                    visuals.widgets.hovered.bg_fill = theme::BORDER;
                    visuals.widgets.active.bg_fill = theme::BORDER;
                    visuals.selection.bg_fill = theme::ACCENT.gamma_multiply(0.6);
                    visuals.slider_trailing_fill = true;
                    if ui
                        .add(egui::Slider::new(
                            &mut app.data.settings.hardware_decode_limit,
                            1..=32,
                        ))
                        .changed()
                    {
                        *changed = true;
                    }
                });
            },
        );
        ui.add_space(8.0);
        ui.label(caption(
            "画质在连接时谈定，刷新率随连接一起生效；改动后重连才生效。",
        ));
    });
}

/// 「配置」页：数据文件的位置与入口。
fn page_config(app: &mut App, ui: &mut egui::Ui, _changed: &mut bool) {
    card(ui, |ui| {
        // 路径放进一条内嵌的暗槽，长路径一眼可辨又不抢焦点。
        egui::Frame::NONE
            .fill(theme::BG)
            .corner_radius(6.0)
            .inner_margin(egui::Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new(app.store.directory().display().to_string())
                        .monospace()
                        .size(HELPER_SIZE + 0.5)
                        .color(theme::TEXT_DIM),
                );
            });
        ui.add_space(10.0);
        if ui
            .add(egui::Button::new("打开配置目录").min_size(egui::vec2(124.0, 32.0)))
            .clicked()
        {
            sidebar::open_config_directory(app);
        }
    });
}

/// 「快捷键」页：主界面与放大视图可用的快捷键。
fn page_shortcuts(_app: &mut App, ui: &mut egui::Ui, _changed: &mut bool) {
    card(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 7.0;
        shortcut_row(ui, &["Enter"], "连接选中主机");
        shortcut_row(ui, &["F2"], "编辑选中主机");
        shortcut_row(ui, &["Delete"], "删除选中主机");
        shortcut_row(ui, &["Ctrl", "C"], "复制选中主机地址");
        shortcut_row(ui, &["Ctrl", "V"], "剪贴板批量导入主机");
        shortcut_row(ui, &["Ctrl", "F"], "跳到侧栏搜索框");
        shortcut_row(ui, &["F11"], "放大 / 返回屏幕墙");
        shortcut_row(ui, &["Esc"], "从放大视图返回");
        ui.add_space(4.0);
        ui.separator();
        ui.add_space(6.0);
        ui.label(caption(
                            "文件：本桌 Ctrl+C 文件 → 放大主机、点一下画面，再按 Ctrl+V；或选中一格后把文件拖进窗口，自动送达那台。",
                        ));
        ui.label(caption(
                            "光标在搜索框、或放大视图里点过画面（键盘发往远端）时，除 Esc / F11 外都不抢键；发往远端后 Ctrl+C / X / V 也原样发到远端。",
                        ));
    });
}

#[cfg(test)]
mod tests {
    use super::{SettingsTab, segmented_item_width};

    #[test]
    fn segmented_items_fill_the_width_evenly() {
        let width = 520.0;
        let gap = 6.0;
        for count in 2..=6 {
            let item = segmented_item_width(width, count, gap);
            let total = item * count as f32 + gap * (count as f32 - 1.0);
            assert!((total - width).abs() < 0.5, "{count} 段应正好铺满：{total}");
        }
    }

    #[test]
    fn a_tiny_width_never_produces_negative_items() {
        // 窗口被拖到极窄时用 40px 兜底，宁可溢出也不出现负宽度（负宽度会让 egui 画崩）。
        assert_eq!(segmented_item_width(10.0, 4, 6.0), 40.0);
    }
    /// 菜单项不能重名，默认选中的是第一项。
    #[test]
    fn every_settings_tab_has_a_distinct_label() {
        let labels: Vec<&str> = SettingsTab::ALL.iter().map(|tab| tab.label()).collect();
        for (index, label) in labels.iter().enumerate() {
            assert!(!label.is_empty());
            assert!(!labels[..index].contains(label), "菜单项重名：{label}");
        }
        assert_eq!(SettingsTab::default(), SettingsTab::ALL[0]);
    }
}
