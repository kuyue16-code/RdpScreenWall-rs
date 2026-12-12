use eframe::egui;
use rdp_wall_core::model::{AppData, RdpProfile};
use rdp_wall_core::store::{self, Store};
use rdp_wall_rdp::SessionStatus;
use rdp_wall_rdp::error::FailureDetail;
use rdp_wall_rdp::manager::DisconnectOutcome;

use crate::dialogs::bulk::BulkDialog;
use crate::dialogs::host::HostDialog;
use crate::focus::FocusState;
use crate::live::{self, Live};

/// 等待用户在详情对话框里确认的一次连接失败。
pub struct Failure {
    pub name: String,
    pub detail: FailureDetail,
}

pub struct App {
    pub data: AppData,
    pub store: Store,
    pub status: String,
    /// 侧栏搜索框内容。
    pub search: String,
    /// 当前选中的主机 ID。
    pub selected: Option<String>,
    /// 添加 / 编辑主机对话框（`None` 表示未打开）。
    pub host_dialog: Option<HostDialog>,
    /// 待确认删除的主机 ID（`None` 表示没有待确认的删除）。
    pub confirm_delete: Option<String>,
    /// 批量导入对话框（`None` 表示未打开）。
    pub bulk_dialog: Option<BulkDialog>,
    /// 是否有尚未写入配置文件的改动。
    pub dirty: bool,
    /// 当前处于放大视图的主机；同一时刻最多一台，切换即替换。
    pub focus: FocusState,
    /// 远程会话：连接、画面纹理与状态。
    pub live: Live,
    /// 连接失败详情对话框（`None` 表示没有待显示的失败）。
    pub failure: Option<Failure>,
    /// 上一帧鼠标停在谁的画面里：靠它认出「移出画面」的那一刻，发一次放开键鼠。
    /// 只有 `wall::note_pointer_picture` 会写它，两个视图共用这条规则。
    pub pointer_on: Option<String>,
    /// 设置窗口是否打开。
    pub settings_open: bool,
    /// 键盘当前是否被放大视图的远程画面拿走：由 `wall::show_focused` 每帧写入。
    /// 快捷键在绘制前判定，读到的是上一帧的状态——足够准，且避免了「谁有焦点」
    /// 这种跨模块查询。
    pub keys_on_remote: bool,
    /// 拖拽文件落格后的「代发 Ctrl+V」：（目标主机，到点时刻）。到点由 `fire_due_drop_paste` 处理。
    pub drop_paste: Option<(String, std::time::Instant)>,
    /// Ctrl+C/X/V 这一击是否已在「按下」时补过：随后的字母抬起只销账，不再补第二击
    /// （见 `wall::forward_keyboard`）。
    pub combo_in_flight: Option<egui::Key>,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        crate::theme::apply_theme(&cc.egui_ctx);
        crate::theme::apply_fonts(&cc.egui_ctx);
        let store = store::resolve();
        let data = store.load();
        let mut app = App {
            data,
            store,
            status: "就绪".into(),
            search: String::new(),
            selected: None,
            host_dialog: None,
            confirm_delete: None,
            bulk_dialog: None,
            dirty: false,
            focus: FocusState::default(),
            live: Live::new(),
            failure: None,
            pointer_on: None,
            settings_open: false,
            keys_on_remote: false,
            drop_paste: None,
            combo_in_flight: None,
        };
        if app.data.settings.auto_connect_on_startup {
            app.connect_all();
        }
        // 「启动自动放大」：配置里第一台标了自动放大的主机直接进入放大视图。
        if let Some(profile) = app
            .data
            .profiles
            .iter()
            .find(|profile| profile.start_focused)
        {
            let id = profile.id.clone();
            app.enter_focus(&id);
        }
        app
    }

    /// 主机显示名；找不到时退回 ID。
    pub(crate) fn display_name_of(&self, id: &str) -> String {
        self.data
            .profiles
            .iter()
            .find(|profile| profile.id == id)
            .map(|profile| profile.display_name())
            .unwrap_or_else(|| id.to_owned())
    }

    /// 选中的主机；未选中或已被删除时为 `None`。
    pub fn selected_profile(&self) -> Option<&RdpProfile> {
        self.data
            .profiles
            .iter()
            .find(|profile| Some(&profile.id) == self.selected.as_ref())
    }

    /// 连接一台主机。引擎会挡掉重复请求，这里只把原因写成中文显示出来。
    pub fn connect_host(&mut self, id: &str) {
        let Some(profile) = self
            .data
            .profiles
            .iter()
            .find(|profile| profile.id == id)
            .cloned()
        else {
            return;
        };
        let name = profile.display_name();
        let accept = self.data.settings.accept_certificate_warnings;
        self.status = match self.live.connect(&profile, accept) {
            Ok(()) => format!("正在连接「{name}」"),
            Err(error) => format!("「{name}」：{error}"),
        };
    }

    pub fn disconnect_host(&mut self, id: &str) {
        let name = self.display_name_of(id);
        self.status = match self.live.disconnect(id) {
            DisconnectOutcome::TerminatesSession => format!("正在断开「{name}」"),
            DisconnectOutcome::CancelledPending => format!("已取消「{name}」的排队连接"),
            DisconnectOutcome::NothingToDo => format!("「{name}」没有进行中的会话"),
        };
    }

    /// 连接列表里的全部主机。引擎按队列逐台发起，不会一口气把网络和目标机打满。
    pub fn connect_all(&mut self) {
        let accept = self.data.settings.accept_certificate_warnings;
        let profiles = self.data.profiles.clone();
        let mut requested = 0usize;
        let mut skipped = 0usize;
        for profile in &profiles {
            if profile.host.trim().is_empty() {
                continue;
            }
            match self.live.connect(profile, accept) {
                Ok(()) => requested += 1,
                Err(_) => skipped += 1,
            }
        }
        self.status = match (requested, skipped) {
            (0, 0) => "没有需要连接的主机（地址为空的已跳过）".to_owned(),
            (0, _) => "这些主机都已经连接或正在连接".to_owned(),
            (requested, 0) => format!("已发起 {requested} 台主机的连接，按队列逐台进行"),
            (requested, skipped) => {
                format!("已发起 {requested} 台主机的连接，{skipped} 台已在连接中已跳过")
            }
        };
    }

    pub fn disconnect_all(&mut self) {
        let ids: Vec<String> = self
            .data
            .profiles
            .iter()
            .map(|profile| profile.id.clone())
            .collect();
        let mut stopped = 0usize;
        for id in &ids {
            if self.live.disconnect(id) != DisconnectOutcome::NothingToDo {
                stopped += 1;
            }
        }
        self.status = if stopped == 0 {
            "没有进行中的会话".to_owned()
        } else {
            format!("已断开 {stopped} 路会话")
        };
    }

    /// 进入放大视图：切换即替换，同一时刻只会有一台主机被放大。
    pub fn enter_focus(&mut self, id: &str) {
        self.selected = Some(id.to_owned());
        self.focus.enter(id);
        self.status = format!("已放大查看「{}」", self.display_name_of(id));
    }

    /// 返回屏幕墙；没有主机处于放大状态时什么都不做。
    pub fn exit_focus(&mut self) {
        if self.focus.current().is_some() {
            self.focus.exit();
            self.status = "已返回屏幕墙".into();
        }
    }

    /// 放大 / 返回切换（右键菜单用）：状态切换交给状态机，这里只补状态栏文案。
    pub fn toggle_focus(&mut self, id: &str) {
        let was_focused = self.focus.is_focused(id);
        self.focus.toggle(id);
        self.selected = Some(id.to_owned());
        self.status = if was_focused {
            "已返回屏幕墙".into()
        } else {
            format!("已放大查看「{}」", self.display_name_of(id))
        };
    }

    /// 被放大的主机是否已经不存在（被删除等）；不存在时退回屏幕墙。
    fn drop_stale_focus(&mut self) {
        let stale = match self.focus.current() {
            Some(id) => !self.data.profiles.iter().any(|profile| profile.id == id),
            None => false,
        };
        if stale {
            self.focus.exit();
            self.status = "放大中的主机已不存在，已返回屏幕墙".into();
        }
    }

    /// 每帧开头取走会话状态与画面，并把状态变化写进状态栏 / 失败详情对话框。
    fn pump_sessions(&mut self, ctx: &egui::Context) {
        for update in self.live.pump(ctx) {
            let name = self.display_name_of(&update.host_id);
            self.status = live::status_text(&name, &update.status);
            if let SessionStatus::Failed(detail) = update.status {
                self.failure = Some(Failure { name, detail });
            }
        }
    }

    /// 拖拽文件的「代发 Ctrl+V」到点：把 <kbd>Ctrl</kbd>+<kbd>V</kbd> 展开成扫描码发给那一路。
    ///
    /// 为什么要等（见 `wall::DROP_PASTE_DELAY`）：文件组通告要过会话的剪贴板消息泵再走
    /// 一个网络来回，按早了远端缓存里还是旧内容，等于白按一次。
    fn fire_due_drop_paste(&mut self, ctx: &egui::Context) {
        let Some((host, due)) = self.drop_paste.take() else {
            return;
        };
        let now = std::time::Instant::now();
        if now < due {
            // 没到点：放回计划，并保证到点这一帧会被画出来。
            self.drop_paste = Some((host, due));
            ctx.request_repaint_after(due - now);
            return;
        }
        let name = self.display_name_of(&host);
        rdp_wall_core::log::write(self.store.directory(), &format!("代发 Ctrl+V → 「{name}」"));
        for event in crate::input_map::combo_events(egui::Key::Paste) {
            self.live.send(
                &host,
                rdp_wall_rdp::command::SessionCommand::Keyboard(event),
            );
        }
    }
}

/// 全局快捷键。判定与执行分开：`pick_shortcut` 是纯函数，能脱离窗口单测。
#[derive(Debug, PartialEq, Eq)]
enum Shortcut {
    /// Esc：返回屏幕墙。
    ExitFocus,
    /// F11：放大选中主机 / 返回屏幕墙。
    ToggleFocus,
    /// Enter：连接选中主机。
    Connect,
    /// F2：编辑选中主机。
    EditSelected,
    /// Delete：删除选中主机（走二次确认对话框）。
    DeleteSelected,
    /// Ctrl+C：复制选中主机的地址。
    CopyAddress,
    /// Ctrl+V：剪贴板里有文本，打开批量导入并预填。文本由 egui 递来——
    /// egui-winit 会把 <kbd>Ctrl</kbd>+<kbd>V</kbd> 连剪贴板内容一起转成
    /// [`egui::Event::Paste`]，不必自己再开 arboard。
    PasteImport(String),
    /// Ctrl+F：光标跳进侧栏搜索框。
    FocusSearch,
}

/// 一帧输入事件里挑出按下的快捷键。
///
/// Ctrl+C / Ctrl+V 不是普通按键：egui-winit 的 `clipboard_shortcuts`（默认开）会把
/// <kbd>Ctrl</kbd>+<kbd>C</kbd>/<kbd>V</kbd>（以及 Ctrl+Insert / Shift+Insert 等）转成
/// [`egui::Event::Copy`] / [`egui::Event::Paste`]，Key 事件根本不会送到应用里。所以这里
/// 听的是这两个事件——顺带白拿剪贴板文本，也保住了 TextEdit 的原生复制粘贴。
///
/// - `input_locked`：光标在搜索框里、或键盘正被放大视图的远程画面拿走。这种时刻
///   Ctrl+C / Enter 之类必须让位——搜索框里 Ctrl+C 是复制选中文字，放大视图里它们
///   本该原样发到远端桌面。
/// - `any_focus`：任意控件拿着键盘焦点（刚点过的按钮就是这种）。Enter 让给焦点
///   控件自己消化（按钮会重新激活一次），不再触发「连接选中」。
///
/// Esc / F11 不受这两个限制：放大视图要退出必须有个保证能用的出口（远程侧需要
/// Esc 时，先点一下画面外让键盘回到本地）。
fn pick_shortcut(events: &[egui::Event], input_locked: bool, any_focus: bool) -> Option<Shortcut> {
    let pressed = |wanted: egui::Key, ctrl: bool| {
        events.iter().any(|event| {
            matches!(event, egui::Event::Key {
                key, pressed: true, repeat: false, modifiers, ..
            } if *key == wanted
                && modifiers.command == ctrl
                && !modifiers.alt
                && !modifiers.shift)
        })
    };
    if pressed(egui::Key::Escape, false) {
        return Some(Shortcut::ExitFocus);
    }
    if pressed(egui::Key::F11, false) {
        return Some(Shortcut::ToggleFocus);
    }
    if input_locked {
        return None;
    }
    if events.contains(&egui::Event::Copy) {
        return Some(Shortcut::CopyAddress);
    }
    if let Some(text) = events.iter().find_map(|event| match event {
        egui::Event::Paste(text) => Some(text.clone()),
        _ => None,
    }) {
        return Some(Shortcut::PasteImport(text));
    }
    if pressed(egui::Key::F, true) {
        return Some(Shortcut::FocusSearch);
    }
    if pressed(egui::Key::Enter, false) {
        return (!any_focus).then_some(Shortcut::Connect);
    }
    if pressed(egui::Key::F2, false) {
        return Some(Shortcut::EditSelected);
    }
    if pressed(egui::Key::Delete, false) {
        return Some(Shortcut::DeleteSelected);
    }
    None
}

/// 侧栏搜索框的固定 Id：Ctrl+F 把光标送进去，反过来也用它认出「输入被搜索框拿走」。
pub(crate) fn search_id() -> egui::Id {
    egui::Id::unique("sidebar-search")
}

/// 处理全局按键，见 [`pick_shortcut`] 的按键表。
///
/// 这些键是本应用的快捷键，**不会**转发给远程会话：放大视图里键盘被画面拿走时
/// （`input_locked`）除 Esc / F11 外一律不抢，Ctrl+C 之类就留在本地也不生效，
/// 远端照常收到它们。
fn handle_keys(app: &mut App, ctx: &egui::Context) {
    // 对话框打开时不抢按键。设置窗口不在列：它没有文本输入，且放大视图的 Esc
    // 必须永远是出口（守卫写在这之上的 Esc 分支之前等于把出口也锁了）。
    if app.host_dialog.is_some()
        || app.confirm_delete.is_some()
        || app.bulk_dialog.is_some()
        || app.failure.is_some()
    {
        return;
    }
    // 键盘被谁拿走了：搜索框（打字优先）、放大视图的远程画面（按键要发到远端）。
    // 画面那份状态由 wall.rs 每帧写进 `keys_on_remote`，这里读到的是上一帧的——
    // 差一帧没有感知代价。
    let focused = ctx.memory(|mem| mem.focused());
    let input_locked = focused == Some(search_id()) || app.keys_on_remote;
    let events = ctx.input(|input| input.events.clone());
    let Some(shortcut) = pick_shortcut(&events, input_locked, focused.is_some()) else {
        return;
    };
    match shortcut {
        Shortcut::ExitFocus => app.exit_focus(),
        Shortcut::ToggleFocus => {
            let was_focused = app.focus.current().is_some();
            if was_focused {
                app.exit_focus();
            } else if let Some(id) = app.selected.clone() {
                app.enter_focus(&id);
            } else {
                app.status = "请先选中一台主机，再按 F11 放大。".into();
            }
        }
        Shortcut::Connect => match app.selected.clone() {
            Some(id) => app.connect_host(&id),
            None => app.status = "请先在左侧选中一台主机，再按 Enter 连接。".into(),
        },
        Shortcut::EditSelected => {
            if let Some(id) = &app.selected {
                if let Some(profile) = app.data.profiles.iter().find(|p| p.id == *id) {
                    app.host_dialog = Some(HostDialog::edit(profile));
                }
            } else {
                app.status = "请先在左侧选中一台主机，再按 F2 编辑。".into();
            }
        }
        Shortcut::DeleteSelected => {
            if let Some(id) = app.selected.clone() {
                app.confirm_delete = Some(id);
            } else {
                app.status = "请先在左侧选中一台主机，再按 Delete 删除。".into();
            }
        }
        Shortcut::CopyAddress => {
            if let Some(profile) = app.selected_profile() {
                let endpoint = profile.endpoint();
                ctx.copy_text(endpoint.clone());
                app.status = format!("已复制主机地址 {endpoint}");
            } else {
                app.status = "请先在左侧选中一台主机，再按 Ctrl+C 复制地址。".into();
            }
        }
        Shortcut::PasteImport(text) => {
            if text.trim().is_empty() {
                app.status = "剪贴板里没有文本；复制的是文件时，请在放大视图里点一下画面，再按 Ctrl+V 粘贴到远程桌面。".into();
            } else {
                app.bulk_dialog = Some(BulkDialog {
                    text,
                    ..BulkDialog::default()
                });
                app.status = "已把剪贴板内容填入批量导入，点「解析预览」确认。".into();
            }
        }
        Shortcut::FocusSearch => {
            if app.data.settings.sidebar_hidden {
                app.data.settings.sidebar_hidden = false;
                app.dirty = true;
                crate::sidebar::persist(app);
            }
            // 焦点按 Id 认领：搜索框那边用同一个 `search_id()`。
            ctx.memory_mut(|mem| mem.request_focus(search_id()));
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        handle_keys(self, ui.ctx());
        // `keys_on_remote` 每帧重算：先清掉，放大视图的绘制里若画面正拿着焦点会写回 true。
        self.keys_on_remote = false;
        self.pump_sessions(ui.ctx());
        self.fire_due_drop_paste(ui.ctx());
        self.drop_stale_focus();
        egui::Panel::bottom("status").show(ui, |ui| {
            ui.label(&self.status);
        });
        let sidebar_rect = crate::sidebar::show(self, ui);
        // 放大时中央只画当前这一台主机，屏幕墙不绘制；返回后恢复屏幕墙。
        if self.focus.current().is_some() {
            crate::wall::show_focused(self, ui);
        } else {
            crate::wall::show(self, ui);
        }
        // 侧栏分隔条 / 隐藏后的恢复细条必须画在中央区域之上。
        crate::sidebar::overlay(self, ui, sidebar_rect);
        crate::dialogs::show(self, ui.ctx());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(wanted: egui::Key, ctrl: bool, shift: bool, alt: bool, repeat: bool) -> egui::Event {
        egui::Event::Key {
            key: wanted,
            physical_key: None,
            pressed: true,
            repeat,
            modifiers: egui::Modifiers {
                ctrl,
                shift,
                alt,
                command: ctrl,
                mac_cmd: false,
            },
        }
    }

    fn pick(wanted: egui::Key, ctrl: bool) -> Option<Shortcut> {
        pick_shortcut(&[key(wanted, ctrl, false, false, false)], false, false)
    }

    #[test]
    fn plain_keys_map_to_their_shortcuts() {
        assert_eq!(pick(egui::Key::Escape, false), Some(Shortcut::ExitFocus));
        assert_eq!(pick(egui::Key::F11, false), Some(Shortcut::ToggleFocus));
        assert_eq!(pick(egui::Key::Enter, false), Some(Shortcut::Connect));
        assert_eq!(pick(egui::Key::F2, false), Some(Shortcut::EditSelected));
        assert_eq!(
            pick(egui::Key::Delete, false),
            Some(Shortcut::DeleteSelected)
        );
    }

    #[test]
    fn ctrl_combos_need_ctrl_and_plain_keys_must_not_have_it() {
        // Ctrl+C / Ctrl+V 由 egui-winit 转成 Copy / Paste 事件（见 pick_shortcut 注释）。
        assert_eq!(
            pick_shortcut(&[egui::Event::Copy], false, false),
            Some(Shortcut::CopyAddress)
        );
        assert_eq!(
            pick_shortcut(&[egui::Event::Paste("财务,1.2.3.4".into())], false, false),
            Some(Shortcut::PasteImport("财务,1.2.3.4".into()))
        );
        assert_eq!(pick(egui::Key::F, true), Some(Shortcut::FocusSearch));
        // 裸按 C/V/F 不是快捷键；Ctrl+Enter 也不是。
        assert_eq!(pick(egui::Key::C, false), None);
        assert_eq!(pick(egui::Key::V, false), None);
        assert_eq!(pick(egui::Key::F, false), None);
        assert_eq!(pick(egui::Key::Enter, true), None);
    }

    #[test]
    fn locked_input_only_leaves_esc_and_f11() {
        let events = [
            egui::Event::Copy,
            key(egui::Key::Enter, false, false, false, false),
            egui::Event::Paste("x".into()),
        ];
        assert_eq!(pick_shortcut(&events, true, false), None);
        assert_eq!(
            pick_shortcut(
                &[key(egui::Key::Escape, false, false, false, false)],
                true,
                true
            ),
            Some(Shortcut::ExitFocus)
        );
        assert_eq!(
            pick_shortcut(
                &[key(egui::Key::F11, false, false, false, false)],
                true,
                false
            ),
            Some(Shortcut::ToggleFocus)
        );
    }

    #[test]
    fn enter_defers_to_the_focused_widget() {
        // 刚点过的按钮拿着焦点：Enter 归它（egui 的键盘激活），不触发「连接选中」。
        assert_eq!(
            pick_shortcut(
                &[key(egui::Key::Enter, false, false, false, false)],
                false,
                true
            ),
            None
        );
        // 其余快捷键不受按钮焦点影响。
        assert_eq!(
            pick_shortcut(
                &[key(egui::Key::F2, false, false, false, false)],
                false,
                true
            ),
            Some(Shortcut::EditSelected)
        );
    }

    #[test]
    fn auto_repeat_and_extra_modifiers_are_not_shortcuts() {
        assert_eq!(
            pick_shortcut(
                &[key(egui::Key::F11, false, false, false, true)],
                false,
                false
            ),
            None
        );
        // Ctrl+F 是快捷键，但加了 Shift / Alt 的组合不是。
        assert_eq!(
            pick_shortcut(&[key(egui::Key::F, true, true, false, false)], false, false),
            None
        );
        assert_eq!(
            pick_shortcut(&[key(egui::Key::F, true, false, true, false)], false, false),
            None
        );
    }
}
