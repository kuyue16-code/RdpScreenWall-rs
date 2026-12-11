// 这是个图形程序。不带这条属性时 exe 是控制台子系统，双击启动会先弹一个黑色控制台窗口，
// 和主窗口并排出现。调试版保留控制台，方便看 stderr。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod dialogs;
mod focus;
mod input_map;
mod layout;
mod live;
mod sidebar;
mod theme;
mod wall;

use eframe::egui;

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("RDP 屏幕墙")
            .with_inner_size([1520.0, 920.0])
            .with_min_inner_size([1180.0, 720.0]),
        ..Default::default()
    };
    eframe::run_native(
        "RDP 屏幕墙",
        options,
        Box::new(|cc| Ok(Box::new(app::App::new(cc)))),
    )
}
