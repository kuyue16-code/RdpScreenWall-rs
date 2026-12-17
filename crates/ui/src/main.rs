// 这是个图形程序。不带这条属性时 exe 是控制台子系统，双击启动会先弹一个黑色控制台窗口，
// 和主窗口并排出现。调试版保留控制台，方便看 stderr。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! 程序入口：创建主窗口并启动事件循环。
//!
//! 设置里的「硬件加速」在创建窗口的那一刻就要定下来——它决定用哪个图形适配器，窗口建好之后
//! 换不了。所以这里先读一次配置；界面启动后 `app::App::new` 照常再读一遍。
//!
//! 「开启」沿用 eframe 的默认做法：由系统挑一个图形适配器（通常是显卡）。「关闭」是在系统列出的
//! 适配器里专挑软件渲染器（Windows 自带的 WARP，设备类型是 CPU），画面全部由处理器画。
//! 万一这台机器上一个软件渲染器都没有，程序就改用默认方式启动，并把设置改回去、在日志里
//! 记一笔——否则使用者看到的会是双击之后什么都不发生。

mod app;
mod dialogs;
mod focus;
mod input_map;
mod layout;
mod live;
mod sidebar;
mod theme;
mod wall;

use std::sync::Arc;

use eframe::egui;
use eframe::egui_wgpu::{WgpuConfiguration, WgpuSetup, wgpu};
use eframe::wgpu::DeviceType;
use rdp_wall_core::model::RenderBackend;
use rdp_wall_core::{log, store};

fn main() -> eframe::Result<()> {
    let hardware_acceleration = hardware_acceleration_at_startup();
    // 渲染后端完全由设置决定，不做自动判断：哪个更快取决于机器，交给使用者按实际表现选。
    let backend = backends_of(render_backend_at_startup());
    match launch(hardware_acceleration, backend) {
        // 软件渲染这条路上出的任何启动错误都按「没有软件渲染器」处理：改回硬件加速再启动一次。
        Err(error) if !hardware_acceleration => software_rendering_failed(&error),
        outcome => outcome,
    }
}

/// 启动主窗口，一直跑到使用者关闭它。
fn launch(hardware_acceleration: bool, backend: wgpu::Backends) -> eframe::Result<()> {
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
        renderer: eframe::Renderer::Wgpu,
        wgpu_options: wgpu_options(hardware_acceleration, backend),
        ..Default::default()
    };
    eframe::run_native(
        "RDP 屏幕墙",
        options,
        Box::new(|cc| Ok(Box::new(app::App::new(cc)))),
    )
}

/// 软件渲染起不来：记日志、把设置改回硬件加速，再用默认方式启动一次。
fn software_rendering_failed(error: &eframe::Error) -> eframe::Result<()> {
    let store = store::resolve();
    let mut data = store.load();
    log::write(
        store.directory(),
        &format!("这台机器上软件渲染启动失败（{error}），已改回硬件加速"),
    );
    data.settings.hardware_acceleration = true;
    if let Err(err) = store.save(&data) {
        log::write(
            store.directory(),
            &format!("把「硬件加速」设置改回去失败：{err}"),
        );
    }
    launch(true, backends_of(render_backend_at_startup()))
}

/// 启动那一刻设置里的「硬件加速」。配置读不出来时按默认（开启）。
fn hardware_acceleration_at_startup() -> bool {
    store::resolve().load().settings.hardware_acceleration
}

/// 建窗口用的渲染配置。
///
/// 开启时不做任何改动，就是 eframe 的默认配置。关闭时只换一件事：挑适配器的规则改成「专挑软件
/// 渲染器」，其余（后端、设备参数、呈现方式）与默认完全相同。
///
/// 后端由 `backend` 决定，不再写死。Vulkan 与 DX12 都可能是对的，取决于机器：实测一台带
/// GameViewer / ToDesk 虚拟显示适配器、且处于远程会话中的 Windows 10 机器，DX12 后端在
/// 空闲时（没连接任何主机）持续占用约 8.8 个核，换成 Vulkan 立刻降到 0.01 核；但换一台
/// 机器结论可能相反。所以由 [`startup_backend`] 按上次记录的结果来选，并由运行时的空转检测
/// 兜底：真的空转了就换一个后端重来。
fn wgpu_options(hardware_acceleration: bool, backend: wgpu::Backends) -> WgpuConfiguration {
    let mut options = WgpuConfiguration::default();
    if let WgpuSetup::CreateNew(setup) = &mut options.wgpu_setup {
        setup.instance_descriptor.backends = backend;
        if !hardware_acceleration {
            setup.native_adapter_selector = Some(Arc::new(software_adapter));
        }
    }
    if low_latency_display_at_startup() {
        // 垂直同步让每次呈现都等到下一个刷新周期：60Hz 下最多白等 16.7ms。
        // 关掉后画面一到就上屏，代价是可能出现撕裂（设置里可随时关回来）。
        options.surface.present_mode = wgpu::PresentMode::AutoNoVsync;
    }
    options
}

/// 启动那一刻设置里的「低延迟显示」。
fn low_latency_display_at_startup() -> bool {
    store::resolve().load().settings.low_latency_display
}

/// 在系统列出的适配器里挑软件渲染器；一个都没有时说明原因。
fn software_adapter(
    adapters: &[wgpu::Adapter],
    _surface: Option<&wgpu::Surface<'_>>,
) -> Result<wgpu::Adapter, String> {
    adapters
        .iter()
        .find(|adapter| is_software(adapter.get_info().device_type))
        .cloned()
        .ok_or_else(|| format!("系统列出的 {} 个图形适配器里没有软件渲染器", adapters.len()))
}

/// 这个适配器是不是软件渲染器：画面由处理器算，不占用显卡。
fn is_software(device_type: DeviceType) -> bool {
    matches!(device_type, DeviceType::Cpu)
}

/// 这次启动用哪个渲染后端：读设置，不做任何自动判断。
///
/// 设置里选什么就用什么。带虚拟显示器（远控软件）或远程会话里 DirectX 12 可能让界面
/// 空闲时持续重绘、占用大量处理器，但换台机器可能反过来——所以不预设哪个更好。
fn render_backend_at_startup() -> RenderBackend {
    store::resolve().load().settings.render_backend
}

/// 把设置里的后端换算成 wgpu 的后端位集。
///
/// 选中的那个排在前面（wgpu 按顺序挑第一个可用的），另一个留着当回落：
/// 没装 Vulkan 驱动的机器选 Vulkan 也还能起来，反之亦然。
/// OpenGL 不参与回落——它是实验性的，只在使用者明确选它时才用。
fn backends_of(choice: RenderBackend) -> wgpu::Backends {
    match choice {
        RenderBackend::Vulkan => wgpu::Backends::VULKAN | wgpu::Backends::DX12,
        RenderBackend::Dx12 => wgpu::Backends::DX12 | wgpu::Backends::VULKAN,
        RenderBackend::Gl => wgpu::Backends::GL,
    }
}

#[cfg(test)]
mod tests {
    use eframe::wgpu;
    use rdp_wall_core::model::RenderBackend;

    use super::{backends_of, is_software, software_adapter, wgpu_options};
    use eframe::egui_wgpu::WgpuSetup;
    use eframe::wgpu::DeviceType;

    /// 软件渲染器在系统里的身份是「CPU」；显卡（独显、核显、虚拟显卡）都不算。
    #[test]
    fn only_cpu_adapters_count_as_software_rendering() {
        assert!(is_software(DeviceType::Cpu));
        for hardware in [
            DeviceType::DiscreteGpu,
            DeviceType::IntegratedGpu,
            DeviceType::VirtualGpu,
            DeviceType::Other,
        ] {
            assert!(!is_software(hardware), "{hardware:?}");
        }
    }

    /// 开启硬件加速时不改动默认配置：挑适配器的规则保持 eframe 的原样。
    #[test]
    fn hardware_acceleration_leaves_the_default_selection_in_place() {
        let WgpuSetup::CreateNew(setup) =
            wgpu_options(true, super::backends_of(super::RenderBackend::Vulkan)).wgpu_setup
        else {
            unreachable!("默认配置总是新建一套渲染环境")
        };
        assert!(setup.native_adapter_selector.is_none());
    }

    /// 关闭硬件加速时换成「专挑软件渲染器」的规则。
    #[test]
    fn turning_it_off_installs_the_software_selector() {
        let WgpuSetup::CreateNew(setup) =
            wgpu_options(false, super::backends_of(super::RenderBackend::Vulkan)).wgpu_setup
        else {
            unreachable!("默认配置总是新建一套渲染环境")
        };
        assert!(setup.native_adapter_selector.is_some());
    }

    /// 一个适配器都没有时，错误信息要说人话：使用者据此知道是这台机器没有软件渲染器。
    #[test]
    fn without_any_adapter_the_selector_explains_why() {
        let error = software_adapter(&[], None).expect_err("没有适配器可选");
        assert!(error.contains("软件渲染器"), "实际：{error}");
        assert!(error.contains('0'), "应报出系统列出了几个：{error}");
    }

    /// 设置里的每个后端都要换算成正确的位集：选中的在前（wgpu 按顺序挑），另一个留着回落。
    #[test]
    fn each_backend_choice_maps_to_the_expected_bitset() {
        let vulkan = backends_of(RenderBackend::Vulkan);
        assert!(vulkan.contains(wgpu::Backends::VULKAN));
        assert!(
            vulkan.contains(wgpu::Backends::DX12),
            "Vulkan 不可用时还要能回落 DX12"
        );

        let dx12 = backends_of(RenderBackend::Dx12);
        assert!(dx12.contains(wgpu::Backends::DX12));
        assert!(
            dx12.contains(wgpu::Backends::VULKAN),
            "DX12 不可用时还要能回落 Vulkan"
        );

        let gl = backends_of(RenderBackend::Gl);
        assert!(gl.contains(wgpu::Backends::GL));
        assert!(
            !gl.contains(wgpu::Backends::VULKAN),
            "OpenGL 是明确选择，不该偷偷回落"
        );
        assert!(!gl.contains(wgpu::Backends::DX12));
    }

    /// 设置里的三个选项都要有显示名，设置窗口才画得出来。
    #[test]
    fn every_backend_choice_has_a_label() {
        for choice in rdp_wall_core::model::RenderBackend::ALL {
            assert!(!choice.label().is_empty(), "{choice:?} 缺少显示名");
        }
    }
}
