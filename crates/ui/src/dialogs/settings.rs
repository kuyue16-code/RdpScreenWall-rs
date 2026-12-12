//! 「设置」窗口：全局的界面与连接选项，改动立刻写回配置文件。
//!
//! 只放 Rust 引擎当前真正会读的开关。`低带宽模式`、`断线自动重连`、`位图缓存` 在配置里保留着，
//! 但会话引擎还没接入它们，摆在这里会是个骗人的开关，等多路渲染一并接入时再放进来。
//!
//! 「画面与传输」一节的四项分两类，说明文字里写清楚了各自什么时候生效：画质在连接时谈定，
//! 画面刷新率与固定帧率随连接参数一起下发，改了都要重连才换；硬件加速在创建窗口时定下，
//! 下次启动才换。

use eframe::egui;
use rdp_wall_core::model::{
    BANDWIDTH_UNIT_MB_PER_SEC, BANDWIDTH_UNIT_MBPS, PictureQuality, RefreshRate,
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

/// 说明小字：比辅助文字再淡一档，放在每一项下面解释它到底做了什么。
fn caption(text: impl Into<String>) -> egui::RichText {
    egui::RichText::new(text)
        .size(theme::size::CAPTION)
        .color(theme::TEXT_FAINT)
}

pub fn show(app: &mut App, ctx: &egui::Context) {
    if !app.settings_open {
        return;
    }

    let mut open = true;
    // 「关闭」按钮不能直接写 `open`：`.open(&mut open)` 已经把它的可变借用交给窗口了。
    let mut close_requested = false;
    let mut changed = false;
    egui::Window::new("设置")
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        // 首次布局时 egui 先按这个大小给窗口留地方，再按内容收缩。不指定的话只会留一块很小的
        // 「默认区域」，普通控件能把它撑高，下面的滚动区域却缩在那一小块里。
        .default_size([560.0, 800.0])
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .show(ctx, |ui| {
            // 内容比屏幕高时可以滚动，小屏幕上也能看到最底下那几项。
            egui::ScrollArea::vertical()
                .max_height((ui.ctx().viewport_rect().height() - 80.0).max(240.0))
                .show(ui, |ui| {
                    theme::section(ui, "屏幕墙");
                    ui.horizontal(|ui| {
                        ui.label("每行数量");
                        if ui
                            .add_enabled(
                                app.data.settings.columns > MIN_COLUMNS,
                                egui::Button::new("−").min_size(egui::vec2(26.0, 24.0)),
                            )
                            .clicked()
                        {
                            app.data.settings.columns -= 1;
                            changed = true;
                        }
                        ui.label(
                            egui::RichText::new(app.data.settings.columns.to_string())
                                .strong()
                                .family(theme::bold_family()),
                        );
                        if ui
                            .add_enabled(
                                app.data.settings.columns < MAX_COLUMNS,
                                egui::Button::new("+").min_size(egui::vec2(26.0, 24.0)),
                            )
                            .clicked()
                        {
                            app.data.settings.columns += 1;
                            changed = true;
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("窗口比例");
                        for ratio in RATIOS {
                            if ui
                                .selectable_label(app.data.settings.aspect_ratio == ratio, ratio)
                                .clicked()
                            {
                                app.data.settings.aspect_ratio = ratio.to_owned();
                                changed = true;
                            }
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("网速单位");
                        for unit in BANDWIDTH_UNITS {
                            if ui
                                .selectable_label(app.data.settings.bandwidth_unit == unit, unit)
                                .clicked()
                            {
                                app.data.settings.bandwidth_unit = unit.to_owned();
                                changed = true;
                            }
                        }
                    });
                    ui.label(
                        egui::RichText::new("Mbps 是网络惯例（比特）；MB/s 和文件传输速度同一把尺子（字节）。")
                            .size(theme::size::CAPTION)
                            .color(theme::TEXT_FAINT),
                    );

                    ui.add_space(6.0);
                    theme::section(ui, "连接");
                    ui.checkbox(
                        &mut app.data.settings.auto_connect_on_startup,
                        "启动时自动连接全部主机",
                    );
                    ui.checkbox(
                        &mut app.data.settings.accept_certificate_warnings,
                        "自动接受远程主机的证书警告",
                    );
                    ui.label(
                        egui::RichText::new("关掉后，证书不受信任的主机会在连接时直接报错。")
                            .size(theme::size::CAPTION)
                            .color(theme::TEXT_FAINT),
                    );

                    ui.add_space(6.0);
                    theme::section(ui, "画面与传输");
                    ui.horizontal(|ui| {
                        ui.label("画质");
                        for quality in PictureQuality::ALL {
                            if ui
                                .selectable_label(
                                    app.data.settings.picture_quality == quality,
                                    quality.label(),
                                )
                                .clicked()
                            {
                                app.data.settings.picture_quality = quality;
                                changed = true;
                            }
                        }
                    });
                    ui.label(caption(
                        "流畅 16 位色 · 高清 24 位色 · 超清 32 位色 · 原画 32 位色，并保留墙纸、主题等桌面特效。",
                    ));
                    ui.label(caption(
                        "自动：连接时按到目标机的延迟选——30ms 内原画，100ms 内高清，更慢用流畅。",
                    ));
                    ui.horizontal(|ui| {
                        ui.label("画面刷新率");
                        for rate in RefreshRate::ALL {
                            if ui
                                .selectable_label(app.data.settings.refresh_rate == rate, rate.label())
                                .clicked()
                            {
                                app.data.settings.refresh_rate = rate;
                                changed = true;
                            }
                        }
                    });
                    // 刷新率为「自动」时不限帧，没有帧率可固定：开关留在原处，但不可选。
                    let rate_is_capped = app.data.settings.refresh_rate != RefreshRate::Auto;
                    ui.add_enabled_ui(rate_is_capped, |ui| {
                        if ui
                            .checkbox(&mut app.data.settings.fixed_frame_rate, "固定帧率")
                            .changed()
                        {
                            changed = true;
                        }
                    });
                    if rate_is_capped {
                        ui.label(caption(
                            "固定帧率：各路画面按同一节拍出帧、步调一致，画面最多晚一个刷新周期。",
                        ));
                    } else {
                        ui.label(caption("刷新率为「自动」时不限帧，没有帧率可固定。"));
                    }
                    ui.label(caption(
                        "刷新率是上限而不是目标：远端画面只在变化时更新，通常每秒 30–40 帧。",
                    ));
                    ui.label(caption("画质在连接时谈定，刷新率随连接一起生效；改动后重连才生效。"));
                    if ui
                        .checkbox(&mut app.data.settings.hardware_acceleration, "硬件加速")
                        .changed()
                    {
                        changed = true;
                    }
                    ui.label(caption(
                        "关掉后改用软件渲染（画面由处理器画，不占用显卡），显卡驱动不兼容时可以试试。下次启动程序时生效。",
                    ));
                    // 本次运行实际用的是哪一个：开关有没有生效，看这一行就行。
                    if let Some(rendering) = &app.rendering {
                        ui.label(caption(format!("本次运行：{rendering}")));
                    }

                    ui.add_space(6.0);
                    theme::section(ui, "配置");
                    ui.label(
                        egui::RichText::new(app.store.directory().display().to_string())
                            .monospace()
                            .size(theme::size::CAPTION)
                            .color(theme::TEXT_DIM),
                    );
                    ui.horizontal(|ui| {
                        if ui.button("打开配置目录").clicked() {
                            sidebar::open_config_directory(app);
                        }
                        if ui.button("关闭").clicked() {
                            close_requested = true;
                        }
                    });

                    ui.add_space(6.0);
                    theme::section(ui, "快捷键");
                    ui.label(
                        egui::RichText::new(
                            "Enter 连接选中 · F2 编辑 · Delete 删除 · Ctrl+C 复制地址",
                        )
                        .size(theme::size::CAPTION)
                        .color(theme::TEXT_DIM),
                    );
                    ui.label(
                        egui::RichText::new("Ctrl+V 剪贴板批量导入 · Ctrl+F 搜索框 · F11 放大 / 返回 · Esc 返回")
                            .size(theme::size::CAPTION)
                            .color(theme::TEXT_DIM),
                    );
                    ui.label(
                        egui::RichText::new("文件：本桌 Ctrl+C 文件 → 放大主机、点一下画面，再按 Ctrl+V；或选中一格后把文件拖进窗口，自动送达那台")
                            .size(theme::size::CAPTION)
                            .color(theme::TEXT_DIM),
                    );
                    ui.label(
                        egui::RichText::new("光标在搜索框、或放大视图里点过画面（键盘发往远端）时，除 Esc / F11 外都不抢键；发往远端后 Ctrl+C / X / V 也原样发到远端。")
                            .size(theme::size::CAPTION)
                            .color(theme::TEXT_FAINT),
                    );

                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(format!("RDP 屏幕墙 v{}", rdp_wall_core::version()))
                            .monospace()
                            .size(theme::size::CAPTION)
                            .color(theme::TEXT_FAINT),
                    );
                });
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
