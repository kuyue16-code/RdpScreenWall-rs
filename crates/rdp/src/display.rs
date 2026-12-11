//! 动态分辨率的尺寸规整。
//!
//! MS-RDPEDISP 对请求的桌面尺寸有硬性范围，且宽高必须是偶数；UI 量到的格子尺寸
//! 先过这里，再发给服务端。

pub const MIN_WIDTH: u16 = 640;
pub const MAX_WIDTH: u16 = 7680;
pub const MIN_HEIGHT: u16 = 480;
pub const MAX_HEIGHT: u16 = 4320;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResizeRequest {
    pub width: u16,
    pub height: u16,
}

/// 把 UI 给的像素尺寸规整成可以发给服务端的请求；尺寸为 0 说明格子还没量出来，直接拒。
pub fn normalize(width: u32, height: u32) -> Option<ResizeRequest> {
    if width == 0 || height == 0 {
        return None;
    }
    Some(ResizeRequest {
        width: clamp_even(width, MIN_WIDTH, MAX_WIDTH),
        height: clamp_even(height, MIN_HEIGHT, MAX_HEIGHT),
    })
}

/// 先夹到协议允许的范围，再向下取偶（上下限本身都是偶数，取偶不会越界）。
fn clamp_even(value: u32, min: u16, max: u16) -> u16 {
    let bounded = value.clamp(u32::from(min), u32::from(max));
    (bounded - bounded % 2) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn odd_size_is_rounded_down_to_even() {
        assert_eq!(
            normalize(1281, 1025),
            Some(ResizeRequest {
                width: 1280,
                height: 1024
            })
        );
    }

    #[test]
    fn already_even_size_is_kept() {
        assert_eq!(
            normalize(1920, 1080),
            Some(ResizeRequest {
                width: 1920,
                height: 1080
            })
        );
    }

    #[test]
    fn size_below_minimum_is_clamped_up() {
        assert_eq!(
            normalize(100, 100),
            Some(ResizeRequest {
                width: 640,
                height: 480
            })
        );
    }

    #[test]
    fn size_above_maximum_is_clamped_down() {
        assert_eq!(
            normalize(9000, 5000),
            Some(ResizeRequest {
                width: 7680,
                height: 4320
            })
        );
    }

    #[test]
    fn zero_size_is_rejected() {
        assert_eq!(normalize(0, 1024), None, "宽度为 0 说明格子尺寸还没量出来");
        assert_eq!(normalize(1280, 0), None);
    }

    #[test]
    fn clamped_result_is_always_within_supported_range() {
        for (w, h) in [
            (1, 1),
            (639, 479),
            (8000, 4321),
            (7681, 4321),
            (100000, 100000),
        ] {
            let got = normalize(w, h).unwrap_or_else(|| panic!("{w}×{h} 应能规整出结果"));
            assert!(
                got.width % 2 == 0 && got.height % 2 == 0,
                "{w}×{h} → {got:?} 不是偶数"
            );
            assert!(
                got.width >= MIN_WIDTH && got.width <= MAX_WIDTH,
                "{w}×{h} → {got:?}"
            );
            assert!(
                got.height >= MIN_HEIGHT && got.height <= MAX_HEIGHT,
                "{w}×{h} → {got:?}"
            );
        }
    }
}
