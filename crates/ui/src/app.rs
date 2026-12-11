use eframe::egui;
use rdp_wall_core::model::AppData;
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
    /// 放大视图里鼠标是否停在画面上：靠它认出「移出画面」的那一刻，发一次放开键鼠。
    pub pointer_in_picture: bool,
    /// 设置窗口是否打开。
    pub settings_open: bool,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        crate::theme::apply_theme(&cc.egui_ctx);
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
            pointer_in_picture: false,
            settings_open: false,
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
    fn display_name_of(&self, id: &str) -> String {
        self.data
            .profiles
            .iter()
            .find(|profile| profile.id == id)
            .map(|profile| profile.display_name())
            .unwrap_or_else(|| id.to_owned())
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
        self.pointer_in_picture = false;
        self.status = format!("已放大查看「{}」", self.display_name_of(id));
    }

    /// 返回屏幕墙；没有主机处于放大状态时什么都不做。
    pub fn exit_focus(&mut self) {
        if self.focus.current().is_some() {
            self.focus.exit();
            self.pointer_in_picture = false;
            self.status = "已返回屏幕墙".into();
        }
    }

    /// 放大 / 返回切换（右键菜单用）：状态切换交给状态机，这里只补状态栏文案。
    pub fn toggle_focus(&mut self, id: &str) {
        let was_focused = self.focus.is_focused(id);
        self.focus.toggle(id);
        self.selected = Some(id.to_owned());
        self.pointer_in_picture = false;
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
}

/// 处理全局按键：`Esc` 返回屏幕墙，`F11` 放大当前选中的主机 / 返回屏幕墙。
///
/// 这两个键是本应用的快捷键，**不会**转发给远程会话：放大视图里要退出必须有个保证能用的出口。
/// 远程侧需要按 `Esc`（关掉远端弹窗等）时，先用鼠标点一下画面外让键盘回到本地，或用远端界面上
/// 等效的操作。
fn handle_keys(app: &mut App, ctx: &egui::Context) {
    // 对话框打开时不抢按键。
    if app.host_dialog.is_some()
        || app.confirm_delete.is_some()
        || app.bulk_dialog.is_some()
        || app.failure.is_some()
    {
        return;
    }
    // 只认「按下且不是键盘自动重复」的事件，避免按住 F11 时来回切换。
    let pressed = |key: egui::Key| {
        ctx.input(|input| {
            input.events.iter().any(|event| {
                matches!(
                    event,
                    egui::Event::Key {
                        key: pressed_key,
                        pressed: true,
                        repeat: false,
                        ..
                    } if *pressed_key == key
                )
            })
        })
    };

    if pressed(egui::Key::Escape) {
        app.exit_focus();
    }
    if pressed(egui::Key::F11) {
        match app.focus.current().map(str::to_owned) {
            Some(_) => app.exit_focus(),
            None => match app.selected.clone() {
                Some(id) => app.enter_focus(&id),
                None => app.status = "请先选中一台主机，再按 F11 放大。".into(),
            },
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        handle_keys(self, ui.ctx());
        self.pump_sessions(ui.ctx());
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
