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
        // 关掉 egui-winit 内置的剪贴板快捷键。它默认把 Ctrl+C / X / V 截成「复制 / 剪切 / 粘贴」
        // 事件：一按下就读一遍剪贴板，原始按键也不再交给应用。放大视图里这些组合键要原样发到
        // 远端，而剪贴板里只有文件时它连事件都不产生，远端就收不到 Ctrl+V。
        // 本地文本框用的那几个事件改由 `app::handle_keys` 按需触发。
        clipboard_shortcuts: false,
        ..Default::default()
    };
    eframe::run_native(
        "RDP 屏幕墙",
        options,
        Box::new(|cc| Ok(Box::new(app::App::new(cc)))),
    )
}
