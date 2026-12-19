use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui;
use rdp_wall_core::model::DisplayMode;
use rdp_wall_rdp::SessionStatus;
use rdp_wall_rdp::command::SessionCommand;
use rdp_wall_rdp::input::{DesktopSize, PointerButton, PointerEvent, Viewport};
use rdp_wall_rdp::stats::SessionStats;
use rdp_wall_rdp::stats::Timing;

use crate::app::App;
use crate::input_map;
use crate::layout::{self, TileLayout, compute_tile_layout};
use crate::live;
use crate::sidebar;
use crate::theme;

/// 格子之间的间距（px）。
const GAP: f32 = 12.0;
/// 格子标题栏高度（px）。
const HEADER_HEIGHT: f32 = 40.0;
/// 每行数量允许的范围（与 `AppSettings::normalize` 一致）。
const MIN_COLUMNS: u32 = 1;
const MAX_COLUMNS: u32 = 20;
/// 可选比例。
const RATIOS: [&str; 2] = ["16:9", "4:3"];
/// 放大视图标题行里「键盘现在发给谁」那句话的位置宽度。
const KEYBOARD_HINT_WIDTH: f32 = 214.0;
/// 放大视图标题行里每个指标列的宽度；定宽让数值变化时后面的列不左右跳。
const FIELD_WIDTH: f32 = 90.0;

/// 画面整块用白色描边：纹理本身就是远程画面，不该再叠任何色调。
const IMAGE_TINT: egui::Color32 = egui::Color32::WHITE;
/// 完整覆盖一张纹理的 UV。
const FULL_UV: egui::Rect = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));

/// 指针事件的归属规则：屏幕墙和放大视图对「滚轮」「右键」的处理不一样。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PointerRules {
    /// 滚轮发给远端还是留给本地。屏幕墙里滚轮是网格自己在翻页，不能抢。
    wheel: bool,
    /// 右键发给远端还是留给本地。屏幕墙里：画面区右键发给远端（远端的右键菜单），
    /// 标题栏右键留给本地菜单。
    secondary: bool,
}

/// 放大视图里整块画面都是远端的。
const FOCUS_RULES: PointerRules = PointerRules {
    wheel: true,
    secondary: true,
};

/// 屏幕墙里：移动与左/中/侧键照旧，右键也转发（画面区右键 → 远端自己的菜单）；
/// 滚轮仍留在本地翻网格。
const GRID_RULES: PointerRules = PointerRules {
    wheel: false,
    secondary: true,
};

/// 绘制屏幕墙：工具栏 + 可滚动的格子网格（每格一路远程画面）。
///
/// 选中一格之后，鼠标停在这格的画面上就能直接操作远端，不必先放大。
/// 从桌面拖文件进来交给「选中的那一台」（winit 拖拽期间不透传坐标，落点量不到）：
/// 文件写进本地剪贴板、向那一路通告，再代发 Ctrl+V。
pub fn show(app: &mut App, ui: &mut egui::Ui) {
    let operating = operating_target(app, ui.ctx());
    let drops = take_dropped_files(ui.ctx());
    egui::CentralPanel::default()
        .frame(egui::Frame::central_panel(ui.style()).fill(theme::BG))
        .show(ui, |ui| {
            toolbar(ui, app);
            // winit 的 DragOver 不给坐标，拖拽全程 egui 的光标都停在进入窗口前的旧位置：
            // 落点命中只配当兜底，优先送给「选中的那台」，状态栏写明送给了谁。
            let drop_pos = ui
                .ctx()
                .input(|input| input.pointer.hover_pos())
                .filter(|_| !drops.is_empty());
            let hit = grid(ui, app, operating.as_deref(), drop_pos);
            if !drops.is_empty() {
                let modals = modals_open(app, ui.ctx());
                let target = app.selected.clone().or(hit);
                match target {
                    Some(host) => hand_off_files(app, &host, drops, ui.ctx(), !modals),
                    None => {
                        app.status = "没有接收方：先点选一格主机，再把文件拖进来。".into();
                    }
                }
            }
            // 手还悬在窗口上方：松手前就把「这一批会送给谁」讲清楚，也是拖拽事件确实
            // 进了窗口的证据。
            let hovering = ui.ctx().input(|input| input.raw.hovered_files.len());
            if hovering > 0 {
                let text = match app.selected.as_deref() {
                    Some(id) => format!(
                        "松开：把 {hovering} 个文件复制给「{}」",
                        app.display_name_of(id)
                    ),
                    None => {
                        format!("拖入了 {hovering} 个文件 —— 先选中一台主机，再松手")
                    }
                };
                paint_drop_banner(ui, &text);
            }
        });
}

/// 对话框 / 弹窗是否盖在屏幕墙上：这些点击与拖拽可能本来就是冲弹窗去的。
fn modals_open(app: &App, ctx: &egui::Context) -> bool {
    app.host_dialog.is_some()
        || app.confirm_delete.is_some()
        || app.bulk_dialog.is_some()
        || app.settings_open
        || egui::Popup::is_any_open(ctx)
}

/// 屏幕墙里「鼠标即操作」是哪一台：上一帧选中的那格。
///
/// 对话框或格子菜单开着时返回 `None`：那些点击属于弹窗，顺手发到远端桌面上会点错东西。
fn operating_target(app: &App, ctx: &egui::Context) -> Option<String> {
    if modals_open(app, ctx) {
        return None;
    }
    app.selected.clone()
}

/// 鼠标停在画面里的那一格。移出画面这一刻要让会话放开按住的键鼠，否则远端会卡在拖拽状态。
fn note_pointer_picture(app: &mut App, on_picture: Option<&str>) {
    let previous = app.pointer_on.take();
    if let Some(host_id) = previous.as_deref() {
        if Some(host_id) != on_picture {
            app.live
                .send(host_id, SessionCommand::Pointer(PointerEvent::Left));
        }
    }
    app.pointer_on = on_picture.map(str::to_owned);
}

/// 鼠标指针当前是否落在某个矩形里。
fn pointer_inside(ctx: &egui::Context, rect: egui::Rect) -> bool {
    ctx.input(|input| input.pointer.hover_pos())
        .is_some_and(|pos| rect.contains(pos))
}

/// 拖拽交接之后到代发 Ctrl+V 之间的等待。文件组要等会话的下一个剪贴板节拍（最长 100ms）
/// 通告给远端，再走一个网络来回才被远端 rdpclip 缓存；按得太早，远端粘到的还是上一份剪贴板。
pub const DROP_PASTE_DELAY: Duration = Duration::from_millis(600);

/// 把这一帧被拖进窗口的文件取走（winit 每个文件一条事件，路径是绝对路径）。
///
/// 无论用不用都得取：留在事件队列里 egui 每帧都判定「有新东西」，界面会满帧空转。
fn take_dropped_files(ctx: &egui::Context) -> Vec<PathBuf> {
    ctx.input_mut(|input| {
        std::mem::take(&mut input.raw.dropped_files)
            .iter()
            .map(|file| file.path().to_path_buf())
            .collect()
    })
}

/// 拖到格子上 = 复制文件到那一台：写进本地剪贴板（CF_HDROP），会话在下一个剪贴板节拍
/// （最长 100ms）向远端通告文件组；`auto_paste` 为真时再等 [`DROP_PASTE_DELAY`] 代发一个 Ctrl+V。
/// 弹窗开着时不代发——那一下按键可能本该落在弹窗里。
fn hand_off_files(
    app: &mut App,
    host_id: &str,
    paths: Vec<PathBuf>,
    ctx: &egui::Context,
    auto_paste: bool,
) {
    // v1 只转发普通文件：文件夹要额外的子流协议，混进来时明确告诉用户被跳过了。
    let files: Vec<PathBuf> = paths.into_iter().filter(|path| path.is_file()).collect();
    if files.is_empty() {
        app.status = "拖进来的没有普通文件：v1 只转发文件，文件夹暂不复制。".into();
        return;
    }
    let name = app.display_name_of(host_id);
    let result = rdp_wall_rdp::publish_files_to_clipboard(&files);
    // 每一步都落一行 app.log：真机上「到底走到哪一步」只有日志说得清。
    rdp_wall_core::log::write(
        app.store.directory(),
        &format!(
            "拖入文件 {} 个 → 「{name}」：{}",
            files.len(),
            match &result {
                Ok(()) => "已写入本地剪贴板".to_owned(),
                Err(error) => format!("写剪贴板失败：{error}"),
            }
        ),
    );
    match result {
        Ok(()) => {
            let connected = matches!(
                app.live.status(host_id),
                Some(SessionStatus::Connected { .. })
            );
            if auto_paste && connected {
                // 连拖两台时以最后一次为准：剪贴板里也已经是最后这一批了。
                app.drop_paste = Some((host_id.to_owned(), Instant::now() + DROP_PASTE_DELAY));
                ctx.request_repaint_after(DROP_PASTE_DELAY);
                app.status = format!("{} 个文件已复制，正粘贴到「{name}」", files.len());
            } else if connected {
                app.status = format!(
                    "{} 个文件已复制；「{name}」画面里按 Ctrl+V 即可粘贴",
                    files.len()
                );
            } else {
                app.status = format!(
                    "{} 个文件已复制到本地剪贴板；「{name}」连接后可在远端粘贴",
                    files.len()
                );
            }
        }
        Err(error) => {
            app.status = format!("写入剪贴板失败：{error}；可在本机 Ctrl+C 后再试");
        }
    }
}

/// 放大视图：顶部「返回屏幕墙」条 + 主机标题 + 这一路的远程画面。
///
/// 只画 [`App::focus`] 里记录的那一台主机，屏幕墙在放大期间完全不绘制，因此不可能同时出现两台
/// 主机的画面。鼠标事件按画面所在区域转发，键盘只在画面拿到焦点后才转发（点一下画面即接管键盘）。
pub fn show_focused(app: &mut App, ui: &mut egui::Ui) {
    // 放大视图里整个中央区域就是这一台主机的：拖进来的文件不必挑落点。
    // 必须放在早退之前——取了不用也行，留着 egui 会满帧要求重绘。
    let drops = take_dropped_files(ui.ctx());
    let Some(id) = app.focus.current().map(str::to_owned) else {
        return;
    };
    let Some(tile) = collect_tiles(app).into_iter().find(|tile| tile.id == id) else {
        return;
    };

    egui::CentralPanel::default()
        .frame(egui::Frame::central_panel(ui.style()).fill(theme::BG))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                if ui.button("← 返回屏幕墙").clicked() {
                    app.exit_focus();
                }
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new("Esc / F11 也可返回")
                        .size(theme::size::CAPTION)
                        .color(theme::TEXT_FAINT),
                );
            });

            let line = egui::Rect::from_min_size(
                ui.available_rect_before_wrap().min,
                egui::vec2(ui.available_width(), 1.0),
            );
            ui.painter().rect_filled(line, 0.0, theme::BORDER_SOFT);
            ui.advance_cursor_after_rect(line);
            ui.add_space(10.0);

            // 标题行：主机名 → 键盘提示 → 下行/上行/解硬发入上 → 右端 IP 与分辨率。
            // 指标逐列给出最小宽度，换数值时列不左右跳。
            let keyboard_hint = ui
                .horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(&tile.name)
                            .strong()
                            .family(theme::bold_family())
                            .size(theme::size::BRAND)
                            .color(theme::TEXT),
                    );
                    // 「键盘现在发给谁」占的位置：画面有没有焦点要到下面分配完才知道，字留到那时再补。
                    let (keyboard_hint, _) = ui.allocate_exact_size(
                        egui::vec2(KEYBOARD_HINT_WIDTH, 18.0),
                        egui::Sense::hover(),
                    );
                    // 指标列：每项定宽，数值变化时后面的列不跟着挪。
                    if let Some(stats) = tile.stats {
                        let unit =
                            live::BitrateUnit::from_setting(&app.data.settings.bandwidth_unit);
                        for field in live::metrics_fields(&stats, tile.upload, unit) {
                            let (rect, _) = ui.allocate_exact_size(
                                egui::vec2(FIELD_WIDTH, 18.0),
                                egui::Sense::hover(),
                            );
                            ui.painter().text(
                                rect.left_center(),
                                egui::Align2::LEFT_CENTER,
                                field,
                                egui::FontId::monospace(theme::size::CAPTION),
                                theme::TEXT_FAINT,
                            );
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // 指标已放在主机名旁，右侧只留地址与尺寸，不再重复。
                        let details = format!("{}  ·  {}", tile.endpoint, tile.resolution);
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(details)
                                    .monospace()
                                    .size(theme::size::AUX)
                                    .color(theme::TEXT_FAINT),
                            )
                            .selectable(false)
                            .truncate(),
                        );
                    });
                    keyboard_hint
                })
                .inner;
            ui.add_space(10.0);

            let available = ui.available_size_before_wrap();
            let area = egui::vec2(available.x.max(1.0), available.y.max(1.0));
            let (rect, response) = ui.allocate_exact_size(area, egui::Sense::click_and_drag());
            let picture = draw_surface(ui, rect, &tile);
            if picture.is_none() && ui.is_rect_visible(rect) {
                let painter = ui.painter();
                painter.rect_filled(rect, 6.0, theme::SURFACE);
                painter.rect_stroke(
                    rect,
                    6.0,
                    egui::Stroke::new(1.0, theme::BORDER_SOFT),
                    egui::StrokeKind::Inside,
                );
                let placeholder = match &tile.detail {
                    Some(detail) => format!("{}：{}", tile.hint, detail),
                    None => tile.hint.clone(),
                };
                painter.text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    &placeholder,
                    egui::FontId::proportional(theme::size::SUBHEAD),
                    theme::TEXT_FAINT,
                );
            }

            if response.clicked() {
                response.request_focus();
            }
            // 把「键盘在远端手里」这件事告诉 App：全局快捷键据此让位。
            app.keys_on_remote = response.has_focus();
            paint_keyboard_hint(ui, keyboard_hint, app.keys_on_remote);
            if response.has_focus() {
                forward_keyboard(app, &tile.id, ui.ctx());
            }
            if let (Some(desktop), Some(rect)) = (tile.desktop, picture) {
                forward_pointer(app, &tile.id, rect, desktop, ui.ctx(), FOCUS_RULES);
            }
            let inside = picture.is_some_and(|rect| pointer_inside(ui.ctx(), rect));
            note_pointer_picture(app, inside.then_some(tile.id.as_str()));
            request_dynamic_resize(app, &tile, area);
            if !drops.is_empty() {
                let modals = modals_open(app, ui.ctx());
                hand_off_files(app, &tile.id, drops, ui.ctx(), !modals);
            }
            let hovering = ui.ctx().input(|input| input.raw.hovered_files.len());
            if hovering > 0 {
                paint_drop_banner(
                    ui,
                    &format!("松开：把 {hovering} 个文件复制给「{}」", tile.name),
                );
            }
        });
}

fn toolbar(ui: &mut egui::Ui, app: &mut App) {
    let columns = app.data.settings.columns.clamp(MIN_COLUMNS, MAX_COLUMNS);
    let aspect_ratio = app.data.settings.aspect_ratio.clone();

    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("每行数量")
                .size(theme::size::AUX)
                .extra_letter_spacing(theme::size::TRACK)
                .color(theme::TEXT_DIM),
        );
        if ui
            .add_enabled(
                columns > MIN_COLUMNS,
                egui::Button::new("−").min_size(egui::vec2(26.0, 24.0)),
            )
            .clicked()
        {
            set_columns(app, columns - 1);
        }
        ui.label(
            egui::RichText::new(columns.to_string())
                .strong()
                .family(theme::bold_family())
                .size(theme::size::BODY)
                .color(theme::TEXT),
        );
        if ui
            .add_enabled(
                columns < MAX_COLUMNS,
                egui::Button::new("+").min_size(egui::vec2(26.0, 24.0)),
            )
            .clicked()
        {
            set_columns(app, columns + 1);
        }

        ui.add_space(6.0);
        ui.separator();
        ui.add_space(6.0);

        ui.label(
            egui::RichText::new("比例")
                .size(theme::size::AUX)
                .extra_letter_spacing(theme::size::TRACK)
                .color(theme::TEXT_DIM),
        );
        for ratio in RATIOS {
            let selected = aspect_ratio == ratio;
            let text = egui::RichText::new(ratio)
                .monospace()
                .size(theme::size::AUX)
                .color(if selected {
                    theme::ACCENT
                } else {
                    theme::TEXT_DIM
                });
            if ui
                .add(
                    egui::Button::new(text)
                        .selected(selected)
                        .min_size(egui::vec2(48.0, 24.0)),
                )
                .clicked()
                && !selected
            {
                set_aspect_ratio(app, ratio);
            }
        }

        ui.add_space(6.0);
        ui.separator();
        ui.add_space(6.0);

        if ui.button("全部连接").clicked() {
            app.connect_all();
        }
        if ui.button("全部断开").clicked() {
            app.disconnect_all();
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("设置").clicked() {
                app.settings_open = true;
            }
        });
    });

    let line = egui::Rect::from_min_size(
        ui.available_rect_before_wrap().min,
        egui::vec2(ui.available_width(), 1.0),
    );
    ui.painter().rect_filled(line, 0.0, theme::BORDER_SOFT);
    ui.advance_cursor_after_rect(line);
    ui.add_space(8.0);
}

/// 修改每行数量并立即保存（下一帧按新列数重排）。
fn set_columns(app: &mut App, columns: u32) {
    app.data.settings.columns = columns.clamp(MIN_COLUMNS, MAX_COLUMNS);
    save_settings(app, format!("每行 {} 台", app.data.settings.columns));
}

/// 修改比例并立即保存（下一帧按新比例重排）。
fn set_aspect_ratio(app: &mut App, ratio: &str) {
    app.data.settings.aspect_ratio = ratio.to_string();
    save_settings(app, format!("比例 {}", ratio));
}

fn save_settings(app: &mut App, message: String) {
    app.dirty = true;
    sidebar::persist(app);
    // persist() 成功会把 dirty 清零；失败时状态栏里已经是错误信息，不要覆盖。
    if !app.dirty {
        app.status = format!("{message}，已保存");
    }
}

/// 格子渲染所需的快照：先取出数据，避免渲染期间与 `app` 的可变借用冲突。
struct Tile {
    id: String,
    name: String,
    endpoint: String,
    /// 标题栏右侧的尺寸：已连接时是远程实际尺寸，未连接时是配置的桌面尺寸。
    resolution: String,
    dot: egui::Color32,
    picture: Option<egui::TextureHandle>,
    /// 没有画面时在格子里显示的那句话。
    hint: String,
    /// 「连接失败」时另起一行小字显示的原因（其它状态为 `None`）。
    detail: Option<String>,
    /// 远程画面尺寸，鼠标坐标换算要用。
    desktop: Option<(u16, u16)>,
    display_mode: DisplayMode,
    /// 最近一秒的延迟 / 帧率 / 带宽；会话没在跑时没有。
    stats: Option<SessionStats>,
    /// 最近一帧的上屏耗时；会话没在跑时没有。
    upload: Option<Timing>,
    /// 格子里那个连接按钮的文案；不需要按钮时为 `None`。
    connect: Option<&'static str>,
}

fn collect_tiles(app: &App) -> Vec<Tile> {
    app.data
        .profiles
        .iter()
        .map(|profile| {
            let status = app.live.status(&profile.id);
            let picture = app.live.picture(&profile.id).cloned();
            // 坐标换算按真正画出来的纹理尺寸来：动态分辨率改的就是它。
            let desktop = picture
                .as_ref()
                .map(|texture| texture.resolution())
                .map(|size| (size[0] as u16, size[1] as u16));
            // 标题栏显示远程回报的尺寸；还没连上时显示配置里的桌面尺寸。
            let resolution = match status {
                Some(SessionStatus::Connected { width, height }) => (*width, *height),
                _ => (profile.desktop_width as u16, profile.desktop_height as u16),
            };
            let (hint, detail) = hint_for(status);
            // 失败原因前面常带「host:port」——标题栏第二行已经写了地址，这里去掉重复的前缀。
            let detail = detail.map(|text| {
                let prefix = format!("{}:{}", profile.host, profile.port);
                match text.strip_prefix(&prefix).map(str::trim_start) {
                    Some(rest) if !rest.is_empty() => rest.to_owned(),
                    _ => text,
                }
            });
            Tile {
                id: profile.id.clone(),
                name: profile.display_name(),
                endpoint: profile.endpoint(),
                resolution: format!("{}×{}", resolution.0, resolution.1),
                dot: live::status_dot_color(status),
                hint,
                detail,
                desktop,
                display_mode: profile.display_mode,
                stats: app.live.stats(&profile.id).copied(),
                upload: app.live.upload_timing(&profile.id),
                connect: live::connect_label(status),
                picture,
            }
        })
        .collect()
}

/// 没有画面时格子里显示的那句话。
///
/// 连接失败时拆成两段：标题「连接失败」+ 另一行小字的原因（`detail`）——一句话塞不下会折出
/// 「面）」这种孤字换行，很难看，拆开分别排版更好看。
fn hint_for(status: Option<&SessionStatus>) -> (String, Option<String>) {
    match status {
        None => ("未连接".to_owned(), None),
        Some(SessionStatus::Connecting) => ("连接中…".to_owned(), None),
        Some(SessionStatus::Connected { .. }) => ("等待画面…".to_owned(), None),
        Some(SessionStatus::Closed) => ("已结束".to_owned(), None),
        Some(SessionStatus::Failed(detail)) => {
            ("连接失败".to_owned(), Some(detail.message.clone()))
        }
    }
}

/// 标题栏右侧那一块（尺寸 + 指标）该占多宽：按两者中较长串的真实排版宽度量，加左右
/// 余量；左半边至少给圆点和主机名留 96px，再挤就让 truncate 去收尾。
fn measured_right_width(ui: &egui::Ui, metrics: &str, resolution: &str, tile_width: f32) -> f32 {
    let font_id = egui::FontId::monospace(theme::size::CAPTION);
    let painter = ui.painter();
    let width = |text: &str| {
        painter
            .layout_no_wrap(text.to_owned(), font_id.clone(), egui::Color32::WHITE)
            .size()
            .x
    };
    (width(resolution).max(width(metrics)) + 12.0).min((tile_width - 96.0).max(56.0))
}

/// 拖拽悬停提示条：画在中央区域顶部居中。松手前就能确认「这一批会送给谁」，
/// 同时它也是证据——横幅出现了，说明系统的拖拽事件确实进了本窗口。
fn paint_drop_banner(ui: &egui::Ui, text: &str) {
    let painter = ui.painter();
    let galley = painter.layout_no_wrap(
        text.to_owned(),
        egui::FontId::proportional(theme::size::SUBHEAD),
        theme::TEXT,
    );
    let anchor = ui.max_rect();
    let size = galley.size() + egui::vec2(24.0, 14.0);
    let rect = egui::Rect::from_center_size(
        egui::pos2(anchor.center().x, anchor.top() + size.y / 2.0 + 12.0),
        size,
    );
    painter.rect_filled(rect, 8.0, theme::SURFACE_2);
    painter.rect_stroke(
        rect,
        8.0,
        egui::Stroke::new(1.5, theme::ACCENT),
        egui::StrokeKind::Inside,
    );
    painter.galley(rect.min + egui::vec2(12.0, 7.0), galley, theme::TEXT);
}

fn grid(
    ui: &mut egui::Ui,
    app: &mut App,
    operating: Option<&str>,
    drop_pos: Option<egui::Pos2>,
) -> Option<String> {
    let tiles = collect_tiles(app);
    let available = ui.available_size_before_wrap();
    // 纵向滚动条会占掉一点宽度，先预留出来，避免最后一列被裁掉。
    let scroll_bar = ui.spacing().scroll.bar_width + ui.spacing().scroll.bar_inner_margin;
    let layout = compute_tile_layout(
        (available.x - scroll_bar).max(1.0),
        available.y.max(1.0),
        app.data.settings.columns,
        &app.data.settings.aspect_ratio,
        tiles.len(),
        GAP,
        HEADER_HEIGHT,
    );

    let mut pointer_on_picture = false;
    let mut drop_hit: Option<String> = None;
    egui::ScrollArea::vertical()
        .id_salt("wall-grid")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if tiles.is_empty() {
                ui.add_space(24.0);
                ui.label(
                    egui::RichText::new("还没有主机，请在左侧添加或批量导入。")
                        .size(theme::size::BODY)
                        .color(theme::TEXT_FAINT),
                );
                return;
            }
            ui.scope(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(GAP, GAP);
                for row in tiles.chunks(layout.columns as usize) {
                    ui.horizontal(|ui| {
                        for tile in row {
                            pointer_on_picture |= tile_widget(
                                ui,
                                app,
                                tile,
                                &layout,
                                operating,
                                drop_pos,
                                &mut drop_hit,
                            );
                        }
                    });
                }
            });
        });
    // 只有 operating 那一格会返回 true，所以这里直接沿用它的 ID。
    let on_picture = if pointer_on_picture { operating } else { None };
    note_pointer_picture(app, on_picture);
    drop_hit
}

/// 画一格远程画面。返回值：鼠标当前是否正停在这格「可操作」的画面上。
///
/// `drop_pos` 是拖拽交接要命中的光标位置；命中哪一格就把那一格记进 `drop_hit`。
fn tile_widget(
    ui: &mut egui::Ui,
    app: &mut App,
    tile: &Tile,
    layout: &TileLayout,
    operating: Option<&str>,
    drop_pos: Option<egui::Pos2>,
    drop_hit: &mut Option<String>,
) -> bool {
    let size = egui::vec2(layout.tile_width, layout.tile_height);
    // Sense::CLICK（不带 FOCUSABLE）：格子收点击但不抢键盘焦点，
    // 不然选中一格后 Enter / F2 这些快捷键会被 egui 的焦点规则吞掉。
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::CLICK);
    // 拖拽落点按整格算（标题栏也算），差一格就提示重拖太苛刻。
    if drop_hit.is_none() && drop_pos.is_some_and(|pos| rect.contains(pos)) {
        *drop_hit = Some(tile.id.clone());
    }
    let selected = app.selected.as_deref() == Some(tile.id.as_str());
    let operated = operating == Some(tile.id.as_str());
    let mut picture: Option<egui::Rect> = None;
    // 标题栏的矩形：右键菜单只在标题栏上弹（见末尾的 context_menu 条件）。
    let header = egui::Rect::from_min_size(rect.min, egui::vec2(rect.width(), HEADER_HEIGHT));

    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect_filled(rect, 6.0, theme::SURFACE);

        let body = egui::Rect::from_min_max(
            egui::pos2(rect.left(), header.bottom() + 1.0),
            rect.right_bottom(),
        );
        painter.rect_filled(header, 6.0, theme::SURFACE_2);
        // 标题栏与画面之间的一像素分隔线。
        let divider = egui::Rect::from_min_size(
            egui::pos2(rect.left(), header.bottom()),
            egui::vec2(rect.width(), 1.0),
        );
        painter.rect_filled(divider, 0.0, theme::BORDER_SOFT);
        painter.rect_filled(body, 0.0, theme::BG);

        let border_color = if selected {
            theme::ACCENT
        } else if response.hovered() {
            theme::BORDER
        } else {
            theme::BORDER_SOFT
        };
        painter.rect_stroke(
            rect,
            6.0,
            egui::Stroke::new(if selected { 2.0 } else { 1.0 }, border_color),
            egui::StrokeKind::Inside,
        );

        painter.circle_filled(
            egui::pos2(header.left() + 12.0, header.center().y),
            4.0,
            tile.dot,
        );

        // 指标那一行按格子宽度分档：列数开大了三个数挤不下，先砍带宽，再窄就整行不画。
        let unit = live::BitrateUnit::from_setting(&app.data.settings.bandwidth_unit);
        let level = match tile.stats {
            Some(_) => layout::metrics_level(rect.width()),
            None => layout::MetricsLevel::Hidden,
        };
        let metrics = tile
            .stats
            .map(|stats| live::metrics_text(&stats, level, unit))
            .unwrap_or_default();
        // 右侧留位按真实文本量出来的。旧的固定 150px 在 Mbps 下够用，延迟到五位数
        // 或者切到 MB/s 之后就要被截——「网速显示不完整」的根因。
        let right_width = measured_right_width(ui, &metrics, &tile.resolution, rect.width());

        let text_left = header.left() + 24.0;
        let text_rect = egui::Rect::from_min_max(
            egui::pos2(text_left, header.top() + 3.0),
            egui::pos2(
                (header.right() - right_width).max(text_left),
                header.bottom() - 3.0,
            ),
        );
        let mut text_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(text_rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        // 格子里的纵向间距是从外面继承的（那是格子之间的 GAP），标题栏内部要收紧，
        // 否则地址这一行会被压到分隔线下面。
        text_ui.spacing_mut().item_spacing.y = 1.0;
        text_ui.add(
            egui::Label::new(
                egui::RichText::new(&tile.name)
                    .strong()
                    .family(theme::bold_family())
                    .size(theme::size::BODY)
                    .color(theme::TEXT),
            )
            // egui 0.38 的标签默认可选中文本（会感应点击 / 拖动），会把格子的点击抢走。
            .selectable(false)
            .truncate(),
        );
        text_ui.add(
            egui::Label::new(
                egui::RichText::new(&tile.endpoint)
                    .monospace()
                    .size(theme::size::CAPTION)
                    .color(theme::TEXT_FAINT),
            )
            .selectable(false)
            .truncate(),
        );

        let resolution_rect = egui::Rect::from_min_max(
            egui::pos2(header.right() - right_width, header.top() + 3.0),
            egui::pos2(header.right() - 6.0, header.bottom() - 3.0),
        );
        let mut right_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(resolution_rect)
                .layout(egui::Layout::top_down(egui::Align::Max)),
        );
        right_ui.spacing_mut().item_spacing.y = 1.0;
        // 标题栏内侧高 34px：一行尺寸居中的余量，和「尺寸 + 指标」两行的余量不是一个数。
        right_ui.add_space(if metrics.is_empty() { 10.0 } else { 3.0 });
        right_ui.add(
            egui::Label::new(
                egui::RichText::new(&tile.resolution)
                    .monospace()
                    .size(theme::size::CAPTION)
                    .color(theme::TEXT_FAINT),
            )
            .selectable(false)
            .truncate(),
        );
        if !metrics.is_empty() {
            let response = right_ui.add(
                egui::Label::new(
                    egui::RichText::new(&metrics)
                        .monospace()
                        .size(theme::size::CAPTION)
                        .color(theme::TEXT_DIM),
                )
                .selectable(false)
                .truncate(),
            );
            // 屏幕上只有一个带宽数，它是上下行之和；悬停才分得开。
            if let Some(stats) = tile.stats {
                response.on_hover_text(live::metrics_tooltip(&stats, tile.upload, unit));
            }
        }

        // 画面区：有帧就按比例画满，没帧才显示状态文字。
        picture = draw_surface(ui, body, tile);
        if picture.is_none() {
            let mut body_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(body.shrink(4.0))
                    .layout(egui::Layout::top_down(egui::Align::Center)),
            );
            // 一句状态 ≈18px；失败时「标题 + 小字原因 + 按钮」≈86px：居中前先扣掉这一组的高度。
            let group = match (&tile.detail, tile.connect) {
                (Some(_), Some(_)) => 86.0,
                (Some(_), None) => 52.0,
                (None, Some(_)) => 48.0,
                (None, None) => 18.0,
            };
            body_ui.add_space((body.height() / 2.0 - group / 2.0).max(0.0));
            match &tile.detail {
                Some(detail) => {
                    // 失败：第一行「连接失败」用粗体说结论，第二行小字说原因，层次分明不折行。
                    body_ui.add(
                        egui::Label::new(
                            egui::RichText::new(&tile.hint)
                                .strong()
                                .family(theme::bold_family())
                                .size(theme::size::SUBHEAD)
                                .color(theme::TEXT_DIM),
                        )
                        .selectable(false),
                    );
                    body_ui.add_space(4.0);
                    body_ui.add(
                        egui::Label::new(
                            egui::RichText::new(detail)
                                .size(theme::size::CAPTION)
                                .color(theme::TEXT_FAINT),
                        )
                        .selectable(false),
                    );
                }
                None => {
                    body_ui.add(
                        egui::Label::new(
                            egui::RichText::new(&tile.hint)
                                .size(theme::size::SUBHEAD)
                                .color(theme::TEXT_FAINT),
                        )
                        .selectable(false),
                    );
                }
            }
            if let Some(label) = tile.connect {
                body_ui.add_space(6.0);
                // 按钮自己吃掉点击：点它只会发起连接，不会顺带选中或放大这一格。
                if body_ui
                    .add(
                        egui::Button::new(egui::RichText::new(label).size(theme::size::SUBHEAD))
                            .min_size(egui::vec2(64.0, 30.0)),
                    )
                    .clicked()
                {
                    app.connect_host(&tile.id);
                }
            }
        }

        // 操作目标那一格把画面描一圈亮边：屏幕上要能看出左键会发到哪台机器。
        if let (true, Some(picture)) = (operated, picture) {
            ui.painter().rect_stroke(
                picture,
                0.0,
                egui::Stroke::new(2.0, theme::ACCENT),
                egui::StrokeKind::Inside,
            );
        }
    }

    if response.clicked() {
        // 第一次点中这格只是选中它；从下一帧起鼠标就发到这台机器上。
        if !selected {
            app.status = format!(
                "已选中「{}」：鼠标移到画面上即可直接操作，双击标题栏才放大",
                tile.name
            );
        }
        app.selected = Some(tile.id.clone());
    }
    // 双击画面是要发给远端的双击，本地不抢；放大只由双击标题栏（或画面以外的留白）触发。
    let picture_under_pointer = picture.is_some_and(|rect| pointer_inside(ui.ctx(), rect));
    if response.double_clicked() && !picture_under_pointer {
        app.enter_focus(&tile.id);
    }

    let mut pointer_on_picture = false;
    if operated {
        if let (Some(desktop), Some(picture)) = (tile.desktop, picture) {
            forward_pointer(app, &tile.id, picture, desktop, ui.ctx(), GRID_RULES);
            pointer_on_picture = pointer_inside(ui.ctx(), picture);
        }
    }

    // 右键的归属：已选中的格子，画面区右键发给远端（GRID_RULES 放行）——本地菜单只在
    // 标题栏上弹；没选中的格子照旧整格弹本地菜单。
    let on_header = ui
        .ctx()
        .input(|input| input.pointer.hover_pos())
        .is_some_and(|pos| header.contains(pos));
    if !operated || on_header || response.context_menu_opened() {
        response.context_menu(|ui| {
            let label = if app.focus.is_focused(&tile.id) {
                "返回屏幕墙（Esc）"
            } else {
                "放大查看（F11）"
            };
            if ui.button(label).clicked() {
                app.toggle_focus(&tile.id);
                ui.close();
            }
            ui.separator();
            if ui.button("连接（Enter）").clicked() {
                app.connect_host(&tile.id);
                ui.close();
            }
            if ui.button("断开").clicked() {
                app.disconnect_host(&tile.id);
                ui.close();
            }
        });
    }
    pointer_on_picture
}

/// 放大视图标题行里的「键盘现在发给谁」。
///
/// 键盘只在本应用的窗口里有焦点、并且画面被点过之后才发给远端。远端的快捷键没反应，十有八九
/// 是键盘还留在本地——这句话一直摆着，用不着猜。
fn paint_keyboard_hint(ui: &egui::Ui, area: egui::Rect, on_remote: bool) {
    let (text, color) = if on_remote {
        ("键盘已发往远端", theme::SUCCESS)
    } else {
        ("键盘未发往远端 · 点一下画面接管", theme::WARNING)
    };
    let painter = ui.painter();
    painter.circle_filled(egui::pos2(area.left() + 4.0, area.center().y), 3.5, color);
    painter.text(
        egui::pos2(area.left() + 14.0, area.center().y),
        egui::Align2::LEFT_CENTER,
        text,
        egui::FontId::proportional(theme::size::AUX),
        color,
    );
}

/// 按比例画出一路的远程画面，返回实际绘制区域（鼠标坐标要按这块换算）。
///
/// 没有画面时只画背景，返回 `None`。
fn draw_surface(ui: &mut egui::Ui, area: egui::Rect, tile: &Tile) -> Option<egui::Rect> {
    let texture = tile.picture.as_ref()?;
    let size = texture.resolution();
    let (x, y, width, height) = layout::fit_rect(
        size[0] as u32,
        size[1] as u32,
        area.width().max(0.0),
        area.height().max(0.0),
    );
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    let rect = egui::Rect::from_min_size(
        egui::pos2(area.left() + x, area.top() + y),
        egui::vec2(width, height),
    );
    ui.painter().image(texture.id(), rect, FULL_UV, IMAGE_TINT);
    Some(rect)
}

/// 把这一帧的鼠标事件发给这一路会话：只要鼠标在那块画面上就转，不需要先点一下。
fn forward_pointer(
    app: &mut App,
    host_id: &str,
    picture: egui::Rect,
    desktop: (u16, u16),
    ctx: &egui::Context,
    rules: PointerRules,
) {
    let viewport = Viewport {
        draw_width: picture.width(),
        draw_height: picture.height(),
        desktop: DesktopSize {
            width: desktop.0,
            height: desktop.1,
        },
    };
    let events: Vec<egui::Event> = ctx.input(|input| input.events.clone());
    for event in pointer_events(&events, picture, &viewport, rules) {
        app.live.send(host_id, SessionCommand::Pointer(event));
    }
}

/// 把 egui 的原始指针事件翻成要发给某一路的指针事件，只认落在这块画面里的。
///
/// 拆成纯函数是为了能脱离窗口测：按下之前一定要先报坐标（ironrdp 的输入状态机用的是它记住的
/// 那个位置），右键与滚轮归谁则由 `rules` 决定。
fn pointer_events(
    events: &[egui::Event],
    picture: egui::Rect,
    viewport: &Viewport,
    rules: PointerRules,
) -> Vec<PointerEvent> {
    let mut out = Vec::new();
    for event in events {
        match event {
            egui::Event::PointerMoved(position) if picture.contains(*position) => {
                let (x, y) = desktop_point(viewport, picture, *position);
                out.push(PointerEvent::Moved { x, y });
            }
            egui::Event::PointerButton {
                pos,
                button,
                pressed,
                ..
            } if picture.contains(*pos) => {
                if *button == egui::PointerButton::Secondary && !rules.secondary {
                    continue;
                }
                // 先报坐标再报按键：ironrdp 的输入状态机用的是它记住的那个位置。
                let (x, y) = desktop_point(viewport, picture, *pos);
                out.push(PointerEvent::Moved { x, y });
                if let Some(button) = pointer_button(*button) {
                    out.push(PointerEvent::Button {
                        button,
                        pressed: *pressed,
                    });
                }
            }
            egui::Event::MouseWheel { unit, delta, .. } if rules.wheel => {
                let (vertical, amount) = if delta.y.abs() >= delta.x.abs() {
                    (true, delta.y)
                } else {
                    (false, delta.x)
                };
                let notches = input_map::wheel_notches(*unit, amount);
                if notches != 0 {
                    out.push(PointerEvent::Wheel { vertical, notches });
                }
            }
            _ => {}
        }
    }
    out
}

/// 画面在窗口里被居中缩放，坐标换算的原点因此是画面矩形的左上角，不是整个可用区域。
fn desktop_point(viewport: &Viewport, picture: egui::Rect, position: egui::Pos2) -> (u16, u16) {
    viewport.map_position(position.x - picture.left(), position.y - picture.top())
}

fn pointer_button(button: egui::PointerButton) -> Option<PointerButton> {
    match button {
        egui::PointerButton::Primary => Some(PointerButton::Left),
        egui::PointerButton::Secondary => Some(PointerButton::Right),
        egui::PointerButton::Middle => Some(PointerButton::Middle),
        egui::PointerButton::Extra1 => Some(PointerButton::X1),
        egui::PointerButton::Extra2 => Some(PointerButton::X2),
    }
}

/// 键盘事件只有在画面拿到键盘焦点后才转发，免得本地界面还在输东西就发到远端。
///
/// 每个按键都原样发成扫描码，Ctrl+C / X / V 也不例外：组合键到了远端由远端自己解释。
/// egui-winit 内置的「把这些组合键截成本机的复制 / 剪切 / 粘贴」已经关掉（见 `main.rs`）——
/// 它会吞掉原始按键，剪贴板里只有文件时更是什么都不发，远端因此收不到 Ctrl+V。
fn forward_keyboard(app: &mut App, host_id: &str, ctx: &egui::Context) {
    let events: Vec<egui::Event> = ctx.input(|input| input.events.clone());
    for event in events {
        match event {
            egui::Event::Key { key, pressed, .. } => {
                if let Some(event) = input_map::key_event(key, pressed) {
                    app.live.send(host_id, SessionCommand::Keyboard(event));
                }
            }
            egui::Event::Text(text) => {
                for event in input_map::text_events(&text) {
                    app.live.send(host_id, SessionCommand::Keyboard(event));
                }
            }
            _ => {}
        }
    }
}

/// 「动态分辨率」模式下，放大视图的尺寸变化要通知远端。
///
/// 除当前放大的主机外，其他**已连接、且也是动态分辨率**的主机也一并改成同一尺寸：
/// 各路画面保持一样的尺寸后，切回屏幕墙时各格不用再各自缩放一遍。
/// 「只有放大查看时才改远端分辨率」这条规则仍由调用位置保证（屏幕墙里不调用它）。
fn request_dynamic_resize(app: &mut App, tile: &Tile, area: egui::Vec2) {
    let Some((width, height)) = layout::resize_target(tile.display_mode, area.x, area.y) else {
        return;
    };
    app.live
        .request_resize(&tile.id, tile.display_mode, width, height);
    let hosts: Vec<(String, DisplayMode, bool)> = app
        .data
        .profiles
        .iter()
        .map(|profile| {
            let connected = matches!(
                app.live.status(&profile.id),
                Some(SessionStatus::Connected { .. })
            );
            (profile.id.clone(), profile.display_mode, connected)
        })
        .collect();
    let targets = mirror_hosts(&tile.id, &hosts);
    for host_id in targets {
        app.live
            .request_resize(&host_id, DisplayMode::Dynamic, width, height);
    }
}

/// 放大某一台主机时，哪些**其他**主机该跟着改成同一个分辨率。
///
/// 只有「已连接 + 动态分辨率模式」的才跟：没连上的改了也没人收，连接中的发了会打乱
/// 它自己的首次协商，其他显示模式（拉伸/滚动条）本来就不改远端分辨率。
fn mirror_hosts(focus_id: &str, hosts: &[(String, DisplayMode, bool)]) -> Vec<String> {
    hosts
        .iter()
        .filter(|(id, mode, connected)| {
            id != focus_id && *mode == DisplayMode::Dynamic && *connected
        })
        .map(|(id, _, _)| id.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 画面区域 200×100 逻辑像素，对应远程桌面 1280×640：两个轴都是 6.4 倍。
    fn picture() -> egui::Rect {
        egui::Rect::from_min_max(egui::pos2(100.0, 50.0), egui::pos2(300.0, 150.0))
    }

    fn viewport() -> Viewport {
        Viewport {
            draw_width: 200.0,
            draw_height: 100.0,
            desktop: DesktopSize {
                width: 1280,
                height: 640,
            },
        }
    }

    fn button_event(button: egui::PointerButton, pressed: bool, at: egui::Pos2) -> egui::Event {
        egui::Event::PointerButton {
            pos: at,
            button,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn wheel_event(delta: egui::Vec2) -> egui::Event {
        egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta,
            modifiers: egui::Modifiers::NONE,
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
        }
    }

    #[test]
    fn only_connected_dynamic_peers_mirror_the_focused_resolution() {
        let hosts = vec![
            ("focus".to_owned(), DisplayMode::Dynamic, true),
            ("peer-dynamic".to_owned(), DisplayMode::Dynamic, true),
            ("peer-offline".to_owned(), DisplayMode::Dynamic, false),
            ("peer-fit".to_owned(), DisplayMode::Fit, true),
            ("peer-scroll".to_owned(), DisplayMode::Scroll, true),
        ];
        assert_eq!(
            mirror_hosts("focus", &hosts),
            vec!["peer-dynamic".to_owned()]
        );
    }

    #[test]
    fn a_move_inside_the_picture_becomes_a_desktop_point() {
        let events = [egui::Event::PointerMoved(egui::pos2(200.0, 100.0))];
        assert_eq!(
            pointer_events(&events, picture(), &viewport(), FOCUS_RULES),
            vec![PointerEvent::Moved { x: 640, y: 320 }]
        );
    }

    #[test]
    fn a_move_outside_the_picture_is_not_forwarded() {
        // 标题栏、格子间距、格子之间的那条 GAP 都在这块画面之外。
        let events = [
            egui::Event::PointerMoved(egui::pos2(99.0, 100.0)),
            egui::Event::PointerMoved(egui::pos2(200.0, 151.0)),
        ];
        assert!(pointer_events(&events, picture(), &viewport(), FOCUS_RULES).is_empty());
    }

    #[test]
    fn a_press_reports_the_position_before_the_button() {
        // ironrdp 的输入状态机按它记住的那个位置落键，坐标晚一步就点到别处。
        let events = [button_event(
            egui::PointerButton::Primary,
            true,
            egui::pos2(150.0, 75.0),
        )];
        assert_eq!(
            pointer_events(&events, picture(), &viewport(), GRID_RULES),
            vec![
                PointerEvent::Moved { x: 320, y: 160 },
                PointerEvent::Button {
                    button: PointerButton::Left,
                    pressed: true,
                },
            ]
        );
    }

    #[test]
    fn the_grid_forwards_the_right_click_to_the_remote() {
        // 屏幕墙格子画面区里的右键发给远端（弹远端自己的菜单）；本地菜单只在标题栏上弹。
        let events = [button_event(
            egui::PointerButton::Secondary,
            true,
            egui::pos2(150.0, 75.0),
        )];
        assert_eq!(
            pointer_events(&events, picture(), &viewport(), GRID_RULES),
            vec![
                PointerEvent::Moved { x: 320, y: 160 },
                PointerEvent::Button {
                    button: PointerButton::Right,
                    pressed: true,
                },
            ]
        );
        assert_eq!(
            pointer_events(&events, picture(), &viewport(), FOCUS_RULES),
            vec![
                PointerEvent::Moved { x: 320, y: 160 },
                PointerEvent::Button {
                    button: PointerButton::Right,
                    pressed: true,
                },
            ]
        );
    }

    #[test]
    fn the_grid_leaves_the_wheel_to_the_wall_itself() {
        let events = [wheel_event(egui::vec2(0.0, 24.0))];
        assert!(pointer_events(&events, picture(), &viewport(), GRID_RULES).is_empty());
        assert_eq!(
            pointer_events(&events, picture(), &viewport(), FOCUS_RULES),
            vec![PointerEvent::Wheel {
                vertical: true,
                notches: 1,
            }]
        );
    }
}
