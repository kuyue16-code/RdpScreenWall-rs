//! 画质档位到连接参数的换算：颜色深度、桌面特效、是否允许有损压缩。
//!
//! RDP 的画质在连接建立时一次谈定——颜色深度写进连接核心数据，桌面特效随登录信息发给
//! 服务端——会话中途改不了。所以档位在连接那一刻换算成参数，整个会话沿用；改了设置要
//! 重新连接才生效。
//!
//! 这里只管「一个档位对应哪些参数」；档位怎么选（含「自动」）也在这里，色深如何进入
//! 连接配置在 `session`。

use std::time::Duration;

use ironrdp::pdu::rdp::client_info::PerformanceFlags;

/// 一个确定的画质档位（不含「自动」）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QualityLevel {
    /// 流畅：16 位色，允许有损压缩，桌面特效全关。
    Smooth,
    /// 高清：24 位色，桌面特效全关。
    High,
    /// 超清：32 位色，桌面特效全关（保留字体平滑）。
    Ultra,
    /// 原画：32 位色，桌面特效全部保留。
    Original,
}

/// 使用者选的画质：指定档位，或者「自动」。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QualityChoice {
    Fixed(QualityLevel),
    /// 连接时按到目标机的往返延迟选档。
    #[default]
    Auto,
}

/// 「自动」选档的界线：往返延迟（毫秒）不超过它按原画连接。
///
/// 线路够快时不替使用者省这份流量——默认档位不该让远端的墙纸、主题在升级之后消失。想再多省
/// 一些，可以明确选「超清」。
const AUTO_ORIGINAL_RTT: Duration = Duration::from_millis(30);
/// 超过这条线就按流畅连接；两条线之间是高清。
const AUTO_SMOOTH_RTT: Duration = Duration::from_millis(100);

/// 省掉桌面特效时发给服务端的那组标志：墙纸、主题、拖动时的窗口内容、菜单动画都不传。
/// 远端桌面上这些东西越少，画面变化越少、越规整，线路上的数据也越少。
const LEAN_EFFECTS: PerformanceFlags = PerformanceFlags::DISABLE_WALLPAPER
    .union(PerformanceFlags::DISABLE_THEMING)
    .union(PerformanceFlags::DISABLE_FULLWINDOWDRAG)
    .union(PerformanceFlags::DISABLE_MENUANIMATIONS)
    .union(PerformanceFlags::DISABLE_CURSOR_SHADOW)
    .union(PerformanceFlags::DISABLE_CURSORSETTINGS);

/// 一个档位换算出来的连接参数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PictureProfile {
    /// 请求的颜色深度（位）：16、24 或 32。
    pub color_depth: u16,
    /// 是否允许服务端做有损压缩（降低色彩精度、对色度抽样）。
    pub lossy: bool,
    /// 随登录信息发给服务端的桌面特效开关。
    pub performance_flags: PerformanceFlags,
}

impl QualityChoice {
    /// 定下这次连接用的档位。`handshake_rtt` 是刚建 TCP 连接时量到的往返延迟；量不到
    /// （`None`）时「自动」按原画连接。
    pub fn resolve(self, handshake_rtt: Option<Duration>) -> QualityLevel {
        match self {
            Self::Fixed(level) => level,
            Self::Auto => match handshake_rtt {
                Some(rtt) if rtt > AUTO_SMOOTH_RTT => QualityLevel::Smooth,
                Some(rtt) if rtt > AUTO_ORIGINAL_RTT => QualityLevel::High,
                Some(_) | None => QualityLevel::Original,
            },
        }
    }
}

impl QualityLevel {
    /// 设置里显示的名字。
    pub fn label(self) -> &'static str {
        match self {
            Self::Smooth => "流畅",
            Self::High => "高清",
            Self::Ultra => "超清",
            Self::Original => "原画",
        }
    }

    /// 这个档位的颜色深度（位）。
    pub fn color_depth(self) -> u16 {
        match self {
            Self::Smooth => 16,
            Self::High => 24,
            Self::Ultra | Self::Original => 32,
        }
    }

    /// 换算成连接参数。`depth_cap` 是主机属性里另设的颜色深度上限：那里设得更低时以主机
    /// 为准，桌面特效仍按本档位。
    pub fn profile(self, depth_cap: u16) -> PictureProfile {
        let color_depth = match depth_cap {
            16 | 24 => depth_cap.min(self.color_depth()),
            _ => self.color_depth(),
        };
        let (lossy, performance_flags) = match self {
            Self::Smooth => (true, LEAN_EFFECTS),
            Self::High | Self::Ultra => (
                false,
                LEAN_EFFECTS.union(PerformanceFlags::ENABLE_FONT_SMOOTHING),
            ),
            // 不发任何「关闭」：桌面保持使用者平时看到的样子。
            Self::Original => (false, PerformanceFlags::ENABLE_FONT_SMOOTHING),
        };
        PictureProfile {
            color_depth,
            lossy,
            performance_flags,
        }
    }
}

/// 画质参数在界面上的一句话，写进指标提示里。
pub fn describe_profile(profile: &PictureProfile) -> String {
    let effects = if profile
        .performance_flags
        .intersects(PerformanceFlags::DISABLE_WALLPAPER)
    {
        "已关闭桌面特效"
    } else {
        "保留桌面特效"
    };
    let lossy = if profile.lossy {
        "，允许有损压缩"
    } else {
        ""
    };
    format!("{} 位色，{effects}{lossy}", profile.color_depth)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(millis: u64) -> Option<Duration> {
        Some(Duration::from_millis(millis))
    }

    #[test]
    fn auto_picks_by_round_trip_delay() {
        let auto = QualityChoice::Auto;
        assert_eq!(
            auto.resolve(None),
            QualityLevel::Original,
            "量不到延迟时按原画"
        );
        // 线路够快：给最高的那一档，远端桌面保持平时的样子。
        assert_eq!(auto.resolve(ms(0)), QualityLevel::Original);
        assert_eq!(
            auto.resolve(ms(30)),
            QualityLevel::Original,
            "界线本身归原画"
        );
        assert_eq!(auto.resolve(ms(31)), QualityLevel::High);
        assert_eq!(auto.resolve(ms(100)), QualityLevel::High);
        assert_eq!(auto.resolve(ms(101)), QualityLevel::Smooth);
        assert_eq!(auto.resolve(ms(250)), QualityLevel::Smooth);
    }

    #[test]
    fn a_fixed_level_is_taken_as_is() {
        for level in [
            QualityLevel::Smooth,
            QualityLevel::High,
            QualityLevel::Ultra,
            QualityLevel::Original,
        ] {
            assert_eq!(
                QualityChoice::Fixed(level).resolve(ms(500)),
                level,
                "指定了档位就不再看延迟"
            );
        }
    }

    #[test]
    fn depths_step_down_with_the_level() {
        assert_eq!(QualityLevel::Smooth.color_depth(), 16);
        assert_eq!(QualityLevel::High.color_depth(), 24);
        assert_eq!(QualityLevel::Ultra.color_depth(), 32);
        assert_eq!(QualityLevel::Original.color_depth(), 32);
    }

    #[test]
    fn only_the_smoothest_level_allows_lossy_compression() {
        assert!(QualityLevel::Smooth.profile(32).lossy);
        for level in [
            QualityLevel::High,
            QualityLevel::Ultra,
            QualityLevel::Original,
        ] {
            assert!(!level.profile(32).lossy);
        }
    }

    #[test]
    fn lower_levels_switch_off_desktop_effects() {
        let off = PerformanceFlags::DISABLE_WALLPAPER
            | PerformanceFlags::DISABLE_THEMING
            | PerformanceFlags::DISABLE_FULLWINDOWDRAG
            | PerformanceFlags::DISABLE_MENUANIMATIONS;

        for level in [
            QualityLevel::Smooth,
            QualityLevel::High,
            QualityLevel::Ultra,
        ] {
            let flags = level.profile(32).performance_flags;
            assert!(
                flags.contains(off),
                "{level:?} 应关闭墙纸、主题、拖动内容与菜单动画"
            );
        }

        // 原画不向服务端发任何「关闭」，只要求字体平滑。
        let original = QualityLevel::Original.profile(32).performance_flags;
        assert_eq!(original, PerformanceFlags::ENABLE_FONT_SMOOTHING);

        // 字体平滑：流畅关，其余开。
        assert!(
            !QualityLevel::Smooth
                .profile(32)
                .performance_flags
                .contains(PerformanceFlags::ENABLE_FONT_SMOOTHING)
        );
        assert!(
            QualityLevel::High
                .profile(32)
                .performance_flags
                .contains(PerformanceFlags::ENABLE_FONT_SMOOTHING)
        );
    }

    #[test]
    fn the_host_depth_cap_only_lowers_the_depth() {
        let capped = QualityLevel::Ultra.profile(16);
        assert_eq!(capped.color_depth, 16);
        assert_eq!(
            capped.performance_flags,
            QualityLevel::Ultra.profile(32).performance_flags,
            "上限只管色深，不改桌面特效"
        );
        // 主机上限比档位高（或不认识）时不生效。
        assert_eq!(QualityLevel::Smooth.profile(32).color_depth, 16);
        assert_eq!(QualityLevel::Smooth.profile(24).color_depth, 16);
        assert_eq!(QualityLevel::High.profile(16).color_depth, 16);
        assert_eq!(QualityLevel::Original.profile(24).color_depth, 24);
        assert_eq!(QualityLevel::Original.profile(0).color_depth, 32);
    }

    #[test]
    fn profile_description_names_the_depth_and_effects() {
        let ultra = QualityLevel::Ultra.profile(32);
        assert_eq!(describe_profile(&ultra), "32 位色，已关闭桌面特效");
        let smooth = QualityLevel::Smooth.profile(32);
        assert_eq!(
            describe_profile(&smooth),
            "16 位色，已关闭桌面特效，允许有损压缩"
        );
        let original = QualityLevel::Original.profile(32);
        assert_eq!(describe_profile(&original), "32 位色，保留桌面特效");
    }
}
