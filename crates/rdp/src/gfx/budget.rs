//! 硬解实例的名额。
//!
//! 显卡能同时解几路 H.264 是有限的：超出上限的那一路不宣告 AVC，服务端退回 ClearCodec /
//! progressive（由本机软件解码），功能预期不受影响。进程里只有一份名额（[`global`]），
//! 随解码器丢弃归还；测试各用各的实例。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

/// 一组硬解名额。
pub(crate) struct Budget {
    in_use: AtomicUsize,
}

impl Budget {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            in_use: AtomicUsize::new(0),
        })
    }

    /// 当前在用的硬解实例数。
    pub(crate) fn in_use(&self) -> usize {
        self.in_use.load(Ordering::SeqCst)
    }

    /// 还有名额时拿走一个。`limit` 是这一路连接看到的上限（来自设置）。
    pub(crate) fn try_acquire(self: &Arc<Self>, limit: usize) -> Option<BudgetGuard> {
        let mut current = self.in_use.load(Ordering::SeqCst);
        loop {
            if current >= limit {
                return None;
            }
            match self.in_use.compare_exchange(
                current,
                current + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => {
                    return Some(BudgetGuard {
                        budget: Arc::clone(self),
                    });
                }
                Err(actual) => current = actual,
            }
        }
    }
}

/// 全进程共用的那一份名额。
pub(crate) fn global() -> Arc<Budget> {
    static GLOBAL: OnceLock<Arc<Budget>> = OnceLock::new();
    GLOBAL.get_or_init(Budget::new).clone()
}

/// 一个硬解实例占着的名额。
pub(crate) struct BudgetGuard {
    budget: Arc<Budget>,
}

impl Drop for BudgetGuard {
    fn drop(&mut self) {
        self.budget.in_use.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 每个测试用自己的一份名额：进程级的计数在并行测试下会互相看见。
    #[test]
    fn a_guard_holds_one_slot_and_gives_it_back_on_drop() {
        let budget = Budget::new();
        let guard = budget.try_acquire(1).expect("还有名额");
        assert_eq!(budget.in_use(), 1);
        assert!(budget.try_acquire(1).is_none(), "名额已经用完");
        drop(guard);
        assert_eq!(budget.in_use(), 0);
        assert!(budget.try_acquire(1).is_some(), "归还之后又能拿");
    }

    #[test]
    fn a_zero_limit_never_hands_out_a_slot() {
        assert!(Budget::new().try_acquire(0).is_none());
    }
}
