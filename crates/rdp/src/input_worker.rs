//! 输入线程：键鼠事件在这里编码成 fast-path 帧，直接进写队列，不经过会话线程。
//!
//! 会话线程解一包画面时主循环是同步阻塞的，输入排在它后面就等于白等。这里把输入摘出去：
//! 编码只需要 ironrdp 的输入状态机，不读会话状态，所以可以放在另一条线程上。

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use ironrdp_input::Database;
use ironrdp_session::encode_fastpath_input;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, trace, warn};

use crate::command::{SessionCommand, coalesce};
use crate::input::{apply_keyboard, apply_pointer};
use crate::writer::WriteHandle;

/// 一次最多收多少条事件再处理，避免界面狂发时把这一批拖得太长。
const BATCH_LIMIT: usize = 64;

/// 引擎交给输入线程的几种事。
pub(crate) enum InputEvent {
    /// 界面发来的一条键鼠指令，附上它产生的那一刻。
    Command {
        host_id: String,
        command: SessionCommand,
        origin: Instant,
    },
    /// 会话线程建好了这一路的写队列。
    Attach {
        host_id: String,
        writer: WriteHandle,
    },
    /// 会话结束：丢掉这一路的状态。
    Detach { host_id: String },
    /// 会话线程要进重新激活：握手期间这一路停手，别把输入帧夹进锁步序列。
    ///
    /// `ack` 在收尾帧（放开按住的键）入队、这一路已停手之后触发：会话线程等到它，才入队压着的
    /// 帧确认并进入握手——`Hold` 之前已入队的输入帧因此都排在激活响应前面。
    Hold {
        host_id: String,
        ack: oneshot::Sender<()>,
    },
    /// 重新激活完成：这一路恢复编码发送。
    Resume { host_id: String },
}

/// 一条指令该去哪：键鼠走输入线程，其余留在会话线程（它们要借会话状态）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    Input,
    Session,
}

pub(crate) fn route(command: &SessionCommand) -> Route {
    match command {
        SessionCommand::Pointer(_) | SessionCommand::Keyboard(_) => Route::Input,
        SessionCommand::Resize { .. } | SessionCommand::Disconnect => Route::Session,
    }
}

pub(crate) fn spawn(
    mut events: mpsc::UnboundedReceiver<InputEvent>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("rdp-input".to_owned())
        .spawn(move || {
            let mut databases: HashMap<String, Database> = HashMap::new();
            let mut writers: HashMap<String, WriteHandle> = HashMap::new();
            let mut held: HashSet<String> = HashSet::new();
            while let Some(first) = events.blocking_recv() {
                let mut batch = vec![first];
                while batch.len() < BATCH_LIMIT {
                    match events.try_recv() {
                        Ok(next) => batch.push(next),
                        Err(_) => break,
                    }
                }
                let mut index = 0;
                while index < batch.len() {
                    match &batch[index] {
                        InputEvent::Command { host_id, .. } => {
                            // 同一台主机紧接着的指令收在一起：鼠标移动要合并，只能在连续的一段里合。
                            let mut commands = Vec::new();
                            let mut origin = Instant::now();
                            while let Some(InputEvent::Command {
                                host_id: id,
                                command,
                                origin: at,
                            }) = batch.get(index)
                            {
                                if id != host_id {
                                    break;
                                }
                                commands.push(*command);
                                origin = origin.min(*at);
                                index += 1;
                            }
                            send_host(host_id, commands, origin, &mut databases, &writers, &held);
                        }
                        InputEvent::Attach { host_id, writer } => {
                            writers.insert(host_id.clone(), writer.clone());
                            // 重连也是一次新的 Attach：状态机里记着的鼠标位置、还按着的键都属于上一条
                            // 连接，留着的话重连后第一次移到相同坐标会被当成「原地不动」吞掉。
                            databases.insert(host_id.clone(), Database::new());
                            held.remove(host_id);
                            index += 1;
                        }
                        InputEvent::Detach { host_id } => {
                            writers.remove(host_id);
                            databases.remove(host_id);
                            held.remove(host_id);
                            index += 1;
                        }
                        InputEvent::Hold { .. } => {
                            // 确认发送端只能被消费一次，所以把这一项整个取出来再处理；
                            // 换进去的占位已经处理过（`index` 随即前进），不会再被读到。
                            let InputEvent::Hold { host_id, ack } = std::mem::replace(
                                &mut batch[index],
                                InputEvent::Resume {
                                    host_id: String::new(),
                                },
                            ) else {
                                unreachable!("刚刚认出的就是暂停事件");
                            };
                            hold_host(&host_id, &mut databases, &writers, &mut held);
                            // 收尾帧已经入队、这一路已经停手：会话线程等的正是这一下。
                            let _ = ack.send(());
                            index += 1;
                        }
                        InputEvent::Resume { host_id } => {
                            held.remove(host_id);
                            index += 1;
                        }
                    }
                }
            }
        })
}

fn send_host(
    host_id: &str,
    commands: Vec<SessionCommand>,
    origin: Instant,
    databases: &mut HashMap<String, Database>,
    writers: &HashMap<String, WriteHandle>,
    held: &HashSet<String>,
) {
    if held.contains(host_id) {
        // 暂停期间一律丢弃：攒着等恢复就成了插进锁步握手的迟到帧。记 trace 是因为暂停那几秒里
        // 鼠标还在动，debug 会刷屏。
        trace!(host_id, "重新激活期间暂停输入，丢弃这一批指令");
        return;
    }
    let Some(writer) = writers.get(host_id) else {
        debug!(host_id, "这一路还没有写入口，丢弃输入帧");
        return;
    };
    let database = databases.entry(host_id.to_owned()).or_default();
    let mut events = Vec::new();
    for command in coalesce(commands) {
        match command {
            SessionCommand::Pointer(event) => events.extend(apply_pointer(database, event)),
            SessionCommand::Keyboard(event) => events.extend(apply_keyboard(database, event)),
            SessionCommand::Resize { .. } | SessionCommand::Disconnect => {}
        }
    }
    if events.is_empty() {
        return;
    }
    match encode_fastpath_input(&events) {
        Ok(frames) => queue_frames(writer, host_id, frames, Some(origin)),
        Err(source) => warn!(host_id, error = %source, "输入编码失败"),
    }
}

/// 这一路要进重新激活：先把按住的键鼠放开发出去，再停手。
///
/// 放开的那一帧必须现在发：暂停期间不攒帧，远端要是留着按住的键就一直收不到抬起。状态机本身留着
/// 不清——恢复之后还要接着用它的鼠标位置。
fn hold_host(
    host_id: &str,
    databases: &mut HashMap<String, Database>,
    writers: &HashMap<String, WriteHandle>,
    held: &mut HashSet<String>,
) {
    let Some(writer) = writers.get(host_id) else {
        return;
    };
    let database = databases.entry(host_id.to_owned()).or_default();
    let events = database.release_all().to_vec();
    if !events.is_empty() {
        match encode_fastpath_input(&events) {
            Ok(frames) => queue_frames(writer, host_id, frames, None),
            Err(source) => warn!(host_id, error = %source, "输入编码失败"),
        }
    }
    held.insert(host_id.to_owned());
}

/// 把编码好的帧放进写队列。队列已经关掉（会话结束）时丢帧并记一条 debug：界面上 `Engine::send`
/// 已经返回了 `true`，不记一笔的话这些帧消失得无声无息。
fn queue_frames(
    writer: &WriteHandle,
    host_id: &str,
    frames: Vec<Vec<u8>>,
    origin: Option<Instant>,
) {
    for bytes in frames {
        if !writer.send(bytes, origin) {
            debug!(host_id, "会话已结束，丢弃输入帧");
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use ironrdp_core::decode;
    use ironrdp_pdu::input::fast_path::{FastPathInput, FastPathInputEvent};
    use ironrdp_pdu::input::mouse::PointerFlags;
    use tokio::sync::mpsc;

    use super::*;
    use crate::command::SessionCommand;
    use crate::input::{PointerButton, PointerEvent};
    use crate::writer::{self, Outbound};

    fn drained(rx: &mut mpsc::UnboundedReceiver<Outbound>) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        while let Ok(outbound) = rx.try_recv() {
            match outbound {
                Outbound::Frame { bytes, .. } => frames.push(bytes),
                Outbound::Close => break,
            }
        }
        frames
    }

    /// 把一帧输入解回事件列表：合并、状态机、编码三步全走完之后只剩这一层能证明事件没被吞掉。
    fn events_of(frame: &[u8]) -> Vec<FastPathInputEvent> {
        decode::<FastPathInput>(frame)
            .expect("输入帧应能解出")
            .input_events()
            .to_vec()
    }

    fn mouse_flags(event: &FastPathInputEvent) -> PointerFlags {
        match event {
            FastPathInputEvent::MouseEvent(pdu) => pdu.flags,
            other => panic!("应是鼠标事件：{other:?}"),
        }
    }

    fn command(host_id: &str, command: SessionCommand) -> InputEvent {
        InputEvent::Command {
            host_id: host_id.to_owned(),
            command,
            origin: Instant::now(),
        }
    }

    /// 一条暂停事件与它要回的那个确认。
    fn hold(host_id: &str) -> (InputEvent, oneshot::Receiver<()>) {
        let (ack, waited) = oneshot::channel();
        (
            InputEvent::Hold {
                host_id: host_id.to_owned(),
                ack,
            },
            waited,
        )
    }

    #[test]
    fn consecutive_moves_for_one_host_become_a_single_frame() {
        let queue = writer::channel();
        let (tx, rx) = mpsc::unbounded_channel();
        let mut rx_out = queue.receiver;
        tx.send(InputEvent::Attach {
            host_id: "a".to_owned(),
            writer: queue.handle.clone(),
        })
        .expect("入队");
        tx.send(command(
            "a",
            SessionCommand::Pointer(PointerEvent::Moved { x: 1, y: 1 }),
        ))
        .expect("入队");
        tx.send(command(
            "a",
            SessionCommand::Pointer(PointerEvent::Moved { x: 2, y: 2 }),
        ))
        .expect("入队");
        tx.send(command(
            "a",
            SessionCommand::Pointer(PointerEvent::Moved { x: 3, y: 3 }),
        ))
        .expect("入队");
        drop(tx);

        let worker = spawn(rx).expect("起输入线程");
        worker.join().expect("输入线程");
        assert_eq!(drained(&mut rx_out).len(), 1, "三次移动合并成一帧");
    }

    #[test]
    fn a_press_and_a_release_are_kept_apart() {
        let queue = writer::channel();
        let (tx, rx) = mpsc::unbounded_channel();
        let mut rx_out = queue.receiver;
        tx.send(InputEvent::Attach {
            host_id: "a".to_owned(),
            writer: queue.handle.clone(),
        })
        .expect("入队");
        for pressed in [true, false] {
            tx.send(command(
                "a",
                SessionCommand::Pointer(PointerEvent::Button {
                    button: PointerButton::Left,
                    pressed,
                }),
            ))
            .expect("入队");
        }
        drop(tx);

        spawn(rx).expect("起输入线程").join().expect("输入线程");
        // 一个 PDU 最多带 255 个事件，按下与抬起同帧发出。
        let frames = drained(&mut rx_out);
        assert_eq!(frames.len(), 1, "按下与抬起同一帧发出");
        // 只数帧数的话「抬起被丢掉」也照样是一帧，所以要解出这一帧里的事件逐个认。
        let flags: Vec<PointerFlags> = events_of(&frames[0]).iter().map(mouse_flags).collect();
        assert_eq!(flags.len(), 2, "按下与抬起各一个事件");
        assert!(
            flags[0].contains(PointerFlags::DOWN | PointerFlags::LEFT_BUTTON),
            "第一个事件是按下：{flags:?}"
        );
        assert!(
            !flags[1].contains(PointerFlags::DOWN) && flags[1].contains(PointerFlags::LEFT_BUTTON),
            "第二个事件是抬起：{flags:?}"
        );
    }

    #[test]
    fn commands_for_a_host_that_was_never_attached_are_dropped() {
        let queue = writer::channel();
        let (tx, rx) = mpsc::unbounded_channel();
        let mut rx_out = queue.receiver;
        tx.send(command(
            "ghost",
            SessionCommand::Pointer(PointerEvent::Moved { x: 1, y: 1 }),
        ))
        .expect("入队");
        drop(tx);

        spawn(rx).expect("起输入线程").join().expect("输入线程");
        assert!(
            drained(&mut rx_out).is_empty(),
            "没有写入口的主机不该产生帧"
        );
    }

    #[test]
    fn detach_drops_the_state_of_that_host() {
        let first = writer::channel();
        let second = writer::channel();
        let (tx, rx) = mpsc::unbounded_channel();
        let mut rx_first = first.receiver;
        let mut rx_second = second.receiver;
        tx.send(InputEvent::Attach {
            host_id: "a".to_owned(),
            writer: first.handle.clone(),
        })
        .expect("入队");
        tx.send(command(
            "a",
            SessionCommand::Pointer(PointerEvent::Moved { x: 5, y: 5 }),
        ))
        .expect("入队");
        tx.send(InputEvent::Detach {
            host_id: "a".to_owned(),
        })
        .expect("入队");
        // 重连：新的一条写队列、重新 Attach。状态机若还记着上一次的位置，同一坐标这次不会产生帧。
        tx.send(InputEvent::Attach {
            host_id: "a".to_owned(),
            writer: second.handle.clone(),
        })
        .expect("入队");
        tx.send(command(
            "a",
            SessionCommand::Pointer(PointerEvent::Moved { x: 5, y: 5 }),
        ))
        .expect("入队");
        drop(tx);

        spawn(rx).expect("起输入线程").join().expect("输入线程");
        assert_eq!(
            drained(&mut rx_first).len(),
            1,
            "Detach 之前那一帧在旧队列里"
        );
        assert_eq!(
            drained(&mut rx_second).len(),
            1,
            "重新 Attach 之后同一坐标的移动要再产生一帧：状态机已重置"
        );
    }

    #[test]
    fn a_hold_releases_the_held_button_and_swallows_input_until_resume() {
        let queue = writer::channel();
        let (tx, rx) = mpsc::unbounded_channel();
        let mut rx_out = queue.receiver;
        tx.send(InputEvent::Attach {
            host_id: "a".to_owned(),
            writer: queue.handle.clone(),
        })
        .expect("入队");
        tx.send(command(
            "a",
            SessionCommand::Pointer(PointerEvent::Button {
                button: PointerButton::Left,
                pressed: true,
            }),
        ))
        .expect("入队");
        tx.send(command(
            "a",
            SessionCommand::Pointer(PointerEvent::Moved { x: 7, y: 7 }),
        ))
        .expect("入队");
        let (pause, waited) = hold("a");
        tx.send(pause).expect("入队");
        // 暂停期间的移动不能攒着：攒到恢复就成了插进锁步握手的迟到帧。
        tx.send(command(
            "a",
            SessionCommand::Pointer(PointerEvent::Moved { x: 9, y: 9 }),
        ))
        .expect("入队");
        tx.send(InputEvent::Resume {
            host_id: "a".to_owned(),
        })
        .expect("入队");
        tx.send(command(
            "a",
            SessionCommand::Pointer(PointerEvent::Moved { x: 11, y: 11 }),
        ))
        .expect("入队");
        drop(tx);

        spawn(rx).expect("起输入线程").join().expect("输入线程");
        waited.blocking_recv().expect("输入线程要确认已经停手");
        let frames = drained(&mut rx_out);
        assert_eq!(
            frames.len(),
            3,
            "按下与移动一帧、暂停时放开左键一帧、恢复后移动一帧；暂停期间的移动被丢弃"
        );
        let released: Vec<PointerFlags> = events_of(&frames[1]).iter().map(mouse_flags).collect();
        assert_eq!(released.len(), 1, "只放开按住的左键：{released:?}");
        assert!(
            !released[0].contains(PointerFlags::DOWN)
                && released[0].contains(PointerFlags::LEFT_BUTTON),
            "暂停时要把按住的键放开，远端不能留着按下状态：{released:?}"
        );
    }

    /// 会话线程等的就是这一刻：确认到手时，放开键的收尾帧必须已经在写队列里。
    ///
    /// 有了这一条，「`Hold` 之前已入队的输入帧都排在激活响应前面」才成立——会话线程是在确认之后
    /// 才入队压着的帧确认、才进入握手的。
    #[test]
    fn the_release_frame_is_queued_before_the_hold_is_acknowledged() {
        let queue = writer::channel();
        let (tx, rx) = mpsc::unbounded_channel();
        let mut rx_out = queue.receiver;
        tx.send(InputEvent::Attach {
            host_id: "a".to_owned(),
            writer: queue.handle.clone(),
        })
        .expect("入队");
        tx.send(command(
            "a",
            SessionCommand::Pointer(PointerEvent::Button {
                button: PointerButton::Left,
                pressed: true,
            }),
        ))
        .expect("入队");
        let (pause, waited) = hold("a");
        tx.send(pause).expect("入队");
        drop(tx);

        let worker = spawn(rx).expect("起输入线程");
        waited.blocking_recv().expect("输入线程要确认已经停手");

        let frames = drained(&mut rx_out);
        assert_eq!(
            frames.len(),
            2,
            "确认到手时，按下那一帧与放开那一帧都已经在写队列里"
        );
        let released: Vec<PointerFlags> = events_of(&frames[1]).iter().map(mouse_flags).collect();
        assert_eq!(released.len(), 1, "只放开按住的左键：{released:?}");
        assert!(
            !released[0].contains(PointerFlags::DOWN)
                && released[0].contains(PointerFlags::LEFT_BUTTON),
            "确认之前入队的是放开键的那一帧：{released:?}"
        );
        worker.join().expect("输入线程");
    }

    #[test]
    fn hold_and_resume_for_a_host_without_a_writer_do_nothing() {
        let (tx, rx) = mpsc::unbounded_channel();
        let (pause, waited) = hold("ghost");
        tx.send(pause).expect("入队");
        tx.send(InputEvent::Resume {
            host_id: "ghost".to_owned(),
        })
        .expect("入队");
        drop(tx);

        // 没有写入口就没有可发的帧、也没有状态机可停：不能 panic，但确认照样要给。
        spawn(rx).expect("起输入线程").join().expect("输入线程");
        waited
            .blocking_recv()
            .expect("没有写入口也要确认，不能让会话线程干等");
    }

    #[test]
    fn resize_and_disconnect_never_reach_the_input_thread() {
        assert!(matches!(
            route(&SessionCommand::Resize {
                width: 1,
                height: 1
            }),
            Route::Session
        ));
        assert!(matches!(route(&SessionCommand::Disconnect), Route::Session));
        assert!(matches!(
            route(&SessionCommand::Pointer(PointerEvent::Left)),
            Route::Input
        ));
    }
}
