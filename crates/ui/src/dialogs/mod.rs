pub mod bulk;
pub mod failure;
pub mod host;
pub mod settings;

use eframe::egui;

use crate::app::App;
use crate::sidebar;
use crate::theme;

/// 绘制本任务的所有对话框：添加 / 编辑主机、批量导入、删除二次确认、连接失败详情、设置。
pub fn show(app: &mut App, ctx: &egui::Context) {
    host::show(app, ctx);
    bulk::show(app, ctx);
    confirm_delete(app, ctx);
    failure::show(app, ctx);
    settings::show(app, ctx);
}

/// 删除主机的二次确认；确认后从列表移除并保存。
fn confirm_delete(app: &mut App, ctx: &egui::Context) {
    let Some(id) = app.confirm_delete.clone() else {
        return;
    };
    let name = app
        .data
        .profiles
        .iter()
        .find(|profile| profile.id == id)
        .map(|profile| profile.display_name())
        .unwrap_or_else(|| id.clone());

    let mut open = true;
    let mut confirmed = false;
    let mut cancelled = false;

    egui::Window::new("删除主机")
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .show(ctx, |ui| {
            ui.label(format!("确定要删除「{name}」吗？"));
            ui.label(
                egui::RichText::new("该操作会移除保存的连接信息且无法撤销。")
                    .size(theme::size::AUX)
                    .color(theme::TEXT_FAINT),
            );
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui.button("取消").clicked() {
                    cancelled = true;
                }
                if ui
                    .button(egui::RichText::new("删除").color(theme::DANGER))
                    .clicked()
                {
                    confirmed = true;
                }
            });
        });

    if confirmed {
        // 主机删掉了，会话不能留在后台继续连。
        app.live.disconnect(&id);
        app.data.profiles.retain(|profile| profile.id != id);
        if app.selected.as_deref() == Some(id.as_str()) {
            app.selected = None;
        }
        app.confirm_delete = None;
        app.dirty = true;
        sidebar::persist(app);
        if !app.dirty {
            app.status = "已删除主机并保存".into();
        }
    } else if cancelled || !open {
        app.confirm_delete = None;
    }
}
