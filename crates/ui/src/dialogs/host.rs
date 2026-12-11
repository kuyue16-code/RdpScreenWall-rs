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
}

impl HostDialog {
    pub fn add() -> Self {
        HostDialog {
            original_id: None,
            profile: RdpProfile::default(),
            quick_fill: String::new(),
            error: None,
        }
    }

    pub fn edit(profile: &RdpProfile) -> Self {
        HostDialog {
            original_id: Some(profile.id.clone()),
            profile: profile.clone(),
            quick_fill: String::new(),
            error: None,
        }
    }
}

const COLOR_DEPTHS: [u32; 3] = [32, 24, 16];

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

    egui::Window::new(title)
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .show(ctx, |ui| {
            form(ui, &mut dialog, &mut action);
        });

    match action {
        Action::Save => {
            // 校验失败：保留窗口并显示错误。
            if let Err(error) = commit(app, &mut dialog) {
                dialog.error = Some(error);
                app.host_dialog = Some(dialog);
            }
        }
        // 取消 / 关闭窗口：直接丢弃对话框状态。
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
    Cancel,
}

fn form(ui: &mut egui::Ui, dialog: &mut HostDialog, action: &mut Action) {
    ui.label(
        egui::RichText::new("快速填入")
            .size(12.0)
            .color(theme::TEXT_DIM),
    );
    ui.horizontal(|ui| {
        let response = ui.add(
            egui::TextEdit::singleline(&mut dialog.quick_fill)
                .hint_text("名称 IP地址 用户名 密码")
                .desired_width(240.0),
        );
        let enter = response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
        if ui.button("填入").clicked() || enter {
            apply_quick_fill(dialog);
        }
    });
    ui.add_space(10.0);

    egui::Grid::new("host-dialog-form")
        .num_columns(2)
        .spacing([12.0, 8.0])
        .show(ui, |ui| {
            ui.label("名称");
            ui.add(egui::TextEdit::singleline(&mut dialog.profile.name).desired_width(240.0));
            ui.end_row();

            ui.label("主机 / IP 地址");
            ui.add(egui::TextEdit::singleline(&mut dialog.profile.host).desired_width(240.0));
            ui.end_row();

            ui.label("端口");
            ui.add(egui::DragValue::new(&mut dialog.profile.port).range(1..=65535));
            ui.end_row();

            ui.label("用户名");
            ui.add(egui::TextEdit::singleline(&mut dialog.profile.username).desired_width(240.0));
            ui.end_row();

            ui.label("密码");
            ui.add(
                egui::TextEdit::singleline(&mut dialog.profile.password)
                    .password(true)
                    .desired_width(240.0),
            );
            ui.end_row();

            ui.label("显示模式");
            ui.horizontal(|ui| {
                ui.selectable_value(
                    &mut dialog.profile.display_mode,
                    DisplayMode::Dynamic,
                    "动态分辨率",
                );
                ui.selectable_value(&mut dialog.profile.display_mode, DisplayMode::Fit, "拉伸");
                ui.selectable_value(
                    &mut dialog.profile.display_mode,
                    DisplayMode::Scroll,
                    "滚动条",
                );
            });
            ui.end_row();

            ui.label("分辨率");
            ui.horizontal(|ui| {
                ui.add(
                    egui::DragValue::new(&mut dialog.profile.desktop_width)
                        .range(640..=7680)
                        .suffix(" 宽"),
                );
                ui.label("×");
                ui.add(
                    egui::DragValue::new(&mut dialog.profile.desktop_height)
                        .range(480..=4320)
                        .suffix(" 高"),
                );
                ui.label(egui::RichText::new("像素").color(theme::TEXT_FAINT));
            });
            ui.end_row();

            ui.label("颜色深度");
            ui.horizontal(|ui| {
                for depth in COLOR_DEPTHS {
                    ui.selectable_value(
                        &mut dialog.profile.color_depth,
                        depth,
                        format!("{depth} 位"),
                    );
                }
            });
            ui.end_row();

            ui.label("其他显示设置");
            ui.vertical(|ui| {
                ui.checkbox(&mut dialog.profile.show_connection_bar, "显示顶部连接栏");
                ui.checkbox(&mut dialog.profile.start_focused, "启动时自动放大查看");
            });
            ui.end_row();
        });

    ui.add_space(6.0);
    if let Some(error) = &dialog.error {
        ui.label(egui::RichText::new(error).color(theme::DANGER));
    }
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        if ui.button("取消").clicked() {
            *action = Action::Cancel;
        }
        if ui.button("保存").clicked() {
            *action = Action::Save;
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
    if !(640..=7680).contains(&dialog.profile.desktop_width) {
        return Err("分辨率宽度必须在 640-7680 像素之间。".into());
    }
    if !(480..=4320).contains(&dialog.profile.desktop_height) {
        return Err("分辨率高度必须在 480-4320 像素之间。".into());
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
