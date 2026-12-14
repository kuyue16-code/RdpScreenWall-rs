//! 输入事件的协议侧表示。
//!
//! UI 把 egui 的原始事件翻译成这里的中性事件（`crates/rdp` 不允许依赖 egui），本模块负责两件
//! 与协议有关的事：把画面上的坐标换算成远程桌面坐标，以及把事件交给 ironrdp 的输入状态机、
//! 拿到真正要发给服务端的 fast-path 事件。
//!
//! 状态机（[`Database`]）会记住按键与鼠标位置，因此「重复的按下」「原地移动」这类不会产生
//! PDU 的事件会返回空列表，会话任务据此跳过发送。

use ironrdp_input::{Database, MouseButton, MousePosition, Operation, Scancode, WheelRotations};
use ironrdp_pdu::input::fast_path::FastPathInputEvent;

use crate::input::PointerButton::{Left, Middle, Right, X1, X2};

/// 远程桌面的像素尺寸。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DesktopSize {
    pub width: u16,
    pub height: u16,
}

/// 一路会话当前帧「画在窗口里占多大」与「远程实际多大」的对应关系，用来换算鼠标坐标。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Viewport {
    /// 画面绘制区域的宽高（窗口逻辑像素）。
    pub draw_width: f32,
    pub draw_height: f32,
    pub desktop: DesktopSize,
}

impl Viewport {
    /// 把鼠标在绘制区域内的坐标（原点=画面左上角）换算成远程桌面像素坐标，越界夹在画面内。
    pub fn map_position(&self, x: f32, y: f32) -> (u16, u16) {
        (
            scale_axis(x, self.draw_width, self.desktop.width),
            scale_axis(y, self.draw_height, self.desktop.height),
        )
    }
}

/// 单轴换算：绘制区域量不出尺寸（0 或 NaN）时一律当作画面左上角，不能让它除出 NaN。
fn scale_axis(value: f32, drawn: f32, desktop: u16) -> u16 {
    if !drawn.is_finite() || drawn <= 0.0 || desktop == 0 {
        return 0;
    }
    let scaled = f64::from(value.max(0.0)) * f64::from(desktop) / f64::from(drawn);
    scaled.floor().clamp(0.0, f64::from(desktop) - 1.0) as u16
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerButton {
    Left,
    Right,
    Middle,
    /// 浏览器后退键
    X1,
    /// 浏览器前进键
    X2,
}

impl PointerButton {
    pub fn to_ironrdp(self) -> MouseButton {
        match self {
            Left => MouseButton::Left,
            Right => MouseButton::Right,
            Middle => MouseButton::Middle,
            X1 => MouseButton::X1,
            X2 => MouseButton::X2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PointerEvent {
    /// 坐标必须是远程桌面坐标（由 [`Viewport::map_position`] 得到）。
    Moved { x: u16, y: u16 },
    Button {
        button: PointerButton,
        pressed: bool,
    },
    /// 滚轮；`notches` 为正数表示向上滚动（远离使用者）。
    Wheel { vertical: bool, notches: i16 },
    /// 鼠标离开画面：放开所有按住的键鼠，免得远端卡在按住状态。
    Left,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyboardEvent {
    Scancode {
        extended: bool,
        code: u8,
        pressed: bool,
    },
    Unicode {
        character: char,
        pressed: bool,
    },
}

/// 一格滚轮对应的滚动量（与 Win32 `WHEEL_DELTA` 一致）。
const WHEEL_DELTA: i32 = 120;

/// 把鼠标事件交给状态机，返回要发给服务端的 PDU。
pub fn apply_pointer(database: &mut Database, event: PointerEvent) -> Vec<FastPathInputEvent> {
    let operations = match event {
        PointerEvent::Moved { x, y } => vec![Operation::MouseMove(MousePosition { x, y })],
        PointerEvent::Button { button, pressed } => vec![if pressed {
            Operation::MouseButtonPressed(button.to_ironrdp())
        } else {
            Operation::MouseButtonReleased(button.to_ironrdp())
        }],
        PointerEvent::Wheel { vertical, notches } => {
            let units =
                (i32::from(notches) * WHEEL_DELTA).clamp(i32::from(i16::MIN), i32::from(i16::MAX));
            vec![Operation::WheelRotations(WheelRotations {
                is_vertical: vertical,
                rotation_units: units as i16,
            })]
        }
        // 离开画面时不只放开鼠标，键盘也一起放开：用户常常是按着键把鼠标移出去的。
        PointerEvent::Left => return database.release_all().to_vec(),
    };
    database.apply(operations).to_vec()
}

/// 把键盘事件交给状态机，返回要发给服务端的 PDU。
pub fn apply_keyboard(database: &mut Database, event: KeyboardEvent) -> Vec<FastPathInputEvent> {
    let operations = match event {
        KeyboardEvent::Scancode {
            extended,
            code,
            pressed,
        } => vec![if pressed {
            Operation::KeyPressed(Scancode::from_u8(extended, code))
        } else {
            Operation::KeyReleased(Scancode::from_u8(extended, code))
        }],
        KeyboardEvent::Unicode { character, pressed } => vec![if pressed {
            Operation::UnicodeKeyPressed(character)
        } else {
            Operation::UnicodeKeyReleased(character)
        }],
    };
    database.apply(operations).to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    use ironrdp_pdu::input::MousePdu;
    use ironrdp_pdu::input::fast_path::KeyboardFlags;
    use ironrdp_pdu::input::mouse::PointerFlags;

    fn viewport(draw: (f32, f32), desktop: (u16, u16)) -> Viewport {
        Viewport {
            draw_width: draw.0,
            draw_height: draw.1,
            desktop: DesktopSize {
                width: desktop.0,
                height: desktop.1,
            },
        }
    }

    #[test]
    fn position_is_scaled_to_remote_resolution() {
        let viewport = viewport((640.0, 360.0), (1920, 1080));
        assert_eq!(viewport.map_position(320.0, 180.0), (960, 540));
    }

    #[test]
    fn identity_viewport_maps_one_to_one() {
        let viewport = viewport((1280.0, 1024.0), (1280, 1024));
        assert_eq!(viewport.map_position(17.0, 43.0), (17, 43));
    }

    #[test]
    fn position_past_the_far_edge_is_clamped_inside_the_desktop() {
        let viewport = viewport((640.0, 360.0), (1920, 1080));
        assert_eq!(viewport.map_position(640.0, 360.0), (1919, 1079));
    }

    #[test]
    fn negative_position_is_clamped_to_the_top_left() {
        let viewport = viewport((640.0, 360.0), (1920, 1080));
        assert_eq!(viewport.map_position(-12.0, -3.0), (0, 0));
    }

    #[test]
    fn zero_sized_draw_area_does_not_panic() {
        let viewport = viewport((0.0, 0.0), (1920, 1080));
        assert_eq!(viewport.map_position(0.0, 0.0), (0, 0));
    }

    #[test]
    fn move_sends_a_pointer_move_at_the_given_desktop_position() {
        let mut database = Database::new();
        assert_eq!(
            apply_pointer(&mut database, PointerEvent::Moved { x: 100, y: 50 }),
            vec![FastPathInputEvent::MouseEvent(MousePdu {
                flags: PointerFlags::MOVE,
                number_of_wheel_rotation_units: 0,
                x_position: 100,
                y_position: 50,
            })]
        );
    }

    #[test]
    fn move_to_the_same_position_sends_nothing() {
        let mut database = Database::new();
        apply_pointer(&mut database, PointerEvent::Moved { x: 100, y: 50 });
        assert!(apply_pointer(&mut database, PointerEvent::Moved { x: 100, y: 50 }).is_empty());
    }

    #[test]
    fn right_button_press_is_a_down_event_at_the_current_position() {
        let mut database = Database::new();
        apply_pointer(&mut database, PointerEvent::Moved { x: 640, y: 480 });
        assert_eq!(
            apply_pointer(
                &mut database,
                PointerEvent::Button {
                    button: Right,
                    pressed: true
                }
            ),
            vec![FastPathInputEvent::MouseEvent(MousePdu {
                flags: PointerFlags::DOWN | PointerFlags::RIGHT_BUTTON,
                number_of_wheel_rotation_units: 0,
                x_position: 640,
                y_position: 480,
            })]
        );
    }

    #[test]
    fn button_release_drops_the_down_flag() {
        let mut database = Database::new();
        apply_pointer(
            &mut database,
            PointerEvent::Button {
                button: Left,
                pressed: true,
            },
        );
        assert_eq!(
            apply_pointer(
                &mut database,
                PointerEvent::Button {
                    button: Left,
                    pressed: false,
                }
            ),
            vec![FastPathInputEvent::MouseEvent(MousePdu {
                flags: PointerFlags::LEFT_BUTTON,
                number_of_wheel_rotation_units: 0,
                x_position: 0,
                y_position: 0,
            })]
        );
    }

    #[test]
    fn middle_button_maps_to_the_middle_pointer_flag() {
        let mut database = Database::new();
        let events = apply_pointer(
            &mut database,
            PointerEvent::Button {
                button: Middle,
                pressed: true,
            },
        );
        assert_eq!(
            events,
            vec![FastPathInputEvent::MouseEvent(MousePdu {
                flags: PointerFlags::DOWN | PointerFlags::MIDDLE_BUTTON_OR_WHEEL,
                number_of_wheel_rotation_units: 0,
                x_position: 0,
                y_position: 0,
            })]
        );
    }

    #[test]
    fn extra_buttons_go_over_the_extended_mouse_channel() {
        let mut database = Database::new();
        let events = apply_pointer(
            &mut database,
            PointerEvent::Button {
                button: X1,
                pressed: true,
            },
        );
        let FastPathInputEvent::MouseEventEx(ex) = events.first().expect("应产生一条扩展鼠标事件")
        else {
            panic!("后退键应走 MouseInputEx，实际 {events:?}");
        };
        assert!(
            ex.flags
                .contains(ironrdp_pdu::input::mouse_x::PointerXFlags::DOWN)
        );
    }

    #[test]
    fn one_wheel_notch_is_one_hundred_and_twenty_rotation_units() {
        let mut database = Database::new();
        let events = apply_pointer(
            &mut database,
            PointerEvent::Wheel {
                vertical: true,
                notches: 1,
            },
        );
        assert_eq!(
            events,
            vec![FastPathInputEvent::MouseEvent(MousePdu {
                flags: PointerFlags::VERTICAL_WHEEL,
                number_of_wheel_rotation_units: 120,
                x_position: 0,
                y_position: 0,
            })]
        );

        // 新版协议库把「一次事件里滚了 3 格」的 360 夹到 wire 的 9 位有符号范围
        // (-256..=255)：滚轮单次最多 2 格多一点，再大就按 255 送。
        assert_eq!(
            apply_pointer(
                &mut database,
                PointerEvent::Wheel {
                    vertical: true,
                    notches: 3,
                }
            ),
            vec![FastPathInputEvent::MouseEvent(MousePdu {
                flags: PointerFlags::VERTICAL_WHEEL,
                number_of_wheel_rotation_units: 255,
                x_position: 0,
                y_position: 0,
            })]
        );
    }

    #[test]
    fn scrolling_down_uses_negative_rotation_units() {
        let mut database = Database::new();
        let events = apply_pointer(
            &mut database,
            PointerEvent::Wheel {
                vertical: true,
                notches: -2,
            },
        );
        let FastPathInputEvent::MouseEvent(pdu) = events.first().expect("应产生一条鼠标事件")
        else {
            panic!("滚轮应产生鼠标 PDU，实际 {events:?}");
        };
        assert_eq!(pdu.number_of_wheel_rotation_units, -240);
    }

    #[test]
    fn leaving_the_picture_releases_the_held_button() {
        let mut database = Database::new();
        apply_pointer(
            &mut database,
            PointerEvent::Button {
                button: Right,
                pressed: true,
            },
        );
        assert_eq!(
            apply_pointer(&mut database, PointerEvent::Left),
            vec![FastPathInputEvent::MouseEvent(MousePdu {
                flags: PointerFlags::RIGHT_BUTTON,
                number_of_wheel_rotation_units: 0,
                x_position: 0,
                y_position: 0,
            })]
        );
    }

    #[test]
    fn scancode_press_carries_the_extended_flag() {
        let mut database = Database::new();
        assert_eq!(
            apply_keyboard(
                &mut database,
                KeyboardEvent::Scancode {
                    extended: true,
                    code: 0x1d,
                    pressed: true,
                }
            ),
            vec![FastPathInputEvent::KeyboardEvent(
                KeyboardFlags::EXTENDED,
                0x1d
            )]
        );
    }

    #[test]
    fn scancode_release_sets_the_release_flag() {
        let mut database = Database::new();
        apply_keyboard(
            &mut database,
            KeyboardEvent::Scancode {
                extended: false,
                code: 0x1e,
                pressed: true,
            },
        );
        assert_eq!(
            apply_keyboard(
                &mut database,
                KeyboardEvent::Scancode {
                    extended: false,
                    code: 0x1e,
                    pressed: false,
                }
            ),
            vec![FastPathInputEvent::KeyboardEvent(
                KeyboardFlags::RELEASE,
                0x1e
            )]
        );
    }

    #[test]
    fn unicode_character_is_sent_as_utf16_key_press() {
        let mut database = Database::new();
        assert_eq!(
            apply_keyboard(
                &mut database,
                KeyboardEvent::Unicode {
                    character: '中',
                    pressed: true,
                }
            ),
            vec![FastPathInputEvent::UnicodeKeyboardEvent(
                KeyboardFlags::empty(),
                '中' as u16
            )]
        );
    }

    #[test]
    fn unicode_release_is_sent_when_the_key_is_up() {
        let mut database = Database::new();
        apply_keyboard(
            &mut database,
            KeyboardEvent::Unicode {
                character: 'a',
                pressed: true,
            },
        );
        assert_eq!(
            apply_keyboard(
                &mut database,
                KeyboardEvent::Unicode {
                    character: 'a',
                    pressed: false,
                }
            ),
            vec![FastPathInputEvent::UnicodeKeyboardEvent(
                KeyboardFlags::RELEASE,
                u16::from(b'a')
            )]
        );
    }

    #[test]
    fn button_kinds_cover_every_ironrdp_button() {
        assert_eq!(Left.to_ironrdp(), MouseButton::Left);
        assert_eq!(Right.to_ironrdp(), MouseButton::Right);
        assert_eq!(Middle.to_ironrdp(), MouseButton::Middle);
        assert_eq!(X1.to_ironrdp(), MouseButton::X1);
        assert_eq!(X2.to_ironrdp(), MouseButton::X2);
    }
}
