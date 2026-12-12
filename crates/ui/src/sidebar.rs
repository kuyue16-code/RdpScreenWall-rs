use eframe::egui;
use rdp_wall_core::model::RdpProfile;

use crate::app::App;
use crate::dialogs::bulk::BulkDialog;
use crate::dialogs::host::HostDialog;
use crate::theme;

/// 列表项高度（状态点 + 名称 + 地址两行）。
const ROW_HEIGHT: f32 = 48.0;
/// 底部按钮区高度，列表区用剩余高度铺满。
const FOOTER_HEIGHT: f32 = 84.0;
/// 侧栏宽度范围（与 `AppSettings::normalize` 及 C# 的 200–600 一致）。
const MIN_SIDEBAR_WIDTH: u32 = 200;
const MAX_SIDEBAR_WIDTH: u32 = 600;
/// 侧栏右边缘的拖动分隔条宽度（px）。
const DIVIDER_WIDTH: f32 = 4.0;
/// 侧栏隐藏后，窗口最左侧用于恢复的细条宽度（px）。
const RESTORE_STRIP_WIDTH: f32 = 6.0;

/// 按名称 / 主机 / 用户名 / 端口过滤主机，返回命中项在 `profiles` 中的下标。
pub fn filter_profiles(profiles: &[RdpProfile], query: &str) -> Vec<usize> {
    let needle = query.trim().to_lowercase();
    profiles
        .iter()
        .enumerate()
        .filter(|(_, profile)| {
            needle.is_empty()
                || profile.name.to_lowercase().contains(&needle)
                || profile.host.to_lowercase().contains(&needle)
                || profile.username.to_lowercase().contains(&needle)
                || profile.port.to_string().contains(&needle)
        })
        .map(|(index, _)| index)
        .collect()
}

/// 统一保存入口：失败时只写状态栏，不 panic。
pub fn persist(app: &mut App) {
    match app.store.save(&app.data) {
        Ok(()) => {
            app.dirty = false;
            app.status = "已保存".into();
        }
        Err(err) => {
            app.status = format!(
                "保存配置失败：{err}（配置目录：{}）",
                app.store.directory().display()
            );
        }
    }
}

/// 列表渲染所需的快照：先取出数据，避免渲染期间与 `app` 的可变借用冲突。
struct Row {
    id: String,
    name: String,
    sub: String,
    endpoint: String,
}

fn collect_rows(app: &App) -> Vec<Row> {
    filter_profiles(&app.data.profiles, &app.search)
        .into_iter()
        .map(|index| {
            let profile = &app.data.profiles[index];
            let sub = if profile.username.trim().is_empty() {
                profile.endpoint()
            } else {
                format!("{}  ·  {}", profile.endpoint(), profile.username)
            };
            Row {
                id: profile.id.clone(),
                name: profile.display_name(),
                sub,
                endpoint: profile.endpoint(),
            }
        })
        .collect()
}

/// 绘制侧栏；隐藏时什么都不画，返回 `None`，中央区域因此铺满整个窗口。
///
/// 返回侧栏面板的矩形，供 [`overlay`] 在其右边缘画拖动分隔条。
pub fn show(app: &mut App, ui: &mut egui::Ui) -> Option<egui::Rect> {
    if app.data.settings.sidebar_hidden {
        return None;
    }
    let width = app
        .data
        .settings
        .sidebar_width
        .clamp(MIN_SIDEBAR_WIDTH, MAX_SIDEBAR_WIDTH) as f32;

    let response = egui::Panel::left("sidebar")
        .exact_size(width)
        // 宽度由自绘的 4px 分隔条拖动，这里关掉内置拖动，避免出现两条分隔线。
        .resizable(false)
        .frame(egui::Frame::side_top_panel(ui.style()).fill(theme::SIDEBAR))
        .show(ui, |ui| {
            brand(ui);
            ui.add_space(8.0);
            search_box(ui, app);
            ui.add_space(8.0);
            host_list(ui, app);
            footer(ui, app);
        });
    Some(response.response.rect)
}

/// 在中央区域之上绘制交互条：
/// - 侧栏可见时：右边缘的 4px 拖动分隔条，松开时保存宽度；
/// - 侧栏隐藏时：窗口最左侧的 6px 细条，点击恢复侧栏。
///
/// 必须在中央区域之后调用，否则会被中央面板的背景盖住。
pub fn overlay(app: &mut App, ui: &mut egui::Ui, panel_rect: Option<egui::Rect>) {
    match panel_rect {
        Some(rect) => divider(app, ui, rect),
        None => restore_strip(app, ui),
    }
}

fn divider(app: &mut App, ui: &mut egui::Ui, panel_rect: egui::Rect) {
    let handle = egui::Rect::from_min_max(
        egui::pos2(panel_rect.right(), panel_rect.top()),
        egui::pos2(panel_rect.right() + DIVIDER_WIDTH, panel_rect.bottom()),
    );
    let response = ui.interact(
        handle,
        ui.scope_id().with("sidebar-divider"),
        egui::Sense::click_and_drag(),
    );
    if response.hovered() || response.dragged() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
    }
    if ui.is_rect_visible(handle) {
        let color = if response.dragged() {
            theme::ACCENT
        } else if response.hovered() {
            theme::BORDER
        } else {
            theme::BORDER_SOFT
        };
        ui.painter().rect_filled(handle, 0.0, color);
    }

    if response.dragged() {
        if let Some(pos) = response.interact_pointer_pos() {
            let width = (pos.x - panel_rect.left())
                .round()
                .clamp(MIN_SIDEBAR_WIDTH as f32, MAX_SIDEBAR_WIDTH as f32)
                as u32;
            if app.data.settings.sidebar_width != width {
                app.data.settings.sidebar_width = width;
                app.dirty = true;
                app.status = format!("侧栏宽度 {width} px");
            }
        }
    }
    if response.drag_stopped() {
        persist(app);
        // persist() 成功会把 dirty 清零；失败时状态栏里已经是错误信息，不要覆盖。
        if !app.dirty {
            app.status = format!("侧栏宽度 {} px，已保存", app.data.settings.sidebar_width);
        }
    }
}

fn restore_strip(app: &mut App, ui: &mut egui::Ui) {
    let window = ui.max_rect();
    let strip = egui::Rect::from_min_max(
        window.min,
        egui::pos2(window.min.x + RESTORE_STRIP_WIDTH, window.max.y),
    );
    let response = ui.interact(
        strip,
        ui.scope_id().with("sidebar-restore"),
        egui::Sense::click(),
    );
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if ui.is_rect_visible(strip) {
        let color = if response.hovered() {
            theme::ACCENT
        } else {
            theme::BORDER_SOFT
        };
        ui.painter().rect_filled(strip, 0.0, color);
    }
    if response.clicked() {
        app.data.settings.sidebar_hidden = false;
        app.dirty = true;
        persist(app);
        if !app.dirty {
            app.status = "已恢复侧栏".into();
        }
    }
}

fn brand(ui: &mut egui::Ui) {
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("RDP 屏幕墙")
                .strong()
                .family(theme::bold_family())
                .size(theme::size::BRAND)
                .extra_letter_spacing(theme::size::TRACK)
                .color(theme::TEXT),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                egui::RichText::new(format!("v{}", rdp_wall_core::version()))
                    .monospace()
                    .size(theme::size::CAPTION)
                    .color(theme::TEXT_FAINT),
            );
        });
    });
    let rect = ui.available_rect_before_wrap();
    let line = egui::Rect::from_min_size(rect.min, egui::vec2(rect.width(), 1.0));
    ui.painter().rect_filled(line, 0.0, theme::BORDER_SOFT);
    ui.advance_cursor_after_rect(line);
}

fn search_box(ui: &mut egui::Ui, app: &mut App) {
    let width = ui.available_width();
    let spacing = ui.spacing().item_spacing.x;
    let clear_width = 28.0;
    ui.horizontal(|ui| {
        ui.add_sized(
            [(width - clear_width - spacing).max(60.0), 26.0],
            egui::TextEdit::singleline(&mut app.search)
                // 固定 Id：Ctrl+F 的「跳进搜索框」按这个 Id 认领焦点。
                .id(crate::app::search_id())
                .hint_text("搜索名称 / 地址 / 用户名 / 端口"),
        );
        let clear = ui.add_enabled(
            !app.search.is_empty(),
            egui::Button::new("×").min_size(egui::vec2(clear_width, 26.0)),
        );
        if clear.clicked() {
            app.search.clear();
        }
    });
}

fn host_list(ui: &mut egui::Ui, app: &mut App) {
    let rows = collect_rows(app);
    let searching = !app.search.trim().is_empty();

    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("主机列表")
                .size(theme::size::AUX)
                .extra_letter_spacing(theme::size::TRACK)
                .color(theme::TEXT_DIM),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                egui::RichText::new(format!("{} 台", rows.len()))
                    .monospace()
                    .size(theme::size::AUX)
                    .color(theme::TEXT_FAINT),
            );
        });
    });
    ui.add_space(4.0);

    let available = ui.available_size_before_wrap();
    let list_height = (available.y - FOOTER_HEIGHT).max(80.0);
    let (list_rect, _) =
        ui.allocate_exact_size(egui::vec2(available.x, list_height), egui::Sense::hover());
    let mut list_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(list_rect)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    egui::ScrollArea::vertical()
        .id_salt("host-list")
        .auto_shrink([false, false])
        .show(&mut list_ui, |ui| {
            if rows.is_empty() {
                ui.add_space(12.0);
                let hint = if searching {
                    "没有匹配的主机"
                } else {
                    "还没有主机，点击下方「单个添加」"
                };
                ui.label(
                    egui::RichText::new(hint)
                        .size(theme::size::AUX)
                        .color(theme::TEXT_FAINT),
                );
                return;
            }
            for row in &rows {
                host_row(ui, app, row);
            }
        });
}

fn host_row(ui: &mut egui::Ui, app: &mut App, row: &Row) {
    let width = ui.available_width();
    // Sense::CLICK（不带 FOCUSABLE）：行收点击但不抢键盘焦点，
    // 保证「点选一行 → Enter 连接」这条主路径不被焦点规则吞掉。
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(width, ROW_HEIGHT), egui::Sense::CLICK);
    let selected = app.selected.as_deref() == Some(row.id.as_str());

    if ui.is_rect_visible(rect) {
        let inner = rect.shrink2(egui::vec2(4.0, 2.0));
        if selected {
            ui.painter().rect_filled(inner, 6.0, theme::SURFACE_2);
            let bar = egui::Rect::from_min_size(
                egui::pos2(inner.left(), inner.top() + 8.0),
                egui::vec2(3.0, inner.height() - 16.0),
            );
            ui.painter().rect_filled(bar, 1.5, theme::ACCENT);
        } else if response.hovered() {
            ui.painter().rect_filled(inner, 6.0, theme::SURFACE);
        }
        // 状态点：没连过是中性灰，连接中琥珀，已连接绿，失败红。
        let dot = crate::live::status_dot_color(app.live.status(&row.id));
        ui.painter()
            .circle_filled(egui::pos2(inner.left() + 14.0, inner.center().y), 4.0, dot);

        let text_rect = egui::Rect::from_min_max(
            egui::pos2(inner.left() + 28.0, inner.top() + 2.0),
            egui::pos2(inner.right() - 6.0, inner.bottom() - 2.0),
        );
        let mut text_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(text_rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        text_ui.add(
            egui::Label::new(
                egui::RichText::new(&row.name)
                    .strong()
                    .family(theme::bold_family())
                    .size(theme::size::SUBHEAD)
                    .color(theme::TEXT),
            )
            // egui 0.38 的标签默认可选中文本（会感应点击 / 拖动），会把整行的点击抢走。
            .selectable(false)
            .truncate(),
        );
        text_ui.add(
            egui::Label::new(
                egui::RichText::new(&row.sub)
                    .monospace()
                    .size(theme::size::CAPTION)
                    .color(theme::TEXT_FAINT),
            )
            .selectable(false)
            .truncate(),
        );
    }

    // 单击列表项即进入放大视图（切换即替换）；双击会连续触发两次单击，结果相同。
    if response.clicked() {
        app.enter_focus(&row.id);
    }

    response.context_menu(|ui| {
        let label = if app.focus.is_focused(&row.id) {
            "返回屏幕墙（Esc）"
        } else {
            "放大查看（F11）"
        };
        if ui.button(label).clicked() {
            app.toggle_focus(&row.id);
            ui.close();
        }
        ui.separator();
        if ui.button("连接（Enter）").clicked() {
            app.connect_host(&row.id);
            ui.close();
        }
        if ui.button("断开").clicked() {
            app.disconnect_host(&row.id);
            ui.close();
        }
        ui.separator();
        if ui.button("编辑主机（F2）").clicked() {
            if let Some(profile) = app.data.profiles.iter().find(|p| p.id == row.id) {
                app.host_dialog = Some(HostDialog::edit(profile));
            }
            ui.close();
        }
        if ui.button("复制地址（Ctrl+C）").clicked() {
            ui.ctx().copy_text(row.endpoint.clone());
            app.status = format!("已复制主机地址 {}", row.endpoint);
            ui.close();
        }
        ui.separator();
        if ui
            .button(egui::RichText::new("删除主机（Delete）").color(theme::DANGER))
            .clicked()
        {
            app.confirm_delete = Some(row.id.clone());
            ui.close();
        }
    });
}

fn footer(ui: &mut egui::Ui, app: &mut App) {
    let line = egui::Rect::from_min_size(
        ui.available_rect_before_wrap().min,
        egui::vec2(ui.available_width(), 1.0),
    );
    ui.painter().rect_filled(line, 0.0, theme::BORDER_SOFT);
    ui.advance_cursor_after_rect(line);
    ui.add_space(8.0);

    let half = (ui.available_width() - ui.spacing().item_spacing.x) / 2.0;
    ui.horizontal(|ui| {
        if ui
            .add_sized([half, 30.0], egui::Button::new("单个添加"))
            .clicked()
        {
            app.host_dialog = Some(HostDialog::add());
        }
        if ui
            .add_sized([half, 30.0], egui::Button::new("批量导入"))
            .clicked()
        {
            app.bulk_dialog = Some(BulkDialog::default());
        }
    });
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        if ui.button("打开配置目录").clicked() {
            open_config_directory(app);
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("隐藏菜单").clicked() {
                app.data.settings.sidebar_hidden = true;
                app.dirty = true;
                persist(app);
                if !app.dirty {
                    app.status = "已隐藏侧栏，点击窗口最左侧细条可恢复".into();
                }
            }
        });
    });
}

pub(crate) fn open_config_directory(app: &mut App) {
    let directory = app.store.directory().to_path_buf();
    // 目录还不存在时 explorer 会静默打开「文档」，看上去就像按钮没反应。
    let outcome = match std::fs::create_dir_all(&directory) {
        Ok(()) => match std::process::Command::new("explorer")
            .arg(&directory)
            .spawn()
        {
            // explorer 即使成功也会返回非零退出码，因此只判断能否启动。
            Ok(_) => Ok(()),
            Err(err) => Err(format!("启动 explorer 失败：{err}")),
        },
        Err(err) => Err(format!("创建目录失败：{err}")),
    };
    app.status = match &outcome {
        Ok(()) => format!("已打开配置目录：{}", directory.display()),
        Err(reason) => format!("打开配置目录失败：{reason}"),
    };
    // 状态栏那行很快会被别的提示盖掉，失败原因得在 app.log 里留一份才对得起来。
    rdp_wall_core::log::write(
        &directory,
        &match &outcome {
            Ok(()) => format!("打开配置目录：{}", directory.display()),
            Err(reason) => format!("打开配置目录失败：{reason}"),
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_matches_name_host_username_and_port() {
        let profiles = vec![
            RdpProfile {
                name: "财务".into(),
                host: "10.0.0.1".into(),
                username: "admin".into(),
                port: 3389,
                ..RdpProfile::default()
            },
            RdpProfile {
                name: "研发".into(),
                host: "10.0.0.2".into(),
                username: "dev".into(),
                port: 3390,
                ..RdpProfile::default()
            },
        ];
        assert_eq!(filter_profiles(&profiles, "财务").len(), 1);
        assert_eq!(filter_profiles(&profiles, "10.0.0.2").len(), 1);
        assert_eq!(filter_profiles(&profiles, "dev").len(), 1);
        assert_eq!(filter_profiles(&profiles, "3390").len(), 1);
        assert_eq!(filter_profiles(&profiles, "").len(), 2);
    }
}
