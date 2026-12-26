use std::collections::HashSet;
use std::ops::Range;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// If Alt is released immediately before `CycleWindows` finishes arriving over IPC
/// (a fast Alt+Tab tap), commit the selection instead of leaving the switcher stuck open.
const EARLY_RELEASE_WINDOW: Duration = Duration::from_millis(50);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MessageType {
    ClientFocus,
    CycleWindows,
    None,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowEntry {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub class: String,
    #[serde(default)]
    pub group_name: String,
    #[serde(default)]
    pub group_label: String,
}

impl WindowEntry {
    /// Look up a field by wire-protocol key name.
    pub fn get(&self, key: &str) -> Option<&str> {
        match key {
            "id" => Some(&self.id),
            "name" => Some(&self.name),
            "class" => Some(&self.class),
            "group_name" => Some(&self.group_name),
            "group_label" => Some(&self.group_label),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Response {
    pub message_type: MessageType,
    pub windows: Vec<WindowEntry>,
    pub focus_index: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppEvent {
    AltPressed,
    AltReleased,
    UnixSocketMsg { seq: u64, response: Response },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitcherAction {
    Redraw,
    Hide,
    CommitSelection {
        candidate_wids: Vec<String>,
        override_focus: bool,
    },
    FocusClicked {
        wid: String,
        fallback_wids: Vec<String>,
    },
    CloseWindow {
        wid: String,
    },
}

/// Pure, deterministic state machine for the alt-tab switcher.
///
/// Tracks selection by stable window ID (`selected_wid`) so that closing a window
/// while the list is open keeps the highlight glued to the intended window (or moves
/// safely to a surviving neighbor) instead of focusing the wrong window.
#[derive(Debug, Default)]
pub struct SwitcherState {
    pub windows: Vec<WindowEntry>,
    pub is_visible: bool,
    pub focus_index: usize,
    pub selected_wid: Option<String>,
    pub hovered_index: Option<usize>,
    selection_overridden: bool,
    last_applied_seq: u64,
    pending_early_release: Option<Instant>,
}

impl SwitcherState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn on_alt_pressed(&mut self) {
        self.pending_early_release = None;
    }

    pub fn on_alt_released(&mut self, now: Instant) -> Vec<SwitcherAction> {
        if self.is_visible {
            self.is_visible = false;
            self.pending_early_release = None;
            let candidate_wids = build_candidate_wids(&self.windows, self.focus_index);
            let override_focus = self.selection_overridden;
            self.selected_wid = None;
            self.hovered_index = None;
            self.selection_overridden = false;
            vec![
                SwitcherAction::Hide,
                SwitcherAction::CommitSelection {
                    candidate_wids,
                    override_focus,
                },
            ]
        } else {
            self.pending_early_release = Some(now);
            Vec::new()
        }
    }

    pub fn on_ipc_message(
        &mut self,
        seq: u64,
        response: Response,
        now: Instant,
    ) -> Vec<SwitcherAction> {
        if seq != 0 && seq <= self.last_applied_seq {
            return Vec::new();
        }
        if seq != 0 {
            self.last_applied_seq = seq;
        }

        match response.message_type {
            MessageType::CycleWindows => self.handle_cycle_windows(response, now),
            MessageType::ClientFocus => self.handle_client_focus(response),
            MessageType::None => Vec::new(),
        }
    }

    fn handle_cycle_windows(&mut self, response: Response, now: Instant) -> Vec<SwitcherAction> {
        if response.windows.is_empty() {
            let was_visible = self.is_visible;
            self.windows.clear();
            self.is_visible = false;
            self.focus_index = 0;
            self.selected_wid = None;
            self.hovered_index = None;
            self.selection_overridden = false;
            return if was_visible {
                vec![SwitcherAction::Hide]
            } else {
                Vec::new()
            };
        }

        let idx = response
            .focus_index
            .unwrap_or(0)
            .min(response.windows.len() - 1);
        self.windows = response.windows;
        self.focus_index = idx;
        self.selected_wid = Some(self.windows[idx].id.clone());
        self.selection_overridden = false;
        self.hovered_index = None;

        if let Some(released_at) = self.pending_early_release.take()
            && now.saturating_duration_since(released_at) <= EARLY_RELEASE_WINDOW
        {
            let was_visible = self.is_visible;
            self.is_visible = false;
            let candidate_wids = build_candidate_wids(&self.windows, idx);
            self.selected_wid = None;
            let mut actions = Vec::with_capacity(2);
            if was_visible {
                actions.push(SwitcherAction::Hide);
            }
            actions.push(SwitcherAction::CommitSelection {
                candidate_wids,
                override_focus: false,
            });
            return actions;
        }

        self.is_visible = true;
        vec![SwitcherAction::Redraw]
    }

    fn handle_client_focus(&mut self, response: Response) -> Vec<SwitcherAction> {
        if !self.is_visible {
            self.windows = response.windows;
            return Vec::new();
        }

        // Distinguish a window closing while the switcher is open (Qtile's
        // client_killed hook removes the dead window, resets focus_index to 0,
        // and focuses focus_history[0] which emits client_focus) from a user
        // deliberately focusing another window outside the switcher.
        let new_ids: HashSet<&str> = response.windows.iter().map(|w| w.id.as_str()).collect();
        let window_closed = self
            .windows
            .iter()
            .any(|w| !new_ids.contains(w.id.as_str()));

        if !window_closed {
            self.is_visible = false;
            self.windows = response.windows;
            self.selected_wid = None;
            self.hovered_index = None;
            self.selection_overridden = false;
            return vec![SwitcherAction::Hide];
        }

        self.windows = response.windows;
        if self.windows.is_empty() {
            self.is_visible = false;
            self.focus_index = 0;
            self.selected_wid = None;
            self.hovered_index = None;
            self.selection_overridden = false;
            return vec![SwitcherAction::Hide];
        }

        if let Some(ref sel) = self.selected_wid
            && let Some(pos) = self.windows.iter().position(|w| w.id == *sel)
        {
            self.focus_index = pos;
        } else {
            self.focus_index = self.focus_index.min(self.windows.len() - 1);
            self.selected_wid = Some(self.windows[self.focus_index].id.clone());
        }
        self.selection_overridden = true;
        if let Some(h) = self.hovered_index
            && h >= self.windows.len()
        {
            self.hovered_index = None;
        }
        vec![SwitcherAction::Redraw]
    }

    pub fn on_hover(&mut self, hovered: Option<usize>) -> bool {
        if !self.is_visible {
            return false;
        }
        let clamped = hovered.filter(|&i| i < self.windows.len());
        if self.hovered_index != clamped {
            self.hovered_index = clamped;
            true
        } else {
            false
        }
    }

    pub fn on_click_card(&mut self, window_index: usize) -> Vec<SwitcherAction> {
        if !self.is_visible || window_index >= self.windows.len() {
            return Vec::new();
        }
        let mut candidates = build_candidate_wids(&self.windows, window_index);
        let wid = candidates.remove(0);
        self.is_visible = false;
        self.selected_wid = None;
        self.hovered_index = None;
        self.selection_overridden = false;
        self.pending_early_release = None;
        vec![
            SwitcherAction::Hide,
            SwitcherAction::FocusClicked {
                wid,
                fallback_wids: candidates,
            },
        ]
    }

    pub fn on_middle_click_card(&mut self, window_index: usize) -> Vec<SwitcherAction> {
        if !self.is_visible || window_index >= self.windows.len() {
            return Vec::new();
        }
        let closed = self.windows.remove(window_index);
        let mut actions = vec![SwitcherAction::CloseWindow {
            wid: closed.id.clone(),
        }];

        if self.windows.is_empty() {
            self.is_visible = false;
            self.focus_index = 0;
            self.selected_wid = None;
            self.hovered_index = None;
            self.selection_overridden = false;
            actions.push(SwitcherAction::Hide);
            return actions;
        }

        if self.selected_wid.as_deref() == Some(closed.id.as_str()) {
            self.focus_index = self.focus_index.min(self.windows.len() - 1);
            self.selected_wid = Some(self.windows[self.focus_index].id.clone());
        } else if let Some(ref sel) = self.selected_wid
            && let Some(pos) = self.windows.iter().position(|w| w.id == *sel)
        {
            self.focus_index = pos;
        } else {
            self.focus_index = self.focus_index.min(self.windows.len() - 1);
            self.selected_wid = Some(self.windows[self.focus_index].id.clone());
        }
        self.selection_overridden = true;
        self.hovered_index = None;
        actions.push(SwitcherAction::Redraw);
        actions
    }
}

/// Build an ordered list of candidate window IDs starting with `focus_index`, followed
/// by nearest surviving neighbors (capped at 8) so Qtile focus falls back safely if
/// the chosen window closes right before focus executes.
pub fn build_candidate_wids(windows: &[WindowEntry], focus_index: usize) -> Vec<String> {
    if windows.is_empty() {
        return Vec::new();
    }
    let idx = focus_index.min(windows.len() - 1);
    let mut out = Vec::with_capacity(windows.len().min(8));
    out.push(windows[idx].id.clone());
    for offset in 1..windows.len() {
        if out.len() >= 8 {
            break;
        }
        if idx + offset < windows.len() {
            out.push(windows[idx + offset].id.clone());
        }
        if out.len() >= 8 {
            break;
        }
        if idx >= offset {
            out.push(windows[idx - offset].id.clone());
        }
    }
    out
}

/// Compute the O(1) slice of visible window indices centered around `focus_index`.
pub fn visible_slice(total: usize, focus_index: usize, max_visible: usize) -> Range<usize> {
    if total == 0 || max_visible == 0 {
        return 0..0;
    }
    if total <= max_visible {
        return 0..total;
    }
    let clamped = focus_index.min(total - 1);
    let start = clamped
        .saturating_sub(max_visible / 2)
        .min(total - max_visible);
    start..(start + max_visible)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(id: &str, name: &str) -> WindowEntry {
        WindowEntry {
            id: id.into(),
            name: name.into(),
            class: "firefox".into(),
            group_name: "www".into(),
            group_label: "W".into(),
        }
    }

    fn cycle(wins: Vec<WindowEntry>, focus_index: usize) -> Response {
        Response {
            message_type: MessageType::CycleWindows,
            windows: wins,
            focus_index: Some(focus_index),
        }
    }

    fn focus(wins: Vec<WindowEntry>) -> Response {
        Response {
            message_type: MessageType::ClientFocus,
            windows: wins,
            focus_index: None,
        }
    }

    #[test]
    fn non_selected_window_closes_while_open_preserves_selected_wid() {
        let mut st = SwitcherState::new();
        let t0 = Instant::now();
        let initial = vec![
            win("10", "A"),
            win("20", "B"),
            win("30", "C"),
            win("40", "D"),
        ];

        let actions = st.on_ipc_message(1, cycle(initial, 2), t0);
        assert_eq!(actions, vec![SwitcherAction::Redraw]);
        assert_eq!(st.selected_wid.as_deref(), Some("30"));
        assert_eq!(st.focus_index, 2);

        // Window "20" closes; Qtile removes it and emits ClientFocus with remaining windows.
        let after_close = vec![win("10", "A"), win("30", "C"), win("40", "D")];
        let actions = st.on_ipc_message(2, focus(after_close), t0);
        assert_eq!(actions, vec![SwitcherAction::Redraw]);
        assert!(st.is_visible);
        assert_eq!(st.selected_wid.as_deref(), Some("30"));
        assert_eq!(st.focus_index, 1); // Shifted from 2 to 1, still pointing at "30"

        // Alt release must commit "30" with override_focus = true (Qtile reset its index to 0).
        let actions = st.on_alt_released(t0);
        assert_eq!(
            actions,
            vec![
                SwitcherAction::Hide,
                SwitcherAction::CommitSelection {
                    candidate_wids: vec!["30".into(), "40".into(), "10".into()],
                    override_focus: true,
                }
            ]
        );
    }

    #[test]
    fn selected_window_closes_while_open_moves_safely_to_survivor() {
        let mut st = SwitcherState::new();
        let t0 = Instant::now();
        let initial = vec![win("10", "A"), win("20", "B"), win("30", "C")];

        st.on_ipc_message(1, cycle(initial, 2), t0);
        assert_eq!(st.selected_wid.as_deref(), Some("30"));

        // Selected last window "30" closes.
        let after_close = vec![win("10", "A"), win("20", "B")];
        let actions = st.on_ipc_message(2, focus(after_close), t0);
        assert_eq!(actions, vec![SwitcherAction::Redraw]);
        assert!(st.is_visible);
        assert_eq!(st.focus_index, 1);
        assert_eq!(st.selected_wid.as_deref(), Some("20"));

        let actions = st.on_alt_released(t0);
        assert_eq!(
            actions,
            vec![
                SwitcherAction::Hide,
                SwitcherAction::CommitSelection {
                    candidate_wids: vec!["20".into(), "10".into()],
                    override_focus: true,
                }
            ]
        );
    }

    #[test]
    fn last_window_closes_while_open_hides_cleanly() {
        let mut st = SwitcherState::new();
        let t0 = Instant::now();
        st.on_ipc_message(1, cycle(vec![win("10", "A")], 0), t0);
        let actions = st.on_ipc_message(2, focus(vec![]), t0);
        assert_eq!(actions, vec![SwitcherAction::Hide]);
        assert!(!st.is_visible);
    }

    #[test]
    fn user_focusing_external_window_without_close_cancels_switcher() {
        let mut st = SwitcherState::new();
        let t0 = Instant::now();
        let wins = vec![win("10", "A"), win("20", "B")];
        st.on_ipc_message(1, cycle(wins.clone(), 1), t0);
        // Same window set reordered -> external click/focus, not a close.
        let reordered = vec![win("20", "B"), win("10", "A")];
        let actions = st.on_ipc_message(2, focus(reordered), t0);
        assert_eq!(actions, vec![SwitcherAction::Hide]);
        assert!(!st.is_visible);
    }

    #[test]
    fn fast_alt_tap_where_release_arrives_just_before_cycle_commits_instead_of_sticking() {
        let mut st = SwitcherState::new();
        let t0 = Instant::now();
        st.on_alt_pressed();
        assert!(st.on_alt_released(t0).is_empty());

        let actions = st.on_ipc_message(
            1,
            cycle(vec![win("10", "A"), win("20", "B")], 1),
            t0 + Duration::from_millis(5),
        );
        assert!(!st.is_visible);
        assert_eq!(
            actions,
            vec![SwitcherAction::CommitSelection {
                candidate_wids: vec!["20".into(), "10".into()],
                override_focus: false,
            }]
        );
    }

    #[test]
    fn stale_alt_release_older_than_window_does_not_swallow_new_cycle() {
        let mut st = SwitcherState::new();
        let t0 = Instant::now();
        st.on_alt_released(t0);
        let actions = st.on_ipc_message(
            1,
            cycle(vec![win("10", "A"), win("20", "B")], 1),
            t0 + Duration::from_millis(200),
        );
        assert!(st.is_visible);
        assert_eq!(actions, vec![SwitcherAction::Redraw]);
    }

    #[test]
    fn out_of_order_ipc_seq_never_clobbers_newer_key_press() {
        let mut st = SwitcherState::new();
        let t0 = Instant::now();
        let wins = vec![win("10", "A"), win("20", "B"), win("30", "C")];

        st.on_ipc_message(2, cycle(wins.clone(), 2), t0);
        assert_eq!(st.selected_wid.as_deref(), Some("30"));

        // Older seq=1 arrives late -> ignored!
        let actions = st.on_ipc_message(1, cycle(wins, 1), t0);
        assert!(actions.is_empty());
        assert_eq!(st.selected_wid.as_deref(), Some("30"));
        assert_eq!(st.focus_index, 2);
    }

    #[test]
    fn middle_click_removes_card_and_keeps_selected_wid() {
        let mut st = SwitcherState::new();
        let t0 = Instant::now();
        let wins = vec![win("10", "A"), win("20", "B"), win("30", "C")];
        st.on_ipc_message(1, cycle(wins, 2), t0);

        let actions = st.on_middle_click_card(0);
        assert_eq!(
            actions,
            vec![
                SwitcherAction::CloseWindow { wid: "10".into() },
                SwitcherAction::Redraw,
            ]
        );
        assert_eq!(st.windows.len(), 2);
        assert_eq!(st.selected_wid.as_deref(), Some("30"));
        assert_eq!(st.focus_index, 1);
    }

    #[test]
    fn visible_slice_handles_500_windows_in_o1() {
        assert_eq!(visible_slice(10, 3, 14), 0..10);
        assert_eq!(visible_slice(500, 0, 14), 0..14);
        assert_eq!(visible_slice(500, 250, 14), 243..257);
        assert_eq!(visible_slice(500, 499, 14), 486..500);
        for idx in 0..500 {
            let r = visible_slice(500, idx, 14);
            assert_eq!(r.len(), 14);
            assert!(r.contains(&idx));
        }
    }
}
