//! 连接失败详情对话框：错误码、说明、排查建议，可整段复制给运维。

use eframe::egui;

use crate::app::App;
use crate::theme;

pub fn show(app: &mut App, ctx: &egui::Context) {
    let Some(failure) = app.failure.as_ref() else {
        return;
    };
    // 复制出去的就是三行中文，对方不用再去界面上逐字看。
    let plain = failure.detail.to_string();
    let mut open = true;
    let mut close_requested = false;

    egui::Window::new(format!("连接失败 · {}", failure.name))
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .default_width(460.0)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .show(ctx, |ui| {
            ui.label(
                egui::RichText::new(format!("错误码 {}", failure.detail.code))
                    .strong()
                    .family(theme::bold_family())
                    .size(theme::size::AUX)
                    .color(theme::DANGER),
            );
            ui.add_space(6.0);
            ui.label(&failure.detail.message);
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new(format!("建议：{}", failure.detail.suggestion))
                    .size(theme::size::AUX)
                    .color(theme::TEXT_DIM),
            );
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui.button("复制详情").clicked() {
                    ui.ctx().copy_text(plain.clone());
                }
                if ui.button("关闭").clicked() {
                    close_requested = true;
                }
            });
        });

    if !open || close_requested {
        app.failure = None;
    }
}
