/// 放大视图状态：同一时刻最多一台主机处于放大状态。
///
/// 用 `Option<String>` 保存「当前放大的主机 ID」，切换即替换，
/// 从结构上避免出现多台主机同时放大的情况。
#[derive(Debug, Clone, Default)]
pub struct FocusState {
    focused: Option<String>,
}

impl FocusState {
    pub fn enter(&mut self, id: &str) {
        self.focused = Some(id.to_string());
    }

    pub fn exit(&mut self) {
        self.focused = None;
    }

    pub fn toggle(&mut self, id: &str) {
        if self.is_focused(id) {
            self.exit();
        } else {
            self.enter(id);
        }
    }

    pub fn is_focused(&self, id: &str) -> bool {
        self.focused.as_deref() == Some(id)
    }

    pub fn current(&self) -> Option<&str> {
        self.focused.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enter_replaces_previous_without_creating_second() {
        let mut state = FocusState::default();
        state.enter("a");
        state.enter("b");
        assert_eq!(state.current(), Some("b"));
        assert!(!state.is_focused("a"));
    }

    #[test]
    fn entering_same_id_twice_keeps_single_focus() {
        let mut state = FocusState::default();
        state.enter("a");
        state.enter("a");
        assert_eq!(state.current(), Some("a"));
    }

    #[test]
    fn toggle_enters_then_exits() {
        let mut state = FocusState::default();
        state.toggle("a");
        assert!(state.is_focused("a"));
        state.toggle("a");
        assert_eq!(state.current(), None);
    }

    #[test]
    fn exit_without_focus_is_noop() {
        let mut state = FocusState::default();
        state.exit();
        assert_eq!(state.current(), None);
    }
}
