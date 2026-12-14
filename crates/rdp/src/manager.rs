//! 会话登记与连接队列：一台主机最多一个会话；「全部连接」的请求一次全部发起。
//!
//! 这里只做记账，不碰网络也不碰 tokio：真正的连接由调用方按 `next_to_start`
//! 的指示发起，并把结果用 `mark_*` 回报回来。这样单机连接和「全部连接」走同一条路。

use std::collections::{HashSet, VecDeque};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectError {
    /// 这台主机已经连上或正在连，不再重复发起
    AlreadyRequested,
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConnectError::AlreadyRequested => {
                f.write_str("这台主机已经连接或正在连接，不必重复发起")
            }
        }
    }
}

impl std::error::Error for ConnectError {}

/// 断开指令的处置结果，UI 据此决定要不要清理画面。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisconnectOutcome {
    /// 正在连或已连上，需要真正终止会话任务
    TerminatesSession,
    /// 还在队列里等着，直接不出队即可
    CancelledPending,
    /// 本来就没有这台主机的会话
    NothingToDo,
}

#[derive(Debug, Default)]
pub struct SessionManager {
    connected: HashSet<String>,
    connecting: HashSet<String>,
    queue: VecDeque<String>,
}

impl SessionManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// 登记一次连接请求：已在连接/已连上/已排队则拒绝，否则排队等待发起。
    pub fn request_connect(&mut self, id: &str) -> Result<(), ConnectError> {
        let already = self.connected.contains(id)
            || self.connecting.contains(id)
            || self.queue.iter().any(|queued| queued == id);
        if already {
            return Err(ConnectError::AlreadyRequested);
        }
        self.queue.push_back(id.to_owned());
        Ok(())
    }

    /// 取出下一个待连主机并开始它。
    ///
    /// 不等前面的连接建好：批量连接要一次全部发起（`pump` 会把队列里所有主机取走）。
    pub fn next_to_start(&mut self) -> Option<String> {
        let id = self.queue.pop_front()?;
        self.connecting.insert(id.clone());
        Some(id)
    }

    pub fn mark_connected(&mut self, id: &str) {
        self.connecting.remove(id);
        self.connected.insert(id.to_owned());
    }

    /// 会话结束（正常断开或失败）：释放这台主机。
    pub fn mark_finished(&mut self, id: &str) {
        self.connecting.remove(id);
        self.connected.remove(id);
    }

    pub fn disconnect(&mut self, id: &str) -> DisconnectOutcome {
        if self.connecting.remove(id) || self.connected.remove(id) {
            DisconnectOutcome::TerminatesSession
        } else if let Some(index) = self.queue.iter().position(|queued| queued == id) {
            self.queue.remove(index);
            DisconnectOutcome::CancelledPending
        } else {
            DisconnectOutcome::NothingToDo
        }
    }

    pub fn is_connected(&self, id: &str) -> bool {
        self.connected.contains(id)
    }

    /// 正在连接、或还在队列里等着。
    pub fn is_pending(&self, id: &str) -> bool {
        self.connecting.contains(id) || self.queue.iter().any(|queued| queued == id)
    }

    pub fn queue_len(&self) -> usize {
        self.queue.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_host_starts_when_nothing_is_connecting() {
        let mut m = SessionManager::new();
        m.request_connect("a").expect("首次请求应被接受");

        assert_eq!(m.next_to_start().as_deref(), Some("a"));
        assert!(m.is_pending("a"), "开始连接但还没连上，应算挂起");
    }

    #[test]
    fn connecting_host_cannot_be_requested_again() {
        let mut m = SessionManager::new();
        m.request_connect("a").expect("首次请求应被接受");
        m.next_to_start();

        assert_eq!(
            m.request_connect("a"),
            Err(ConnectError::AlreadyRequested),
            "正在连接时再次请求必须拒绝"
        );
    }

    #[test]
    fn connected_host_cannot_be_requested_again() {
        let mut m = SessionManager::new();
        m.request_connect("a").expect("首次请求应被接受");
        m.next_to_start();
        m.mark_connected("a");

        assert!(m.is_connected("a"));
        assert_eq!(m.request_connect("a"), Err(ConnectError::AlreadyRequested));
    }

    #[test]
    fn batch_connect_starts_every_queued_host_at_once() {
        let mut m = SessionManager::new();
        for id in ["a", "b", "c"] {
            m.request_connect(id).expect("批量登记应被接受");
        }

        assert_eq!(m.next_to_start().as_deref(), Some("a"));
        assert_eq!(
            m.next_to_start().as_deref(),
            Some("b"),
            "批量连接要一次全发，不再等上一台连上"
        );
        assert_eq!(m.next_to_start().as_deref(), Some("c"));
        assert_eq!(m.next_to_start(), None, "队列取完就没了");

        m.mark_connected("a");
        assert!(m.is_connected("a"));
    }

    #[test]
    fn same_host_queued_twice_starts_only_once() {
        let mut m = SessionManager::new();
        m.request_connect("a").expect("首次请求应被接受");
        m.next_to_start();
        m.request_connect("b").expect("b 应排队");
        assert_eq!(m.request_connect("b"), Err(ConnectError::AlreadyRequested));

        assert_eq!(m.queue_len(), 1, "队列里 b 只应有一份");
    }

    #[test]
    fn finished_host_can_be_connected_again() {
        let mut m = SessionManager::new();
        m.request_connect("a").expect("首次请求应被接受");
        m.next_to_start();
        m.mark_connected("a");
        m.mark_finished("a");

        assert!(!m.is_connected("a"));
        m.request_connect("a").expect("断开后应能再次连接");
        assert_eq!(m.next_to_start().as_deref(), Some("a"));
    }

    #[test]
    fn disconnect_removes_queued_host_without_starting_it() {
        let mut m = SessionManager::new();
        m.request_connect("a").expect("a 应被接受");
        m.next_to_start();
        m.request_connect("b").expect("b 应排队");

        assert_eq!(m.disconnect("b"), DisconnectOutcome::CancelledPending);
        assert!(!m.is_pending("b"));

        m.mark_finished("a");
        assert_eq!(m.next_to_start(), None, "b 已被取消，不该再发起");
    }

    #[test]
    fn disconnect_of_unknown_host_is_nothing_to_do() {
        let mut m = SessionManager::new();
        assert_eq!(m.disconnect("ghost"), DisconnectOutcome::NothingToDo);
    }
}
