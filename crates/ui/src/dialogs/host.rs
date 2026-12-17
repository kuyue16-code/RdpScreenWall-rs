use eframe::egui;
use rdp_wall_core::model::{DisplayMode, RdpProfile};

use crate::app::App;
use crate::sidebar;
use crate::theme;

/// 添加 / 编辑主机共用的对话框状态：`original_id` 为 `None` 表示添加。
pub struct HostDialog {
    pub original_id: Option<String>,
    pub profile: RdpProfile,
    pub quick_fill: String,
    pub error: Option<String>,
    /// 密码框当前是否明文显示（旁边那个「显示 / 隐藏」）。
    pub show_password: bool,
    /// 相对「视口正中」的拖动偏移；`None` 表示还没被拖动过，永远居中。
    ///
    /// 不记绝对左上角：第一帧窗口只有 egui 的默认估算尺寸（340×420），按它算出的
    /// 居中位置在内容撑开（约 784×720）后整体偏右下，记下来就再也回不了正。
    /// `anchor` 每帧都按真实尺寸重新居中，只有拖动过才谈得上偏移。
    pub anchor_offset: Option<egui::Vec2>,
}

impl HostDialog {
    pub fn add() -> Self {
        HostDialog {
            original_id: None,
            profile: RdpProfile::default(),
            quick_fill: String::new(),
            error: None,
            show_password: false,
            anchor_offset: None,
        }
    }

    pub fn edit(profile: &RdpProfile) -> Self {
        HostDialog {
            original_id: Some(profile.id.clone()),
            profile: profile.clone(),
            quick_fill: String::new(),
            error: None,
            show_password: false,
            anchor_offset: None,
        }
    }
}

const COLOR_DEPTHS: [u32; 3] = [32, 24, 16];

/// 下拉里的常用分辨率（宽 × 高）。列表之外的尺寸走「自定义」。
const RESOLUTIONS: [(u32, u32); 8] = [
    (800, 600),
    (1024, 768),
    (1280, 720),
    (1366, 768),
    (1600, 900),
    (1920, 1080),
    (2560, 1440),
    (3840, 2160),
];

/// 自定义分辨率允许的区间，也是保存时的校验线。
const MIN_WIDTH: u32 = 640;
const MAX_WIDTH: u32 = 7680;
const MIN_HEIGHT: u32 = 480;
const MAX_HEIGHT: u32 = 4320;

/// 左栏（连接信息）的宽度。用户名与密码并排各占一半，所以比右栏宽一点。
const LEFT: f32 = 400.0;
/// 右栏（显示设置）的宽度。
const RIGHT: f32 = 340.0;
/// 两栏之间的空档。
const GUTTER: f32 = 28.0;
/// 输入框的内边距：字放大后靠它把框撑到统一高度。
fn input_margin() -> egui::Margin {
    egui::Margin::symmetric(9, 7)
}

/// 悬停时不显示「左右拖动」箭头的数字框。
///
/// egui 0.38 的 DragValue 把 ResizeHorizontal 光标写死在内部，没有开关；这几个数字
/// 实际是拿来打的，不是拿来拖的，所以 add 完把光标临时改回文本插入符（0.38 没有
/// 更优雅的出口，覆盖输出光标是当前帧内可靠的做法）。
fn drag_value_no_arrows(
    ui: &mut egui::Ui,
    size: [f32; 2],
    value: egui::DragValue<'_>,
) -> egui::Response {
    let response = ui.add_sized(size, value);
    if response.hovered() && !response.dragged() {
        ui.output_mut(|o| o.cursor_icon = egui::CursorIcon::Text);
    }
    response
}

/// 对话框整份字号比界面其他地方大一档，读起来不用眯眼。只影响这个子树。
fn bump_text_sizes(ui: &mut egui::Ui) {
    let style = ui.style_mut();
    for (text_style, size) in [
        (egui::TextStyle::Small, theme::size::DIALOG_SMALL),
        (egui::TextStyle::Body, theme::size::DIALOG_BODY),
        (egui::TextStyle::Button, theme::size::DIALOG_BODY),
        (egui::TextStyle::Heading, theme::size::HEADLINE),
    ] {
        style
            .text_styles
            .insert(text_style, egui::FontId::proportional(size));
    }
}

/// 这个尺寸是不是列表里的常用分辨率。
fn preset_of(width: u32, height: u32) -> Option<(u32, u32)> {
    RESOLUTIONS
        .into_iter()
        .find(|(w, h)| *w == width && *h == height)
}

/// 分辨率下拉上那行字：列表之外的尺寸自己会说明是自定义。
fn resolution_label(width: u32, height: u32) -> String {
    if preset_of(width, height).is_some() {
        format!("{width} × {height}")
    } else {
        format!("自定义 {width} × {height}")
    }
}

/// 显示模式的名字，分段选择器和底部那条汇总共用一份。
fn display_mode_label(mode: DisplayMode) -> &'static str {
    match mode {
        DisplayMode::Dynamic => "动态分辨率",
        DisplayMode::Fit => "拉伸",
        DisplayMode::Scroll => "滚动条",
    }
}

/// 颜色深度的名字。RDP 的三种都给了中文说法，别的值只报数字（保存时会被校验挡掉）。
fn color_depth_label(depth: u32) -> String {
    let name = match depth {
        32 => "真彩色",
        24 => "增强色",
        16 => "高彩色",
        _ => return format!("{depth} 位"),
    };
    format!("{depth} 位（{name}）")
}

/// 右栏底部那条汇总：三个选择并成一行，保存前不用再扫一遍表单。
fn summary_text(mode: DisplayMode, width: u32, height: u32, depth: u32) -> String {
    format!(
        "{} · 小窗口 {}×{} · {} 位",
        display_mode_label(mode),
        width,
        height,
        depth
    )
}

pub fn show(app: &mut App, ctx: &egui::Context) {
    let Some(mut dialog) = app.host_dialog.take() else {
        return;
    };

    let title = if dialog.original_id.is_some() {
        "编辑远程主机"
    } else {
        "添加远程主机"
    };
    let mut open = true;
    let mut action = Action::None;

    // 顶部横幅自己画（图标 + 标题 + 关闭），所以关掉系统标题栏；窗口移动交给横幅。
    // default_size 给成内容的实际大小：anchor 靠「记忆尺寸」居中，首帧估算越准，
    // 打开的那一瞬间就越正。
    let window = egui::Window::new(title)
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .movable(false)
        .title_bar(false)
        .default_size([LEFT + RIGHT + GUTTER + 32.0, 860.0])
        .anchor(
            egui::Align2::CENTER_CENTER,
            dialog.anchor_offset.unwrap_or_default(),
        );
    window.show(ctx, |ui| {
        form(ui, &mut dialog, &mut action, title);
    });

    match action {
        Action::Save | Action::SaveAndConnect => {
            let connect = matches!(action, Action::SaveAndConnect);
            // 校验失败：保留窗口并显示错误；成功时 commit 已经把窗口关掉了。
            if let Err(error) = commit(app, &mut dialog) {
                dialog.error = Some(error);
                app.host_dialog = Some(dialog);
            } else if connect {
                let id = dialog.profile.id.clone();
                app.connect_host(&id);
            }
        }
        // 取消 / 关闭：直接丢弃对话框状态。
        Action::Cancel => {}
        Action::None => {
            if open {
                app.host_dialog = Some(dialog);
            }
        }
    }
}

enum Action {
    None,
    Save,
    SaveAndConnect,
    Cancel,
}

fn form(ui: &mut egui::Ui, dialog: &mut HostDialog, action: &mut Action, title: &str) {
    bump_text_sizes(ui);
    header(ui, title, dialog, action);
    divider(ui);
    ui.add_space(16.0);

    ui.horizontal_top(|ui| {
        ui.vertical(|ui| connection_column(ui, dialog));
        ui.add_space(GUTTER);
        ui.vertical(|ui| display_column(ui, dialog));
    });

    divider(ui);
    ui.add_space(12.0);
    if let Some(error) = &dialog.error {
        ui.label(egui::RichText::new(error).color(theme::DANGER));
        ui.add_space(8.0);
    }
    // 右下角三个动作，主操作「保存并连接」贴最右：填完表单最常见的是立刻连上去。
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        if ui
            .add(
                egui::Button::new(
                    egui::RichText::new("保存并连接")
                        .strong()
                        .family(theme::bold_family())
                        .color(theme::BG),
                )
                .min_size(egui::vec2(146.0, 38.0))
                .fill(theme::ACCENT),
            )
            .clicked()
        {
            *action = Action::SaveAndConnect;
        }
        if ui
            .add(egui::Button::new("保存").min_size(egui::vec2(92.0, 38.0)))
            .clicked()
        {
            *action = Action::Save;
        }
        if ui
            .add(
                egui::Button::new(egui::RichText::new("取消").color(theme::TEXT_DIM))
                    .min_size(egui::vec2(92.0, 38.0)),
            )
            .clicked()
        {
            *action = Action::Cancel;
        }
    });
}

/// 顶部横幅：图标 + 标题 + 副标题 + 关闭。整块可以拖着窗口走（系统标题栏关掉了）。
fn header(ui: &mut egui::Ui, title: &str, dialog: &mut HostDialog, action: &mut Action) {
    let (rect, response) = ui.allocate_at_least(
        egui::vec2(ui.available_width(), 74.0),
        egui::Sense::click_and_drag(),
    );
    if response.dragged() {
        // 拖动量累加进「相对正中的偏移」；anchor 每帧按真实尺寸重新居中，窗口跟着手走。
        let mut offset = dialog.anchor_offset.unwrap_or_default();
        offset += response.drag_delta();
        dialog.anchor_offset = Some(offset);
    }

    // 图标自己画一只小显示器：egui 自带的字体没有这类符号，用字形会掉成豆腐块。
    let stroke = egui::Stroke::new(1.8, theme::ACCENT);
    let badge = egui::Rect::from_min_size(
        egui::pos2(rect.left() + 2.0, rect.center().y - 24.0),
        egui::vec2(48.0, 48.0),
    );
    let screen = egui::Rect::from_min_max(
        egui::pos2(badge.left() + 11.0, badge.top() + 12.0),
        egui::pos2(badge.right() - 11.0, badge.bottom() - 17.0),
    );
    let stand_y = badge.bottom() - 9.0;
    ui.painter()
        .rect_filled(badge, 13.0, theme::ACCENT.linear_multiply(0.16));
    ui.painter()
        .rect_stroke(screen, 3.0, stroke, egui::StrokeKind::Inside);
    ui.painter().add(egui::Shape::line_segment(
        [
            egui::pos2(badge.center().x, screen.bottom()),
            egui::pos2(badge.center().x, stand_y),
        ],
        stroke,
    ));
    ui.painter().add(egui::Shape::line_segment(
        [
            egui::pos2(badge.center().x - 6.0, stand_y),
            egui::pos2(badge.center().x + 6.0, stand_y),
        ],
        stroke,
    ));

    // 关闭按钮：整块横幅是拖动区，只有这一小块算点击。
    let close = egui::Rect::from_min_size(
        egui::pos2(rect.right() - 34.0, rect.center().y - 14.0),
        egui::vec2(28.0, 28.0),
    );
    let hovered = ui
        .input(|input| input.pointer.hover_pos())
        .is_some_and(|pos| close.contains(pos));
    let cross = close.shrink(9.0);
    let line = egui::Stroke::new(
        1.8,
        if hovered {
            theme::TEXT
        } else {
            theme::TEXT_DIM
        },
    );
    if hovered {
        ui.painter().rect_filled(close, 7.0, theme::SURFACE_2);
    }
    ui.painter().add(egui::Shape::line_segment(
        [cross.left_top(), cross.right_bottom()],
        line,
    ));
    ui.painter().add(egui::Shape::line_segment(
        [cross.right_top(), cross.left_bottom()],
        line,
    ));
    let close_id = ui.scope_id().with("host-close");
    if ui.interact(close, close_id, egui::Sense::click()).clicked() {
        *action = Action::Cancel;
    }

    let mut head = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    head.add_space(badge.right() + 16.0 - rect.left());
    head.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 3.0;
        ui.label(
            egui::RichText::new(title)
                .strong()
                .family(theme::bold_family())
                .size(theme::size::HEADLINE)
                .color(theme::TEXT),
        );
        ui.label(
            egui::RichText::new("填写远程主机的连接信息")
                .size(theme::size::SUBHEAD)
                .color(theme::TEXT_DIM),
        );
    });
}

/// 一条横贯对话框的分隔线：横幅与内容、内容与底部按钮之间各一条。
fn divider(ui: &mut egui::Ui) {
    let rect = egui::Rect::from_min_size(
        ui.available_rect_before_wrap().min,
        egui::vec2(ui.available_width(), 1.0),
    );
    ui.painter().rect_filled(rect, 0.0, theme::BORDER_SOFT);
    ui.advance_cursor_after_rect(rect);
}

/// 标签在上、控件在下的一条字段。
fn field<T>(ui: &mut egui::Ui, label: &str, content: impl FnOnce(&mut egui::Ui) -> T) -> T {
    ui.label(
        egui::RichText::new(label)
            .size(theme::size::SUBHEAD)
            .color(theme::TEXT_DIM),
    );
    ui.add_space(5.0);
    let out = content(ui);
    ui.add_space(16.0);
    out
}

/// 控件下面那行解释，比字段矮一级。
fn helper(ui: &mut egui::Ui, text: &str) {
    ui.label(
        egui::RichText::new(text)
            .size(theme::size::BODY)
            .color(theme::TEXT_FAINT),
    );
    ui.add_space(16.0);
}

/// 左栏：连到哪台机器、用什么账号连。
fn connection_column(ui: &mut egui::Ui, dialog: &mut HostDialog) {
    ui.set_width(LEFT);
    ui.spacing_mut().item_spacing.x = 14.0;

    field(ui, "快速填入", |ui| {
        ui.horizontal(|ui| {
            let response = ui.add(
                egui::TextEdit::singleline(&mut dialog.quick_fill)
                    .hint_text("名称 IP地址 用户名 密码")
                    .margin(input_margin())
                    .desired_width(LEFT - 84.0),
            );
            let enter =
                response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
            if ui
                .add(egui::Button::new("填入").min_size(egui::vec2(64.0, 34.0)))
                .clicked()
                || enter
            {
                apply_quick_fill(dialog);
            }
        });
    });

    field(ui, "名称", |ui| {
        ui.add(
            egui::TextEdit::singleline(&mut dialog.profile.name)
                .hint_text("例如：财务-VM01")
                .margin(input_margin())
                .desired_width(LEFT),
        );
    });

    // 主机和端口本来就是一件事，放一行；用户名和密码同理。每格都要自己套一个竖排，
    // 否则 field() 的「标签在上」会被外层横排成「标签在左」。
    ui.horizontal_top(|ui| {
        ui.vertical(|ui| {
            field(ui, "主机 / IP 地址", |ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut dialog.profile.host)
                        .hint_text("例如：192.168.10.21 或 vm01.local")
                        .margin(input_margin())
                        .desired_width(286.0),
                );
            });
        });
        ui.add_space(14.0);
        ui.vertical(|ui| {
            field(ui, "端口", |ui| {
                drag_value_no_arrows(
                    ui,
                    [92.0, 34.0],
                    egui::DragValue::new(&mut dialog.profile.port)
                        .range(1..=65535)
                        .speed(1),
                );
            });
        });
    });

    field(ui, "用户名", |ui| {
        ui.add(
            egui::TextEdit::singleline(&mut dialog.profile.username)
                .hint_text("例如：Administrator")
                .margin(input_margin())
                .desired_width(286.0),
        );
    });

    // 密码放在用户名正下方：两个字段左缘对齐，填表不用跨列扫视。默认打码，
    // 旁边给个「显示 / 隐藏」：抄密码时不用靠猜。
    let hidden = !dialog.show_password;
    let toggle = if hidden { "显示" } else { "隐藏" };
    field(ui, "密码", |ui| {
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut dialog.profile.password)
                    .password(hidden)
                    .hint_text("留空则手动输入")
                    .margin(input_margin())
                    .desired_width(220.0),
            );
            if ui.small(toggle).clicked() {
                dialog.show_password = hidden;
            }
        });
    });

    ui.label(
        egui::RichText::new("密码使用 Windows DPAPI（当前用户）加密后保存在本机，不会以明文写盘。")
            .size(theme::size::BODY)
            .color(theme::TEXT_FAINT),
    );
}

/// 右栏：这一路的画面怎么显示。
fn display_column(ui: &mut egui::Ui, dialog: &mut HostDialog) {
    ui.set_width(RIGHT);
    theme::section(ui, "显示设置");
    ui.add_space(12.0);

    field(ui, "屏幕大小模式", |ui| {
        mode_picker(ui, dialog);
    });
    helper(
        ui,
        "动态分辨率：小窗口用下方分辨率，放大后自动适配窗口；拉伸：固定分辨率拉伸填满。",
    );

    field(ui, "小窗口分辨率", |ui| {
        egui::ComboBox::from_id_salt("host-resolution")
            .selected_text(resolution_label(
                dialog.profile.desktop_width,
                dialog.profile.desktop_height,
            ))
            .width(RIGHT)
            .show_ui(ui, |ui| {
                for (width, height) in RESOLUTIONS {
                    let picked = dialog.profile.desktop_width == width
                        && dialog.profile.desktop_height == height;
                    if ui
                        .selectable_label(picked, format!("{width} × {height}"))
                        .clicked()
                    {
                        dialog.profile.desktop_width = width;
                        dialog.profile.desktop_height = height;
                    }
                }
            });
    });

    // 下拉只是快捷方式，宽和高一直可以直接改：改成列表外的数，上面那行自己会变成「自定义」。
    field(ui, "自定义宽高", |ui| {
        ui.horizontal(|ui| {
            drag_value_no_arrows(
                ui,
                [112.0, 34.0],
                egui::DragValue::new(&mut dialog.profile.desktop_width)
                    .range(MIN_WIDTH..=MAX_WIDTH)
                    .speed(1),
            );
            ui.label(egui::RichText::new("×").color(theme::TEXT_FAINT));
            drag_value_no_arrows(
                ui,
                [112.0, 34.0],
                egui::DragValue::new(&mut dialog.profile.desktop_height)
                    .range(MIN_HEIGHT..=MAX_HEIGHT)
                    .speed(1),
            );
            ui.label(
                egui::RichText::new("像素")
                    .size(theme::size::BODY)
                    .color(theme::TEXT_FAINT),
            );
        });
    });

    field(ui, "颜色深度", |ui| {
        egui::ComboBox::from_id_salt("host-color-depth")
            .selected_text(color_depth_label(dialog.profile.color_depth))
            .width(RIGHT)
            .show_ui(ui, |ui| {
                for depth in COLOR_DEPTHS {
                    ui.selectable_value(
                        &mut dialog.profile.color_depth,
                        depth,
                        color_depth_label(depth),
                    );
                }
            });
    });
    helper(
        ui,
        "颜色深度的上限：设置里的画质要用更高的色深时，按这里的来。",
    );

    field(ui, "其他显示设置", |ui| {
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 9.0;
            theme::checkbox_with_state(
                ui,
                &mut dialog.profile.show_connection_bar,
                "显示顶部连接栏",
            );
            theme::checkbox_with_state(ui, &mut dialog.profile.start_focused, "启动时自动放大查看");
        });
    });

    let band = egui::Frame::NONE
        .fill(theme::SURFACE_2)
        .corner_radius(9.0)
        .inner_margin(egui::Margin::symmetric(12, 10));
    band.show(ui, |ui| {
        ui.label(
            egui::RichText::new(summary_text(
                dialog.profile.display_mode,
                dialog.profile.desktop_width,
                dialog.profile.desktop_height,
                dialog.profile.color_depth,
            ))
            .size(theme::size::DIALOG_SMALL)
            .color(theme::TEXT_DIM),
        );
    });
}

/// 三段等宽的模式选择器：选中那段填成主色，当前模式一眼看得出来。
fn mode_picker(ui: &mut egui::Ui, dialog: &mut HostDialog) {
    let modes = [
        (DisplayMode::Dynamic, "动态分辨率"),
        (DisplayMode::Fit, "拉伸"),
        (DisplayMode::Scroll, "滚动条"),
    ];
    let gap = 5.0;
    let item = (RIGHT - gap * (modes.len() as f32 - 1.0)) / modes.len() as f32;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        for (mode, text) in modes {
            let picked = dialog.profile.display_mode == mode;
            let button = egui::Button::new(egui::RichText::new(text).color(if picked {
                theme::BG
            } else {
                theme::TEXT_DIM
            }))
            .min_size(egui::vec2(item, 34.0))
            .fill(if picked {
                theme::ACCENT
            } else {
                theme::SURFACE_2
            });
            if ui.add(button).clicked() {
                dialog.profile.display_mode = mode;
            }
        }
    });
}

/// 把「名称 IP 用户名 密码」拆进表单字段（分隔符与 C# 版一致：空白 / 制表符 / 逗号 / 分号）。
fn apply_quick_fill(dialog: &mut HostDialog) {
    let raw = dialog.quick_fill.trim();
    if raw.is_empty() {
        dialog.error = Some("请粘贴或输入：名称 IP地址 用户名 密码".into());
        return;
    }
    let normalized = raw.replace(['\t', ',', ';'], " ");
    let parts: Vec<&str> = normalized.split_whitespace().collect();
    if parts.len() < 2 {
        dialog.error = Some("格式错误，请使用：名称 IP地址 用户名 密码".into());
        return;
    }

    let mut host = parts[1].to_string();
    let mut port = dialog.profile.port;
    if let Some(colon) = host.rfind(':') {
        if colon > 0 && host.find(':') == Some(colon) {
            if let Ok(embedded) = host[colon + 1..].parse::<u32>() {
                host.truncate(colon);
                port = embedded;
            }
        }
    }

    dialog.profile.name = parts[0].to_string();
    dialog.profile.host = host;
    dialog.profile.port = port;
    dialog.profile.username = parts.get(2).copied().unwrap_or_default().to_string();
    dialog.profile.password = if parts.len() > 3 {
        parts[3..].join(" ")
    } else {
        String::new()
    };
    dialog.quick_fill.clear();
    dialog.error = None;
}

/// 校验并写回 `app.data.profiles`，随后走统一保存入口。
fn commit(app: &mut App, dialog: &mut HostDialog) -> Result<(), String> {
    let name = dialog.profile.name.trim().to_string();
    let mut host = rdp_wall_core::csv::normalize_host(&dialog.profile.host);
    let mut port = dialog.profile.port;

    // 主机里带的端口优先（与 C# 一致）。
    if let Some(separator) = host.rfind(':') {
        if separator > 0 && host.find(':') == Some(separator) && !host.contains(']') {
            if let Ok(embedded) = host[separator + 1..].parse::<u32>() {
                host.truncate(separator);
                port = embedded;
            }
        }
    }

    if name.is_empty() {
        return Err("请填写主机名称。".into());
    }
    if host.is_empty() {
        return Err("请填写主机 IP 地址或主机名。".into());
    }
    if host.contains(' ') || host.contains('/') {
        return Err("主机地址格式不正确，请勿包含空格或路径。".into());
    }
    if !(1..=65535).contains(&port) {
        return Err("端口必须在 1-65535 之间。".into());
    }
    if !(MIN_WIDTH..=MAX_WIDTH).contains(&dialog.profile.desktop_width) {
        return Err(format!(
            "自定义分辨率宽度必须在 {MIN_WIDTH}-{MAX_WIDTH} 像素之间。"
        ));
    }
    if !(MIN_HEIGHT..=MAX_HEIGHT).contains(&dialog.profile.desktop_height) {
        return Err(format!(
            "自定义分辨率高度必须在 {MIN_HEIGHT}-{MAX_HEIGHT} 像素之间。"
        ));
    }
    if !COLOR_DEPTHS.contains(&dialog.profile.color_depth) {
        return Err("颜色深度只能是 16 / 24 / 32 位。".into());
    }

    let mut profile = dialog.profile.clone();
    profile.name = name;
    profile.host = host;
    profile.port = port;
    // 用户重新输入了密码：旧密文不再保留（否则存储层会继续沿用解不开的旧密文）。
    if !profile.password.is_empty() {
        profile.password_unavailable = false;
    }

    match &dialog.original_id {
        Some(original_id) => {
            let Some(slot) = app
                .data
                .profiles
                .iter_mut()
                .find(|existing| existing.id == *original_id)
            else {
                return Err("要编辑的主机已不存在。".into());
            };
            *slot = profile.clone();
        }
        None => {
            if app
                .data
                .profiles
                .iter()
                .any(|existing| existing.id == profile.id)
            {
                return Err("该主机已存在，未重复添加。".into());
            }
            app.data.profiles.push(profile.clone());
        }
    }

    app.selected = Some(profile.id.clone());
    app.dirty = true;
    sidebar::persist(app);
    if !app.dirty {
        let verb = if dialog.original_id.is_some() {
            "已更新并保存主机"
        } else {
            "已添加并保存主机"
        };
        app.status = format!("{verb}「{}」", profile.display_name());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_size_is_one_of_the_presets() {
        let profile = RdpProfile::default();
        assert_eq!(
            preset_of(profile.desktop_width, profile.desktop_height),
            Some((profile.desktop_width, profile.desktop_height))
        );
    }

    #[test]
    fn every_preset_passes_the_save_validation() {
        // 下拉里点得到的尺寸，保存时不该被校验挡回去。
        for (width, height) in RESOLUTIONS {
            assert!(
                (MIN_WIDTH..=MAX_WIDTH).contains(&width)
                    && (MIN_HEIGHT..=MAX_HEIGHT).contains(&height),
                "{width}×{height} 存不下来"
            );
        }
    }

    #[test]
    fn a_size_off_the_list_is_not_a_preset() {
        assert_eq!(preset_of(1440, 900), None);
        assert_eq!(preset_of(1366, 768), Some((1366, 768)));
    }

    #[test]
    fn the_combo_says_which_size_is_custom() {
        assert_eq!(resolution_label(1920, 1080), "1920 × 1080");
        assert_eq!(resolution_label(1440, 900), "自定义 1440 × 900");
    }

    #[test]
    fn every_display_mode_has_a_name() {
        assert_eq!(display_mode_label(DisplayMode::Dynamic), "动态分辨率");
        assert_eq!(display_mode_label(DisplayMode::Fit), "拉伸");
        assert_eq!(display_mode_label(DisplayMode::Scroll), "滚动条");
    }

    #[test]
    fn every_color_depth_has_a_name() {
        assert_eq!(color_depth_label(32), "32 位（真彩色）");
        assert_eq!(color_depth_label(24), "24 位（增强色）");
        assert_eq!(color_depth_label(16), "16 位（高彩色）");
        // 校验会挡掉别的值，这里也不能 panic。
        assert_eq!(color_depth_label(15), "15 位");
    }

    #[test]
    fn the_summary_line_reads_the_three_choices() {
        assert_eq!(
            summary_text(DisplayMode::Dynamic, 1920, 1080, 32),
            "动态分辨率 · 小窗口 1920×1080 · 32 位"
        );
        assert_eq!(
            summary_text(DisplayMode::Scroll, 1440, 900, 16),
            "滚动条 · 小窗口 1440×900 · 16 位"
        );
    }
}
