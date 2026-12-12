//! 画面刷新节拍：一帧画面什么时候交给界面。
//!
//! 这是上限，不是目标。远端画面只在有变化时才更新，服务端连续出画时大约每秒 30–40 帧；
//! 上限高于它时每一帧照发，低于它时把一段时间内到达的画面并成最后一帧发出去。
//!
//! 两种压着上限的方式：
//!
//! - **不固定**（延迟优先）：两帧之间至少隔一个刷新周期。画面到了，只要距上一帧够久就
//!   立刻发，否则等到「上一帧 + 一个周期」。
//! - **固定帧率**（节拍优先）：所有会话共用一条从 `origin` 起算的时间轴，只在周期的整倍数
//!   时刻出帧。各路画面因此步调一致，界面每个节拍重绘一次就够；代价是画面最多要多等
//!   一个周期。
//!
//! 「自动」不设上限：画面一到就发。

use std::time::{Duration, Instant};

/// 画面刷新率的设置，换算成会话能直接用的形式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Refresh {
    /// 不设上限。
    #[default]
    Auto,
    /// 每秒最多 `hertz` 帧；`fixed` 为真时按固定节拍出帧。
    Capped { hertz: u32, fixed: bool },
}

/// 这一帧该什么时候发出去。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Due {
    /// 立刻。
    Now,
    /// 到指定时刻再发。
    At(Instant),
}

impl Refresh {
    /// 每秒最多 `hertz` 帧。`hertz` 为 0 时视为不设上限，免得算出一个零周期。
    pub fn capped(hertz: u32, fixed: bool) -> Self {
        if hertz == 0 {
            Self::Auto
        } else {
            Self::Capped { hertz, fixed }
        }
    }

    /// 一个刷新周期的长度；不设上限时为 `None`。
    pub fn period(self) -> Option<Duration> {
        match self {
            Self::Auto => None,
            Self::Capped { hertz, .. } => Some(Duration::from_secs(1) / hertz),
        }
    }

    /// 一帧画面在 `now` 到达：它该什么时候发出去。
    ///
    /// `last_published` 是上一帧发出的时刻（还没有发过帧时为 `None`），`origin` 是固定节拍
    /// 共用时间轴的起点。
    pub fn due(self, now: Instant, last_published: Option<Instant>, origin: Instant) -> Due {
        let Some(period) = self.period() else {
            return Due::Now;
        };
        if !matches!(self, Self::Capped { fixed: true, .. }) {
            return match last_published {
                // 第一帧，或者距上一帧已经隔够一个周期：立刻发。
                None => Due::Now,
                Some(at) if now.saturating_duration_since(at) >= period => Due::Now,
                // 否则等到「上一帧 + 一个周期」，而不是从现在起再等一个周期。
                Some(at) => Due::At(at + period),
            };
        }

        // 固定节拍：时间轴上每个整周期是一个节拍，到达时刻落在哪个节拍里，就等那个节拍的终点。
        let into_tick = into_tick(now, origin, period);
        if into_tick.is_zero() {
            Due::Now
        } else {
            Due::At(now + period - into_tick)
        }
    }
}

/// `now` 离它所在节拍的起点过了多久。
fn into_tick(now: Instant, origin: Instant, period: Duration) -> Duration {
    let elapsed = now.saturating_duration_since(origin);
    let remainder = elapsed.as_nanos() % period.as_nanos();
    // 余数小于周期，周期不超过一秒，一定能放回 u64。
    Duration::from_nanos(u64::try_from(remainder).expect("小于一秒的余数一定能放进 u64"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `base` 之后 `micros` 微秒的那个时刻。同一个测试里所有时刻共用一个 `base`。
    fn at(base: Instant, micros: u64) -> Instant {
        base + Duration::from_micros(micros)
    }

    #[test]
    fn auto_never_holds_a_frame() {
        let base = Instant::now();
        assert_eq!(Refresh::Auto.due(at(base, 5), None, base), Due::Now);
        assert_eq!(
            Refresh::Auto.due(at(base, 5), Some(at(base, 4)), base),
            Due::Now
        );
        assert_eq!(Refresh::Auto.period(), None);
    }

    #[test]
    fn a_cap_of_zero_means_no_cap() {
        assert_eq!(Refresh::capped(0, true), Refresh::Auto);
        assert_eq!(
            Refresh::capped(30, false),
            Refresh::Capped {
                hertz: 30,
                fixed: false
            }
        );
    }

    #[test]
    fn periods_match_the_advertised_rates() {
        assert_eq!(
            Refresh::capped(30, false).period(),
            Some(Duration::from_nanos(33_333_333))
        );
        assert_eq!(
            Refresh::capped(60, false).period(),
            Some(Duration::from_nanos(16_666_666))
        );
        assert_eq!(
            Refresh::capped(144, false).period(),
            Some(Duration::from_nanos(6_944_444))
        );
        assert_eq!(
            Refresh::capped(240, false).period(),
            Some(Duration::from_nanos(4_166_666))
        );
        assert_eq!(
            Refresh::capped(360, false).period(),
            Some(Duration::from_nanos(2_777_777))
        );
    }

    #[test]
    fn an_unfixed_cap_sends_the_first_frame_at_once_and_spaces_the_rest() {
        let refresh = Refresh::capped(30, false);
        let period = refresh.period().expect("有上限就有周期");
        let base = Instant::now();
        let last = at(base, 1_000_000);

        // 第一帧立刻发。
        assert_eq!(refresh.due(at(base, 1_000), None, base), Due::Now);
        // 距上一帧已经隔够一个周期（周期约 33333µs）：立刻发。
        assert_eq!(refresh.due(at(base, 1_033_400), Some(last), base), Due::Now);
        // 还没隔够：等到「上一帧 + 一个周期」，而不是从现在起再等一个周期。
        assert_eq!(
            refresh.due(at(base, 1_010_000), Some(last), base),
            Due::At(last + period)
        );
        // 紧跟着到的那一帧要等满整段时间。
        assert_eq!(
            refresh.due(at(base, 1_000_100), Some(last), base),
            Due::At(last + period)
        );
    }

    #[test]
    fn a_fixed_cap_only_emits_on_the_shared_grid() {
        let refresh = Refresh::capped(60, true);
        let base = Instant::now();
        let period = refresh.period().expect("有上限就有周期");

        // 正好落在节拍上：立刻发。
        assert_eq!(refresh.due(base, None, base), Due::Now);
        // 节拍之后一点点到：等到这个节拍的终点，而不是现在。
        assert_eq!(
            refresh.due(base + Duration::from_nanos(100), Some(base), base),
            Due::At(base + period)
        );
        // 周期中间到：等同一个节拍。各路会话因此在同一时刻出帧。
        assert_eq!(
            refresh.due(base + Duration::from_millis(9), None, base),
            Due::At(base + period)
        );
        // 第二个周期里到：等第二个节拍的终点。
        assert_eq!(
            refresh.due(base + Duration::from_millis(20), None, base),
            Due::At(base + period * 2)
        );
        // 上一帧是什么时候发的无关紧要：只看到达时刻落在哪个周期。
        assert_eq!(
            refresh.due(base + Duration::from_millis(9), Some(base), base),
            Due::At(base + period)
        );
    }

    #[test]
    fn frames_arriving_in_one_tick_wait_for_the_same_moment() {
        // 同一个节拍里先后到达的帧等到同一个时刻——会话循环据此把它们并成一帧，不会在同一个
        // 节拍里发两次。
        let refresh = Refresh::capped(144, true);
        let base = Instant::now();
        let period = refresh.period().expect("有上限就有周期");

        assert_eq!(
            refresh.due(base + Duration::from_micros(1), None, base),
            Due::At(base + period)
        );
        assert_eq!(
            refresh.due(base + Duration::from_micros(3), None, base),
            Due::At(base + period)
        );
        // 下一个节拍里到的等到下一个节拍（周期约 6.9 毫秒）。
        assert_eq!(
            refresh.due(base + Duration::from_millis(8), None, base),
            Due::At(base + period * 2)
        );
        // 时间轴靠后的位置同样成立。
        let late = base + period * 5 + Duration::from_micros(2);
        assert_eq!(refresh.due(late, None, base), Due::At(base + period * 6));
    }
}
