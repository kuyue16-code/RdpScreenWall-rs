use eframe::egui;
use rdp_wall_core::csv::{self, ImportRow};
use rdp_wall_core::model::RdpProfile;

use crate::app::App;
use crate::sidebar;
use crate::theme;

/// 批量导入对话框状态：`parsed` 为假表示预览已过期，导入按钮不可用。
#[derive(Default)]
pub struct BulkDialog {
    pub text: String,
    pub rows: Vec<ImportRow>,
    pub skip_duplicates: bool,
    pub auto_connect: bool,
    pub parsed: bool,
}

enum Action {
    None,
    Parse,
    Import,
    Close,
}

pub fn show(app: &mut App, ctx: &egui::Context) {
    let Some(mut dialog) = app.bulk_dialog.take() else {
        return;
    };
    // 从剪贴板（Ctrl+V）预填进来的文本没走过 TextEdit.changed()，首帧也补一次解析，
    // 免得「文本都在了，导入还是灰的」。
    if !dialog.parsed && dialog.rows.is_empty() && !dialog.text.trim().is_empty() {
        refresh(&mut dialog, &app.data.profiles);
    }

    let mut open = true;
    let mut action = Action::None;

    egui::Window::new("批量导入主机")
        .open(&mut open)
        .collapsible(false)
        .resizable(true)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .show(ctx, |ui| {
            body(ui, app, &mut dialog, &mut action);
        });

    match action {
        Action::Parse => {
            refresh(&mut dialog, &app.data.profiles);
            app.bulk_dialog = Some(dialog);
        }
        Action::Import => {
            let imported = import(app, &dialog);
            if imported == 0 {
                app.status = "没有可导入的主机。".into();
                app.bulk_dialog = Some(dialog);
            } else if app.dirty {
                // 保存失败：`persist` 已写入错误文案，保留对话框以便重试。
                app.bulk_dialog = Some(dialog);
            } else {
                let suffix = if dialog.auto_connect {
                    "；自动连接将在后续版本接入"
                } else {
                    ""
                };
                app.status = format!("已导入 {imported} 台主机并保存{suffix}");
            }
        }
        Action::Close => {}
        Action::None => {
            if open {
                app.bulk_dialog = Some(dialog);
            }
        }
    }
}

fn body(ui: &mut egui::Ui, app: &mut App, dialog: &mut BulkDialog, action: &mut Action) {
    ui.label(
        egui::RichText::new(
            "每行一台主机：名称,主机,端口,用户名,密码（也支持空格 / Tab 分隔的三列：名称 主机 用户名）",
        )
        .size(theme::size::AUX)
        .color(theme::TEXT_DIM),
    );
    let response = ui.add(
        egui::TextEdit::multiline(&mut dialog.text)
            .hint_text("财务-VM01,192.168.10.21,3389,Administrator,Passw0rd!")
            // CSV 是对齐敏感的数据：等宽字让逗号列能对上。
            .font(egui::TextStyle::Monospace)
            .desired_rows(8)
            .desired_width(560.0),
    );
    if response.changed() {
        // 填入文本就立刻解析：导入按钮随之可用，不再要求先点「解析预览」。
        refresh(dialog, &app.data.profiles);
    }

    ui.horizontal(|ui| {
        if ui.button("从文件导入").clicked() {
            if let Some(path) = rfd::FileDialog::new()
                .add_filter("文本文件", &["txt", "csv"])
                .pick_file()
            {
                let text = csv::read_text_file(&path);
                if text.trim().is_empty() {
                    app.status = format!("无法读取或文件为空：{}", path.display());
                } else {
                    dialog.text = text;
                    refresh(dialog, &app.data.profiles);
                    app.status = format!("已载入文件：{}", path.display());
                }
            }
        }
        if ui.button("解析预览").clicked() {
            *action = Action::Parse;
        }
    });

    ui.horizontal(|ui| {
        if theme::checkbox_with_state(ui, &mut dialog.skip_duplicates, "跳过重复主机").changed()
        {
            refresh(dialog, &app.data.profiles);
        }
        theme::checkbox_with_state(ui, &mut dialog.auto_connect, "导入后自动连接");
    });

    ui.add_space(6.0);
    if dialog.parsed {
        preview(ui, dialog);
    } else {
        ui.label(
            egui::RichText::new("点击「解析预览」查看可导入的主机。").color(theme::TEXT_FAINT),
        );
    }
    ui.add_space(6.0);

    ui.horizontal(|ui| {
        let importable = dialog.parsed && dialog.rows.iter().any(ImportRow::is_valid);
        if ui
            .add_enabled(importable, egui::Button::new("导入"))
            .clicked()
        {
            *action = Action::Import;
        }
        if ui.button("关闭").clicked() {
            *action = Action::Close;
        }
    });
}

/// 文本或「跳过重复」变化后立刻重算预览：导入按钮跟着变为可用，不再出现「填完了按钮还是灰的」。
fn refresh(dialog: &mut BulkDialog, existing: &[RdpProfile]) {
    dialog.rows = csv::parse(&dialog.text, existing, dialog.skip_duplicates);
    dialog.parsed = true;
}

fn preview(ui: &mut egui::Ui, dialog: &BulkDialog) {
    let valid = dialog.rows.iter().filter(|row| row.is_valid()).count();
    ui.label(
        egui::RichText::new(format!(
            "共 {} 行，可导入 {} 行。",
            dialog.rows.len(),
            valid
        ))
        .size(theme::size::AUX)
        .color(theme::TEXT_DIM),
    );
    egui::ScrollArea::vertical()
        .id_salt("bulk-preview")
        .max_height(220.0)
        .show(ui, |ui| {
            egui::Grid::new("bulk-preview-grid")
                .num_columns(6)
                .spacing([12.0, 4.0])
                .striped(true)
                .show(ui, |ui| {
                    // 预览表整张走等宽：端口、状态列对得齐，扫一眼就能看出坏行。
                    ui.style_mut().override_text_style = Some(egui::TextStyle::Monospace);
                    for header in ["行号", "名称", "主机", "端口", "用户名", "状态"] {
                        ui.label(egui::RichText::new(header).color(theme::TEXT_DIM));
                    }
                    ui.end_row();
                    for row in &dialog.rows {
                        ui.label(row.line_number.to_string());
                        match &row.profile {
                            Some(profile) => {
                                ui.label(profile.name.as_str());
                                ui.label(profile.host.as_str());
                                ui.label(profile.port.to_string());
                                ui.label(profile.username.as_str());
                            }
                            None => {
                                for _ in 0..4 {
                                    ui.label("—");
                                }
                            }
                        }
                        status_cell(ui, row);
                        ui.end_row();
                    }
                });
        });
}

fn status_cell(ui: &mut egui::Ui, row: &ImportRow) {
    if row.skipped {
        ui.label(egui::RichText::new("已跳过（重复）").color(theme::WARNING));
    } else if let Some(error) = &row.error {
        ui.label(egui::RichText::new(error).color(theme::DANGER));
    } else {
        ui.label(egui::RichText::new("可导入").color(theme::SUCCESS));
    }
}

/// 导入时只写入有效行：解析失败与重复行都不进列表。
fn collect_importable(rows: &[ImportRow]) -> Vec<RdpProfile> {
    rows.iter()
        .filter(|row| row.is_valid())
        .filter_map(|row| row.profile.clone())
        .collect()
}

fn import(app: &mut App, dialog: &BulkDialog) -> usize {
    let profiles = collect_importable(&dialog.rows);
    let imported = profiles.len();
    if imported == 0 {
        return 0;
    }
    app.data.profiles.extend(profiles);
    app.dirty = true;
    sidebar::persist(app);
    imported
}

#[cfg(test)]
mod tests {
    use super::*;

    fn existing() -> Vec<RdpProfile> {
        vec![RdpProfile {
            host: "10.0.0.1".into(),
            port: 3389,
            username: "admin".into(),
            ..RdpProfile::default()
        }]
    }

    #[test]
    fn only_valid_rows_are_importable() {
        let text = "名称,主机,端口,用户名,密码\n\
                    财务,10.0.0.1,3389,admin,p\n\
                    研发,10.0.0.2,3389,dev,p\n\
                    坏行,,3389,,\n";
        let rows = csv::parse(text, &existing(), true);
        let profiles = collect_importable(&rows);
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].host, "10.0.0.2");
    }

    #[test]
    fn duplicates_are_not_importable_when_not_skipping() {
        let rows = csv::parse("财务,10.0.0.1,3389,admin,p\n", &existing(), false);
        assert!(collect_importable(&rows).is_empty());
    }

    #[test]
    fn duplicate_rows_are_skipped_and_reported_when_skipping() {
        let rows = csv::parse("财务,10.0.0.1,3389,admin,p\n", &existing(), true);
        assert!(rows[0].skipped);
        assert!(collect_importable(&rows).is_empty());
    }

    /// 填入四行「名称 主机 用户名」后按钮应立即可用（不需要再点「解析预览」）。
    #[test]
    fn filling_valid_lines_enables_import_right_away() {
        let text = "win10-1 192.168.200.101 administrator\n\
                    win10-2 192.168.200.102 administrator\n\
                    win10-3 192.168.200.103 administrator\n\
                    win10-4 192.168.200.104 administrator\n";
        let mut dialog = BulkDialog {
            text: text.to_owned(),
            ..BulkDialog::default()
        };
        // 模拟用户填入文本这一刻：body 里 response.changed() 会调 refresh。
        refresh(&mut dialog, &[]);
        assert!(dialog.parsed, "预览应自动算好");
        assert_eq!(dialog.rows.len(), 4);
        assert!(
            dialog.rows.iter().any(ImportRow::is_valid),
            "只要有可导入行，导入按钮就可用"
        );

        // 已存在 win10-1 时，重复行之外仍有三台可导入。
        let with_existing = vec![RdpProfile {
            name: "win10-1".into(),
            host: "192.168.200.101".into(),
            port: 3389,
            username: "administrator".into(),
            ..RdpProfile::default()
        }];
        refresh(&mut dialog, &with_existing);
        assert!(dialog.rows.iter().any(ImportRow::is_valid));
        assert_eq!(collect_importable(&dialog.rows).len(), 3);
    }
}
