//! 会话运行时与注册表：界面只调这里的同步方法，不需要自己碰 async。
//!
//! 三件事在这里收口：一是会话线程的生命周期；二是「同一台主机不允许出现第二个会话任务」这条
//! 规则（记账规则在 `manager`，这里负责真正启动）；三是每路会话的帧通道——重连复用同一条，界面
//! 不必在重连后重新找通道。
//!
//! 为什么是「一台主机一条线程 + 线程内 current-thread 运行时」，而不是把会话 spawn 到共享的多线程
//! tokio 上：ironrdp-async 0.10 的连接序列会带着 `&dyn PduHint` 跨 await 存活，这种 future 无法
//! 证明自己是 `Send`，`tokio::spawn` 直接编译不过。帧解码本来就是 CPU 密集的，各自一条线程反而不会
//! 互相抢同一批 worker。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::runtime::Builder;
use tokio::sync::{broadcast, mpsc, watch};

use crate::command::SessionCommand;
use crate::error::{SessionError, describe};
use crate::frame::Frame;
use crate::input_worker::{self, InputEvent, Route, route};
use crate::manager::{ConnectError, DisconnectOutcome, SessionManager};
use crate::session::{self, Hooks, SessionParams, SessionStatus, StatusUpdate};
use crate::stats::StatsUpdate;

pub type FrameReceiver = watch::Receiver<Option<Arc<Frame>>>;

/// 「叫醒界面线程」的回调，见 [`Engine::with_wake`]。
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// 广播通道的接收端：状态一条，指标一条。
///
/// 界面每帧只想「把积压的取干」，而且不希望为此认识 tokio 的类型，所以把取空动作收在这里。
pub struct UpdateReceiver<T> {
    receiver: broadcast::Receiver<T>,
}

/// 状态变化的接收端。
pub type StatusReceiver = UpdateReceiver<StatusUpdate>;

/// 指标采样的接收端。
pub type StatsReceiver = UpdateReceiver<StatsUpdate>;

impl<T: Clone> UpdateReceiver<T> {
    /// 取走当前积压的全部通知；没有新通知时返回空列表。
    ///
    /// 落后（积压超过通道容量）时中间的通知已经被丢掉，接着收后面的就行——状态和指标都是「最新一条
    /// 说话」，少看一次「连接中」或少看一秒的数，不影响界面最后显示成什么。
    pub fn drain(&mut self) -> Vec<T> {
        let mut updates = Vec::new();
        loop {
            match self.receiver.try_recv() {
                Ok(update) => updates.push(update),
                Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(broadcast::error::TryRecvError::Empty)
                | Err(broadcast::error::TryRecvError::Closed) => {
                    return updates;
                }
            }
        }
    }
}

/// 状态广播的容量：界面卡顿一时没取走，宁可丢最旧的状态也不让发送端失败。
const STATUS_CHANNEL_CAPACITY: usize = 256;

/// 指标广播的容量：一秒一台一条，20 台也有 10 秒余量。
const STATS_CHANNEL_CAPACITY: usize = 256;

#[derive(Default)]
struct Registry {
    manager: SessionManager,
    /// 已排队、尚未真正启动的连接请求。
    waiting: HashMap<String, SessionParams>,
    /// 正在跑的会话：命令发送端。发送端被移除即代表这一路已经结束。
    running: HashMap<String, mpsc::Sender<SessionCommand>>,
    frames: HashMap<String, watch::Sender<Option<Arc<Frame>>>>,
}

/// 可以克隆的调度器：会话线程结束时靠它把连接位让给队列里的下一台。
#[derive(Clone)]
struct Supervisor {
    registry: Arc<Mutex<Registry>>,
    status_tx: broadcast::Sender<StatusUpdate>,
    stats_tx: broadcast::Sender<StatsUpdate>,
    /// 交给每一条会话线程的东西：叫醒界面的回调、固定帧率的时间轴起点。
    hooks: Hooks,
    /// 输入线程的入口：会话结束时靠它通知输入线程丢掉这一路。
    input_tx: mpsc::UnboundedSender<InputEvent>,
}

impl Supervisor {
    /// 把队列里待启动的连接一次全部启动（「全部连接」不再逐台排队）。
    fn pump(&self) {
        loop {
            // 锁必须在这一条语句结束就放开：edition 2024 会把 if/while 条件里的临时值延长到整个
            // 循环体，锁没放就进 start() 再次加锁，直接自死锁。
            let Some(host_id) = self.lock().manager.next_to_start() else {
                break;
            };
            let params = self.lock().waiting.remove(&host_id);
            match params {
                Some(params) => self.start(params),
                None => {
                    // 请求在启动前被取消了：别占着连接位。
                    self.lock().manager.mark_finished(&host_id);
                }
            }
        }
    }

    /// 起一条会话线程。线程内的运行时只服务这一台主机。
    fn start(&self, params: SessionParams) {
        let host_id = params.host_id.clone();
        let (command_tx, command_rx) = mpsc::channel(session::COMMAND_CHANNEL_CAPACITY);
        let frames_tx = self.frame_sender(&host_id);
        self.lock().running.insert(host_id.clone(), command_tx);

        let supervisor = self.clone();
        let thread_host_id = host_id.clone();
        let thread_name = format!("rdp-{}", &host_id[..host_id.len().min(8)]);
        let spawned = std::thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                let final_status = match Builder::new_current_thread().enable_all().build() {
                    Ok(runtime) => runtime.block_on(session::run(
                        params,
                        command_rx,
                        frames_tx,
                        supervisor.status_tx.clone(),
                        supervisor.stats_tx.clone(),
                        supervisor.hooks.clone(),
                    )),
                    Err(source) => protocol_failure(format!("无法启动会话运行时：{source}")),
                };
                supervisor.finish(&thread_host_id, final_status);
            });

        if let Err(source) = spawned {
            self.finish(
                &host_id,
                protocol_failure(format!("无法启动会话线程：{source}")),
            );
        }
    }

    /// 会话线程收尾：撤掉通道、回报最终状态、让队列继续。
    fn finish(&self, host_id: &str, final_status: SessionStatus) {
        self.lock().running.remove(host_id);
        self.lock().waiting.remove(host_id);
        let _ = self.input_tx.send(InputEvent::Detach {
            host_id: host_id.to_owned(),
        });
        let _ = self.status_tx.send(StatusUpdate {
            host_id: host_id.to_owned(),
            status: final_status,
        });
        self.pump();
    }

    fn frame_sender(&self, host_id: &str) -> watch::Sender<Option<Arc<Frame>>> {
        self.lock()
            .frames
            .entry(host_id.to_owned())
            .or_insert_with(|| watch::channel(None).0)
            .clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Registry> {
        // 锁里只有纯内存操作，中毒后继续用比整个进程崩掉更好收拾。
        self.registry.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn protocol_failure(reason: impl Into<String>) -> SessionStatus {
    SessionStatus::Failed(describe(&SessionError::Protocol {
        reason: reason.into(),
    }))
}

pub struct Engine {
    supervisor: Supervisor,
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

impl Engine {
    /// 建好注册表与状态广播。启动失败只会发生在建线程时，那时会直接回报失败状态而不是返回错误。
    ///
    /// 这样建的引擎不会叫醒界面（探针一类的命令行程序自己轮询）；界面要用 [`Self::with_wake`]。
    pub fn new() -> Self {
        Self::with_hooks(None)
    }

    /// 同 [`Self::new`]，但每发布一帧画面都会调用 `wake`——界面把自己的「请求重绘」注册进来，
    /// 画面一到就能显示，不必等到下一次输入或定时重绘。
    pub fn with_wake(wake: Wake) -> Self {
        Self::with_hooks(Some(wake))
    }

    fn with_hooks(wake: Option<Wake>) -> Self {
        let (status_tx, _) = broadcast::channel(STATUS_CHANNEL_CAPACITY);
        let (stats_tx, _) = broadcast::channel(STATS_CHANNEL_CAPACITY);
        let (input_tx, input_rx) = mpsc::unbounded_channel();
        if let Err(source) = input_worker::spawn(input_rx) {
            tracing::warn!(error = %source, "输入线程启动失败，键鼠输入将不可用");
        }
        let supervisor = Supervisor {
            registry: Arc::new(Mutex::new(Registry::default())),
            status_tx,
            stats_tx,
            hooks: match wake {
                Some(wake) => Hooks::new(wake, input_tx.clone()),
                None => Hooks::without_wake(input_tx.clone()),
            },
            input_tx,
        };
        spawn_status_pump(&supervisor);
        Self { supervisor }
    }

    /// 订阅状态变化。界面启动时取一次，之后每帧 `drain()` 出所有未读更新。
    pub fn subscribe_status(&self) -> StatusReceiver {
        UpdateReceiver {
            receiver: self.supervisor.status_tx.subscribe(),
        }
    }

    /// 订阅指标采样。与状态分开一条通道：状态要参与连接记账和失败弹窗，每秒灌一条数字会污染它。
    pub fn subscribe_stats(&self) -> StatsReceiver {
        UpdateReceiver {
            receiver: self.supervisor.stats_tx.subscribe(),
        }
    }

    /// 请求连接一台主机。已经连接或正在连接的主机重复请求会被拒绝，批量请求一次全部发出。
    pub fn connect(&self, params: SessionParams) -> Result<(), ConnectError> {
        let host_id = params.host_id.clone();
        {
            let mut registry = self.supervisor.lock();
            registry.manager.request_connect(&host_id)?;
            registry.waiting.insert(host_id, params);
        }
        self.supervisor.pump();
        Ok(())
    }

    /// 断开：正在跑的会话发优雅断开请求，还在排队的直接取消。
    pub fn disconnect(&self, host_id: &str) -> DisconnectOutcome {
        let sender = self.supervisor.lock().running.get(host_id).cloned();
        if let Some(sender) = sender {
            // 发不出去说明会话线程刚好退出，也算断开完成。
            let _ = sender.try_send(SessionCommand::Disconnect);
            return DisconnectOutcome::TerminatesSession;
        }
        let outcome = self.supervisor.lock().manager.disconnect(host_id);
        if outcome == DisconnectOutcome::CancelledPending {
            self.supervisor.pump();
        }
        outcome
    }

    /// 转发一条输入 / 分辨率指令。会话不在时返回 false，界面据此丢弃事件。
    ///
    /// 键鼠走输入线程（编码不需要会话状态），改分辨率与断开留在会话线程（要借会话状态）。
    pub fn send(&self, host_id: &str, command: SessionCommand) -> bool {
        let registry = self.supervisor.lock();
        if !registry.running.contains_key(host_id) {
            return false;
        }
        match route(&command) {
            Route::Input => self
                .supervisor
                .input_tx
                .send(InputEvent::Command {
                    host_id: host_id.to_owned(),
                    command,
                    origin: std::time::Instant::now(),
                })
                .is_ok(),
            Route::Session => registry
                .running
                .get(host_id)
                .is_some_and(|sender| sender.try_send(command).is_ok()),
        }
    }

    /// 取这一路主机的帧通道。通道按主机复用，重连后界面拿到的还是同一条。
    pub fn frames(&self, host_id: &str) -> FrameReceiver {
        self.supervisor.frame_sender(host_id).subscribe()
    }

    /// 这一路是否已有会话线程在跑。
    pub fn is_running(&self, host_id: &str) -> bool {
        self.supervisor.lock().running.contains_key(host_id)
    }

    /// 还在排队等启动的主机数量。
    pub fn queued(&self) -> usize {
        self.supervisor.lock().waiting.len()
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // 丢掉命令发送端：会话线程的 recv() 拿到 None 就会自己收尾。
        self.supervisor.lock().running.clear();
    }
}

/// 状态变化 → 更新会话单例记账 → 尝试启动队列里的下一台。
fn spawn_status_pump(supervisor: &Supervisor) {
    let mut receiver = supervisor.status_tx.subscribe();
    let supervisor = supervisor.clone();
    let spawned = std::thread::Builder::new()
        .name("rdp-status".to_owned())
        .spawn(move || {
            while let Ok(update) = receiver.blocking_recv() {
                {
                    let mut registry = supervisor.lock();
                    match update.status {
                        SessionStatus::Connected { .. } => {
                            registry.manager.mark_connected(&update.host_id)
                        }
                        SessionStatus::Connecting => {}
                        SessionStatus::Closed | SessionStatus::Failed(_) => {
                            registry.manager.mark_finished(&update.host_id)
                        }
                    }
                }
                supervisor.pump();
            }
        });
    if spawned.is_err() {
        tracing::warn!("状态调度线程启动失败，批量连接队列将不会自动继续");
    }
}

#[cfg(test)]
mod tests {
    use super::StatusReceiver;
    use crate::session::{SessionStatus, StatusUpdate};

    fn closed(host_id: &str) -> StatusUpdate {
        StatusUpdate {
            host_id: host_id.to_owned(),
            status: SessionStatus::Closed,
        }
    }

    #[test]
    fn status_receiver_drains_every_pending_update_in_order() {
        let (tx, rx) = tokio::sync::broadcast::channel::<StatusUpdate>(8);
        let mut receiver = StatusReceiver { receiver: rx };
        tx.send(closed("a")).unwrap();
        tx.send(closed("b")).unwrap();

        let ids: Vec<String> = receiver
            .drain()
            .into_iter()
            .map(|update| update.host_id)
            .collect();
        assert_eq!(ids, vec!["a".to_owned(), "b".to_owned()]);
    }

    #[test]
    fn status_receiver_returns_nothing_when_there_is_no_update() {
        let (tx, rx) = tokio::sync::broadcast::channel::<StatusUpdate>(8);
        let mut receiver = StatusReceiver { receiver: rx };
        assert!(receiver.drain().is_empty());

        drop(tx);
        assert!(receiver.drain().is_empty(), "通道关掉以后不能 panic");
    }

    #[test]
    fn a_lagged_receiver_keeps_reading_the_updates_it_did_not_lose() {
        let (tx, rx) = tokio::sync::broadcast::channel::<StatusUpdate>(2);
        let mut receiver = StatusReceiver { receiver: rx };
        for host_id in ["a", "b", "c", "d"] {
            tx.send(closed(host_id)).unwrap();
        }

        let drained = receiver.drain();
        assert!(!drained.is_empty(), "落后了也要把没丢的状态收到");
        assert_eq!(drained.last().unwrap().host_id, "d");
        assert!(receiver.drain().is_empty(), "收干之后不该原地打转");
    }
}
