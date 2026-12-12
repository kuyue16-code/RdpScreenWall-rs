//! egui 按键事件 → RDP 键盘事件。
//!
//! RDP 的键盘通道发的是 PS/2 set 1 扫描码，具体上屏成什么字符由服务端键盘布局决定；egui 递给
//! 我们的却是「逻辑键」（按 US 布局命名）。这里按 US 物理布局把逻辑键还原成扫描码：英文键盘完全
//! 正确，非 US 布局上少数符号键会落到 US 布局的物理位置——这种符号用剪贴板送过去更可靠。
//!
//! 中文输入不需要本地输入法：按键以扫描码发到远端，由远端自己的输入法合成。输入法已经在上屏时
//! 交给我们一串文本的情况（`Event::Text`），走 [`text_events`] 的 Unicode 通道。

use egui::Key;
use egui::MouseWheelUnit;
use rdp_wall_rdp::input::KeyboardEvent;

/// 一次按键（或松开）对应的 RDP 键盘事件；`None` 表示这个键发不出去。
///
/// 发不出去的是多媒体 / 浏览器键，以及 Pause：Pause 在 PS/2 上是一串 E1 前缀序列，扫描码字段
/// 装不下，硬发一个字节会让远端收到别的键。
pub fn key_event(key: Key, pressed: bool) -> Option<KeyboardEvent> {
    let (extended, code) = scan_code(key)?;
    Some(KeyboardEvent::Scancode {
        extended,
        code,
        pressed,
    })
}

/// 输入法合成出来的文本 → Unicode 按下 + 松开。
///
/// ASCII 一律丢掉：英文按键已经按扫描码发过一遍，再走一次 Unicode 通道就会重复上屏。
pub fn text_events(text: &str) -> Vec<KeyboardEvent> {
    text.chars()
        .filter(|character| !character.is_ascii())
        .flat_map(|character| {
            [
                KeyboardEvent::Unicode {
                    character,
                    pressed: true,
                },
                KeyboardEvent::Unicode {
                    character,
                    pressed: false,
                },
            ]
        })
        .collect()
}

/// 一次按键（或松开）要发给远端的全部事件。
///
/// 绝大多数键就是一条扫描码事件。`Copy` / `Cut` / `Paste` 不一样：那是 egui-winit 把 Ctrl+X/C/V
/// 换出来的伪键，换完就不再投递原始按键了，而远端只认扫描码，所以这里还原成「Ctrl + 字母」两步。
pub fn key_events(key: Key, pressed: bool) -> Vec<KeyboardEvent> {
    let letter = match key {
        Key::Copy => Key::C,
        Key::Cut => Key::X,
        Key::Paste => Key::V,
        _ => return key_event(key, pressed).into_iter().collect(),
    };
    let control = key_event(Key::ControlLeft, pressed);
    let character = key_event(letter, pressed);
    match (control, character) {
        (Some(control), Some(character)) if pressed => vec![control, character],
        (Some(control), Some(character)) => vec![character, control],
        _ => Vec::new(),
    }
}

/// 一个伪键（Copy / Cut / Paste）从按下到松开的完整一轮，顺序与手敲一致：
/// Ctrl 按下 → 字母按下 → 字母松开 → Ctrl 松开。发给远端和代发都走这一条。
pub fn combo_events(key: Key) -> Vec<KeyboardEvent> {
    key_events(key, true)
        .into_iter()
        .chain(key_events(key, false))
        .collect()
}

/// 一格滚轮对应的触控板位移（点）。
const POINTS_PER_NOTCH: f32 = 24.0;

/// 滚轮位移 → 滚动格数，正数表示向上滚。
///
/// Windows 上鼠标滚轮一格报的是 `Line` 单位 1.0，触控板报的是 `Point`（点），按 24 点折一格。
/// `Line` / `Page` 即使不足一格也至少滚一格：一格都动不了比多滚半格难受得多。
pub fn wheel_notches(unit: MouseWheelUnit, delta: f32) -> i16 {
    if !delta.is_finite() || delta == 0.0 {
        return 0;
    }
    let lines = match unit {
        MouseWheelUnit::Point => delta / POINTS_PER_NOTCH,
        MouseWheelUnit::Line | MouseWheelUnit::Page => delta,
    };
    let mut notches = lines.round();
    if notches == 0.0 && !matches!(unit, MouseWheelUnit::Point) {
        notches = delta.signum();
    }
    notches.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
}

fn scan_code(key: Key) -> Option<(bool, u8)> {
    let plain = |code: u8| (false, code);
    let extended = |code: u8| (true, code);
    Some(match key {
        // 编辑与光标
        Key::Backspace => plain(0x0E),
        Key::Tab => plain(0x0F),
        Key::Enter => plain(0x1C),
        Key::Escape => plain(0x01),
        Key::Space => plain(0x39),
        Key::Insert => extended(0x52),
        Key::Delete => extended(0x53),
        Key::Home => extended(0x47),
        Key::End => extended(0x4F),
        Key::PageUp => extended(0x49),
        Key::PageDown => extended(0x51),
        Key::ArrowLeft => extended(0x4B),
        Key::ArrowUp => extended(0x48),
        Key::ArrowRight => extended(0x4D),
        Key::ArrowDown => extended(0x50),
        // 主键盘字母
        Key::A => plain(0x1E),
        Key::B => plain(0x30),
        Key::C => plain(0x2E),
        Key::D => plain(0x20),
        Key::E => plain(0x12),
        Key::F => plain(0x21),
        Key::G => plain(0x22),
        Key::H => plain(0x23),
        Key::I => plain(0x17),
        Key::J => plain(0x24),
        Key::K => plain(0x25),
        Key::L => plain(0x26),
        Key::M => plain(0x32),
        Key::N => plain(0x31),
        Key::O => plain(0x18),
        Key::P => plain(0x19),
        Key::Q => plain(0x10),
        Key::R => plain(0x13),
        Key::S => plain(0x1F),
        Key::T => plain(0x14),
        Key::U => plain(0x16),
        Key::V => plain(0x2F),
        Key::W => plain(0x11),
        Key::X => plain(0x2D),
        Key::Y => plain(0x15),
        Key::Z => plain(0x2C),
        // 主键盘数字（egui 不区分小键盘，小键盘数字按主键盘发）
        Key::Num1 => plain(0x02),
        Key::Num2 => plain(0x03),
        Key::Num3 => plain(0x04),
        Key::Num4 => plain(0x05),
        Key::Num5 => plain(0x06),
        Key::Num6 => plain(0x07),
        Key::Num7 => plain(0x08),
        Key::Num8 => plain(0x09),
        Key::Num9 => plain(0x0A),
        Key::Num0 => plain(0x0B),
        // 符号（带 Shift 的写法落在同一个物理键上）
        Key::Minus => plain(0x0C),
        Key::Equals | Key::Plus => plain(0x0D),
        Key::OpenBracket | Key::OpenCurlyBracket => plain(0x1A),
        Key::CloseBracket | Key::CloseCurlyBracket => plain(0x1B),
        Key::Semicolon | Key::Colon => plain(0x27),
        Key::Quote => plain(0x28),
        Key::Backtick => plain(0x29),
        Key::Backslash | Key::Pipe => plain(0x2B),
        Key::Comma => plain(0x33),
        Key::Period => plain(0x34),
        Key::Slash | Key::Questionmark => plain(0x35),
        Key::Exclamationmark => plain(0x02),
        Key::IntlBackslash => plain(0x56),
        // 功能键
        Key::F1 => plain(0x3B),
        Key::F2 => plain(0x3C),
        Key::F3 => plain(0x3D),
        Key::F4 => plain(0x3E),
        Key::F5 => plain(0x3F),
        Key::F6 => plain(0x40),
        Key::F7 => plain(0x41),
        Key::F8 => plain(0x42),
        Key::F9 => plain(0x43),
        Key::F10 => plain(0x44),
        Key::F11 => plain(0x57),
        Key::F12 => plain(0x58),
        // 修饰键（分左右：右 Ctrl / 右 Alt / Win 是扩展键，右 Shift 不是）
        Key::ShiftLeft => plain(0x2A),
        Key::ShiftRight => plain(0x36),
        Key::ControlLeft => plain(0x1D),
        Key::ControlRight => extended(0x1D),
        Key::AltLeft => plain(0x38),
        Key::AltRight => extended(0x38),
        Key::SuperLeft => extended(0x5B),
        Key::SuperRight => extended(0x5C),
        Key::Menu => extended(0x5D),
        // 锁定位与系统键
        Key::CapsLock => plain(0x3A),
        Key::NumLock => extended(0x45),
        Key::ScrollLock => plain(0x46),
        Key::PrintScreen => extended(0x37),
        Key::Clear => extended(0x4C),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::combo_events;
    use super::key_event;
    use super::key_events;
    use super::text_events;
    use super::wheel_notches;
    use egui::Key;
    use egui::MouseWheelUnit;
    use rdp_wall_rdp::input::KeyboardEvent;

    #[test]
    fn letter_a_press_is_ps2_scan_code_1e() {
        assert_eq!(
            key_event(Key::A, true),
            Some(KeyboardEvent::Scancode {
                extended: false,
                code: 0x1E,
                pressed: true
            })
        );
    }

    #[test]
    fn key_release_keeps_the_same_scan_code() {
        assert_eq!(
            key_event(Key::Enter, false),
            Some(KeyboardEvent::Scancode {
                extended: false,
                code: 0x1C,
                pressed: false
            })
        );
    }

    #[test]
    fn arrow_up_is_an_extended_scan_code() {
        assert_eq!(
            key_event(Key::ArrowUp, true),
            Some(KeyboardEvent::Scancode {
                extended: true,
                code: 0x48,
                pressed: true
            })
        );
    }

    #[test]
    fn digits_use_the_main_row_codes() {
        assert_eq!(
            key_event(Key::Num1, true),
            Some(KeyboardEvent::Scancode {
                extended: false,
                code: 0x02,
                pressed: true
            })
        );
        assert_eq!(
            key_event(Key::Num0, true),
            Some(KeyboardEvent::Scancode {
                extended: false,
                code: 0x0B,
                pressed: true
            })
        );
    }

    #[test]
    fn left_and_right_control_differ_only_by_side() {
        assert_eq!(
            key_event(Key::ControlLeft, true),
            Some(KeyboardEvent::Scancode {
                extended: false,
                code: 0x1D,
                pressed: true
            })
        );
        assert_eq!(
            key_event(Key::ControlRight, true),
            Some(KeyboardEvent::Scancode {
                extended: true,
                code: 0x1D,
                pressed: true
            })
        );
    }

    #[test]
    fn right_shift_is_not_an_extended_key() {
        assert_eq!(
            key_event(Key::ShiftLeft, true),
            Some(KeyboardEvent::Scancode {
                extended: false,
                code: 0x2A,
                pressed: true
            })
        );
        assert_eq!(
            key_event(Key::ShiftRight, true),
            Some(KeyboardEvent::Scancode {
                extended: false,
                code: 0x36,
                pressed: true
            })
        );
    }

    #[test]
    fn windows_keys_are_extended() {
        assert_eq!(
            key_event(Key::SuperLeft, true),
            Some(KeyboardEvent::Scancode {
                extended: true,
                code: 0x5B,
                pressed: true
            })
        );
        assert_eq!(
            key_event(Key::Menu, true),
            Some(KeyboardEvent::Scancode {
                extended: true,
                code: 0x5D,
                pressed: true
            })
        );
    }

    #[test]
    fn function_keys_have_their_own_codes() {
        assert_eq!(
            key_event(Key::F1, true),
            Some(KeyboardEvent::Scancode {
                extended: false,
                code: 0x3B,
                pressed: true
            })
        );
        assert_eq!(
            key_event(Key::F12, true),
            Some(KeyboardEvent::Scancode {
                extended: false,
                code: 0x58,
                pressed: true
            })
        );
    }

    #[test]
    fn media_keys_have_no_scan_code() {
        assert_eq!(key_event(Key::MediaPlayPause, true), None);
    }

    #[test]
    fn pause_cannot_be_expressed_as_one_scan_code() {
        assert_eq!(key_event(Key::Pause, true), None);
    }

    #[test]
    fn ascii_text_is_not_sent_again_as_unicode() {
        assert!(text_events("aA1 ,;").is_empty(), "ASCII 已经由扫描码发过了");
    }

    #[test]
    fn input_method_text_goes_through_unicode_press_and_release() {
        assert_eq!(
            text_events("中"),
            vec![
                KeyboardEvent::Unicode {
                    character: '中',
                    pressed: true
                },
                KeyboardEvent::Unicode {
                    character: '中',
                    pressed: false
                },
            ]
        );
    }

    #[test]
    fn one_wheel_click_is_one_notch() {
        assert_eq!(wheel_notches(MouseWheelUnit::Line, 1.0), 1);
        assert_eq!(wheel_notches(MouseWheelUnit::Line, -1.0), -1);
    }

    #[test]
    fn a_partial_wheel_line_still_scrolls() {
        assert_eq!(wheel_notches(MouseWheelUnit::Line, 0.4), 1);
        assert_eq!(wheel_notches(MouseWheelUnit::Line, -0.4), -1);
    }

    #[test]
    fn trackpad_points_are_grouped_into_notches() {
        assert_eq!(wheel_notches(MouseWheelUnit::Point, 60.0), 3);
        assert_eq!(wheel_notches(MouseWheelUnit::Point, -24.0), -1);
        assert_eq!(
            wheel_notches(MouseWheelUnit::Point, 5.0),
            0,
            "太小的触控板位移不该滚动"
        );
    }

    #[test]
    fn one_page_is_one_notch() {
        assert_eq!(wheel_notches(MouseWheelUnit::Page, 2.0), 2);
    }

    #[test]
    fn nothing_to_scroll_and_nan_scroll_nothing() {
        assert_eq!(wheel_notches(MouseWheelUnit::Line, 0.0), 0);
        assert_eq!(wheel_notches(MouseWheelUnit::Point, f32::NAN), 0);
    }

    #[test]
    fn a_huge_delta_is_clamped_to_the_protocol_range() {
        assert_eq!(wheel_notches(MouseWheelUnit::Line, 1_000_000.0), i16::MAX);
    }

    #[test]
    fn a_plain_key_becomes_one_event() {
        assert_eq!(
            key_events(Key::A, true),
            vec![KeyboardEvent::Scancode {
                extended: false,
                code: 0x1E,
                pressed: true
            }]
        );
    }

    #[test]
    fn egui_copy_pseudo_key_is_sent_as_ctrl_plus_c() {
        // egui-winit 会把 Ctrl+C 换成 Key::Copy 并吞掉原来的按键，远端只认扫描码。
        let control = KeyboardEvent::Scancode {
            extended: false,
            code: 0x1D,
            pressed: true,
        };
        let c_press = KeyboardEvent::Scancode {
            extended: false,
            code: 0x2E,
            pressed: true,
        };
        let c_release = KeyboardEvent::Scancode {
            extended: false,
            code: 0x2E,
            pressed: false,
        };
        let control_release = KeyboardEvent::Scancode {
            extended: false,
            code: 0x1D,
            pressed: false,
        };
        assert_eq!(key_events(Key::Copy, true), vec![control, c_press]);
        assert_eq!(
            key_events(Key::Copy, false),
            vec![c_release, control_release]
        );
    }

    #[test]
    fn paste_and_cut_pseudo_keys_expand_the_same_way() {
        assert_eq!(key_events(Key::Paste, true).len(), 2);
        assert_eq!(key_events(Key::Cut, true).len(), 2);
        assert_eq!(
            key_events(Key::Paste, true)[1],
            KeyboardEvent::Scancode {
                extended: false,
                code: 0x2F,
                pressed: true
            }
        );
        assert_eq!(
            key_events(Key::Cut, true)[1],
            KeyboardEvent::Scancode {
                extended: false,
                code: 0x2D,
                pressed: true
            }
        );
    }

    #[test]
    fn an_unmappable_key_produces_nothing() {
        assert!(key_events(Key::MediaPlayPause, true).is_empty());
    }

    #[test]
    fn a_combo_taps_the_key_with_ctrl_held_and_releases_in_order() {
        // Ctrl 按下 → V 按下 → V 松开 → Ctrl 松开：远端的粘贴动作认的就是这个顺序。
        let combo = combo_events(Key::Paste);
        let shape: Vec<(u8, bool)> = combo
            .into_iter()
            .map(|event| match event {
                KeyboardEvent::Scancode { code, pressed, .. } => (code, pressed),
                KeyboardEvent::Unicode { .. } => panic!("组合键不该出 Unicode"),
            })
            .collect();
        assert_eq!(
            shape,
            vec![(0x1D, true), (0x2F, true), (0x2F, false), (0x1D, false)]
        );
    }
}
