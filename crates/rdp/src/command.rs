//! UI → 会话任务的指令。
//!
//! 通道是有界的，UI 跟不上或者网络卡住时不能无限堆积：连续的高频鼠标移动在发送前先合并成
//! 最后一条，其余指令（点击、按键、滚轮、resize、断开）保持原顺序原样下发。

use crate::input::{KeyboardEvent, PointerEvent};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SessionCommand {
    Pointer(PointerEvent),
    Keyboard(KeyboardEvent),
    /// 请求远端改成这个尺寸（由 `display::normalize` 规整过）。
    Resize {
        width: u16,
        height: u16,
    },
    /// 主动断开：会话任务发出优雅关机请求后结束。
    Disconnect,
}

/// 把连续的鼠标移动压成一条，其余指令原样保留。
pub fn coalesce(commands: Vec<SessionCommand>) -> Vec<SessionCommand> {
    let mut merged = Vec::with_capacity(commands.len());
    for command in commands {
        if let SessionCommand::Pointer(PointerEvent::Moved { x, y }) = command {
            if let Some(SessionCommand::Pointer(PointerEvent::Moved {
                x: last_x,
                y: last_y,
            })) = merged.last_mut()
            {
                *last_x = x;
                *last_y = y;
                continue;
            }
        }
        merged.push(command);
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    fn moved(x: u16, y: u16) -> SessionCommand {
        SessionCommand::Pointer(PointerEvent::Moved { x, y })
    }

    fn left_click(pressed: bool) -> SessionCommand {
        SessionCommand::Pointer(PointerEvent::Button {
            button: crate::input::PointerButton::Left,
            pressed,
        })
    }

    fn key_a(pressed: bool) -> SessionCommand {
        SessionCommand::Keyboard(KeyboardEvent::Scancode {
            extended: false,
            code: 0x1e,
            pressed,
        })
    }

    #[test]
    fn consecutive_moves_keep_only_the_last_one() {
        let merged = coalesce(vec![moved(1, 1), moved(2, 2), moved(3, 3)]);
        assert_eq!(merged, vec![moved(3, 3)]);
    }

    #[test]
    fn a_move_before_a_click_is_not_dropped() {
        let merged = coalesce(vec![
            moved(1, 1),
            left_click(true),
            moved(2, 2),
            moved(3, 3),
        ]);
        assert_eq!(merged, vec![moved(1, 1), left_click(true), moved(3, 3)]);
    }

    #[test]
    fn moves_separated_by_a_keystroke_are_all_kept() {
        let merged = coalesce(vec![moved(1, 1), key_a(true), moved(2, 2)]);
        assert_eq!(merged, vec![moved(1, 1), key_a(true), moved(2, 2)]);
    }

    #[test]
    fn other_commands_pass_through_in_order() {
        let commands = vec![
            SessionCommand::Resize {
                width: 1280,
                height: 720,
            },
            left_click(false),
            SessionCommand::Disconnect,
        ];
        assert_eq!(coalesce(commands.clone()), commands);
    }

    #[test]
    fn wheel_events_are_never_merged() {
        let wheel = |notches: i16| {
            SessionCommand::Pointer(PointerEvent::Wheel {
                vertical: true,
                notches,
            })
        };
        let commands = vec![wheel(1), wheel(1), wheel(-1)];
        assert_eq!(coalesce(commands.clone()), commands);
    }
}
