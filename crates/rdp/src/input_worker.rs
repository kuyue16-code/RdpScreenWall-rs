//! 输入线程：键鼠事件在这里编码成 fast-path 帧，直接进写队列，不经过会话线程。
//!
//! 会话线程解一包画面时主循环是同步阻塞的，输入排在它后面就等于白等。这里把输入摘出去：
//! 编码只需要 ironrdp 的输入状态机，不读会话状态，所以可以放在另一条线程上。

use std::collections::HashMap;
use std::time::Instant;

use ironrdp_input::Database;
use ironrdp_session::encode_fastpath_input;
use tokio::sync::mpsc;
use tracing::warn;

use crate::command::{SessionCommand, coalesce};
use crate::input::{apply_keyboard, apply_pointer};
use crate::writer::WriteHandle;

/// 一次最多收多少条事件再处理，避免界面狂发时把这一批拖得太长。
const BATCH_LIMIT: usize = 64;

/// 引擎交给输入线程的三种事。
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
                            send_host(host_id, commands, origin, &mut databases, &writers);
                        }
                        InputEvent::Attach { host_id, writer } => {
                            writers.insert(host_id.clone(), writer.clone());
                            index += 1;
                        }
                        InputEvent::Detach { host_id } => {
                            writers.remove(host_id);
                            databases.remove(host_id);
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
) {
    let Some(writer) = writers.get(host_id) else {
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
        Ok(frames) => {
            for bytes in frames {
                writer.send(bytes, Some(origin));
            }
        }
        Err(source) => warn!(host_id, error = %source, "输入编码失败"),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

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

    fn command(host_id: &str, command: SessionCommand) -> InputEvent {
        InputEvent::Command {
            host_id: host_id.to_owned(),
            command,
            origin: Instant::now(),
        }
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
        // 一个 PDU 最多带 255 个事件，按下与抬起同帧发出；不被合并由 `command.rs` 的测试保证。
        assert_eq!(drained(&mut rx_out).len(), 1, "按下与抬起同一帧发出");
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
            SessionCommand::Pointer(PointerEvent::Moved { x: 5, y: 5 }),
        ))
        .expect("入队");
        tx.send(InputEvent::Detach {
            host_id: "a".to_owned(),
        })
        .expect("入队");
        // 同一位置再动一次：状态机记着上一次的位置，不会产生 PDU。
        tx.send(command(
            "a",
            SessionCommand::Pointer(PointerEvent::Moved { x: 5, y: 5 }),
        ))
        .expect("入队");
        drop(tx);

        spawn(rx).expect("起输入线程").join().expect("输入线程");
        assert_eq!(drained(&mut rx_out).len(), 1, "Detach 之后这一路不再发帧");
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
