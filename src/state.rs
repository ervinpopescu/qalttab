use std::collections::HashSet;
use std::ops::Range;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// If Alt is released immediately before `CycleWindows` finishes arriving over IPC
/// (a fast Alt+Tab tap), commit the selection instead of leaving the switcher stuck open.
const EARLY_RELEASE_WINDOW: Duration = Duration::from_millis(50);

/// Grace window after a window close during which follow-up `client_focus` messages
/// (from Qtile's `client_killed` + `group.remove` hooks, or arriving after `on_live_wids`
/// / middle-click already pruned the closed window) are treated as part of that close
/// rather than an external focus change.
const CLOSE_FOCUS_SETTLE_WINDOW: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AltKeyEvent {
    Pressed,
    Released,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PointerEvent {
    Move(f32, f32),
    Leave,
    LeftClick(f32, f32),
    MiddleClick(f32, f32),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MessageType {
    ClientFocus,
    CycleWindows,
    CycleNext,
    CyclePrev,
    Commit,
    Cancel,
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
    last_mru_rev: u64,
    pending_early_release: Option<Instant>,
    last_window_close: Option<Instant>,
    closed_wids: HashSet<String>,
    canceled_while_alt_held: bool,
    last_committed_at: Option<Instant>,
}

impl SwitcherState {
    pub fn new() -> Self {
        Self::default()
    }

    fn reset_hidden_state(&mut self) {
        self.is_visible = false;
        self.selected_wid = None;
        self.hovered_index = None;
        self.selection_overridden = false;
        self.last_window_close = None;
        self.closed_wids.clear();
    }

    pub fn on_alt_pressed(&mut self) {
        self.pending_early_release = None;
        self.canceled_while_alt_held = false;
    }

    /// Cancel the open overlay without committing any selection (e.g., on Escape).
    pub fn on_escape(&mut self) -> Vec<SwitcherAction> {
        if !self.is_visible {
            return Vec::new();
        }
        self.reset_hidden_state();
        self.pending_early_release = None;
        self.canceled_while_alt_held = true;
        vec![SwitcherAction::Hide]
    }

    pub fn on_alt_released(&mut self, now: Instant) -> Vec<SwitcherAction> {
        if self.is_visible {
            let candidate_wids = build_candidate_wids(&self.windows, self.focus_index);
            let override_focus = self.selection_overridden;
            self.reset_hidden_state();
            self.pending_early_release = None;
            self.canceled_while_alt_held = false;
            self.last_committed_at = Some(now);
            vec![
                SwitcherAction::Hide,
                SwitcherAction::CommitSelection {
                    candidate_wids,
                    override_focus,
                },
            ]
        } else if self.canceled_while_alt_held {
            self.canceled_while_alt_held = false;
            self.pending_early_release = None;
            Vec::new()
        } else if self
            .last_committed_at
            .is_some_and(|t| now.saturating_duration_since(t) <= EARLY_RELEASE_WINDOW)
        {
            // Ignore duplicate release from a second input source right after a commit.
            self.pending_early_release = None;
            Vec::new()
        } else {
            self.pending_early_release = Some(now);
            Vec::new()
        }
    }

    /// Step selection forward (`delta > 0`) or backward (`delta < 0`) with wrap-around
    /// when `Tab` / `Shift+Tab` is delivered directly to the exclusive layer surface.
    pub fn on_step(&mut self, delta: isize) -> Vec<SwitcherAction> {
        if !self.is_visible || self.windows.is_empty() || delta == 0 {
            return Vec::new();
        }
        let len = self.windows.len();
        let next = if delta > 0 {
            (self.focus_index + (delta as usize) % len) % len
        } else {
            let back = delta.unsigned_abs() % len;
            (self.focus_index + len - back) % len
        };
        self.focus_index = next;
        self.selected_wid = Some(self.windows[next].id.clone());
        self.selection_overridden = true;
        self.hovered_index = None;
        vec![SwitcherAction::Redraw]
    }

    pub fn on_ipc_message(
        &mut self,
        seq: u64,
        response: Response,
        now: Instant,
    ) -> Vec<SwitcherAction> {
        self.on_ipc_message_with_mru(seq, response, None, now)
    }

    pub fn on_ipc_message_with_mru(
        &mut self,
        seq: u64,
        response: Response,
        mru_snapshot: Option<&[WindowEntry]>,
        now: Instant,
    ) -> Vec<SwitcherAction> {
        self.on_ipc_message_with_mru_rev(seq, response, mru_snapshot.map(|s| (0, s)), now)
    }

    pub fn on_ipc_message_with_mru_rev(
        &mut self,
        seq: u64,
        response: Response,
        mru_snapshot: Option<(u64, &[WindowEntry])>,
        now: Instant,
    ) -> Vec<SwitcherAction> {
        if seq != 0 && seq <= self.last_applied_seq {
            return Vec::new();
        }
        if seq != 0 {
            self.last_applied_seq = seq;
        }
        let snapshot = mru_snapshot.map(|(rev, snap)| {
            if rev != 0 {
                self.record_mru_rev(rev);
            }
            snap
        });

        match response.message_type {
            MessageType::CycleWindows => self.handle_cycle_windows(response, now),
            MessageType::ClientFocus => self.handle_client_focus(response, now),
            MessageType::CycleNext => self.on_cycle_delta(1, snapshot, now),
            MessageType::CyclePrev => self.on_cycle_delta(-1, snapshot, now),
            MessageType::Commit => self.on_explicit_commit(),
            MessageType::Cancel => self.on_cancel(),
            MessageType::None => Vec::new(),
        }
    }

    /// Commit the active selection only if the overlay is currently visible.
    /// Unlike `on_alt_released` (physical modifier release), explicit IPC `commit`
    /// while hidden is a no-op and never arms the early-release grace window.
    pub fn on_explicit_commit(&mut self) -> Vec<SwitcherAction> {
        self.pending_early_release = None;
        if !self.is_visible {
            return Vec::new();
        }
        let candidate_wids = build_candidate_wids(&self.windows, self.focus_index);
        let override_focus = self.selection_overridden;
        self.reset_hidden_state();
        self.canceled_while_alt_held = false;
        vec![
            SwitcherAction::Hide,
            SwitcherAction::CommitSelection {
                candidate_wids,
                override_focus,
            },
        ]
    }

    /// Hide the overlay without committing a focus change.
    pub fn on_cancel(&mut self) -> Vec<SwitcherAction> {
        self.pending_early_release = None;
        if !self.is_visible {
            return Vec::new();
        }
        self.reset_hidden_state();
        vec![SwitcherAction::Hide]
    }

    /// Cycle selection forward (`delta > 0`) or backward (`delta < 0`) without requiring
    /// an external `alttab_hooks` script to resend the entire window list on every tap.
    ///
    /// When `mru_snapshot` is provided:
    /// - If closed, adopts the latest MRU order before stepping from index 0.
    /// - If already visible, reconciles surviving windows against the fresh MRU list
    ///   before advancing so a just-closed window cannot be selected before the pending
    ///   MRU wakeup arrives.
    pub fn on_cycle_delta(
        &mut self,
        delta: isize,
        mru_snapshot: Option<&[WindowEntry]>,
        now: Instant,
    ) -> Vec<SwitcherAction> {
        self.canceled_while_alt_held = false;
        let mut selected_removed_slot: Option<usize> = None;
        if let Some(snapshot) = mru_snapshot {
            if !self.is_visible {
                self.windows = snapshot.to_vec();
            } else if snapshot.is_empty() {
                self.windows.clear();
            } else {
                let (_changed, selected_survived, survivors_before) =
                    self.reconcile_visible_windows(snapshot);
                if !selected_survived {
                    selected_removed_slot = Some(survivors_before);
                }
            }
        }

        if self.windows.is_empty() {
            let was_visible = self.is_visible;
            self.focus_index = 0;
            self.reset_hidden_state();
            return if was_visible {
                vec![SwitcherAction::Hide]
            } else {
                Vec::new()
            };
        }

        let len = self.windows.len() as isize;
        let next = if !self.is_visible {
            delta.rem_euclid(len) as usize
        } else if let Some(slot_idx) = selected_removed_slot {
            // The previously selected window disappeared before this tap: `slot_idx` is the
            // count of surviving pre-update windows before it, so forward (+1) lands on the
            // next surviving neighbor at `slot_idx` and backward (-1) lands on the previous one.
            let offset = if delta > 0 { delta - 1 } else { delta };
            (slot_idx as isize + offset).rem_euclid(len) as usize
        } else {
            let base = self.focus_index.min(self.windows.len() - 1) as isize;
            (base + delta).rem_euclid(len) as usize
        };
        self.focus_index = next;
        self.selected_wid = Some(self.windows[next].id.clone());
        self.hovered_index = None;
        if !self.is_visible {
            self.selection_overridden = false;
        }

        if !self.is_visible
            && let Some(released_at) = self.pending_early_release.take()
            && now.saturating_duration_since(released_at) <= EARLY_RELEASE_WINDOW
        {
            let candidate_wids = build_candidate_wids(&self.windows, next);
            self.selected_wid = None;
            return vec![SwitcherAction::CommitSelection {
                candidate_wids,
                override_focus: false,
            }];
        }

        self.is_visible = true;
        vec![SwitcherAction::Redraw]
    }

    /// Record the revision of the MRU snapshot adopted by the UI (used to reject older
    /// queued updates after opening the overlay from a newer snapshot).
    pub fn record_mru_rev(&mut self, rev: u64) {
        if rev > self.last_mru_rev {
            self.last_mru_rev = rev;
        }
    }

    /// Reconcile the switcher against a versioned MRU snapshot, ignoring stale revisions.
    pub fn on_mru_update_rev(
        &mut self,
        rev: u64,
        mru_windows: &[WindowEntry],
    ) -> Vec<SwitcherAction> {
        if rev != 0 && rev < self.last_mru_rev {
            return Vec::new();
        }
        if rev != 0 {
            self.last_mru_rev = rev;
        }
        self.on_mru_update(mru_windows)
    }

    /// Reconcile the switcher against an updated MRU list from `qtile-rs` events.
    ///
    /// When hidden, simply caches the latest MRU order. When visible, updates metadata,
    /// removes closed windows, appends newly managed windows without shifting the user's
    /// active highlight, and keeps `selected_wid` glued to the same surviving window.
    pub fn on_mru_update(&mut self, mru_windows: &[WindowEntry]) -> Vec<SwitcherAction> {
        if !self.is_visible {
            self.windows = mru_windows.to_vec();
            return Vec::new();
        }

        if mru_windows.is_empty() {
            self.windows.clear();
            self.focus_index = 0;
            self.reset_hidden_state();
            return vec![SwitcherAction::Hide];
        }

        let (changed, _, _) = self.reconcile_visible_windows(mru_windows);
        if changed {
            vec![SwitcherAction::Redraw]
        } else {
            Vec::new()
        }
    }

    /// Reconcile a visible window list against a non-empty fresh MRU snapshot while keeping
    /// existing display order for survivors. Returns `(changed, selected_survived, survivors_before)`
    /// where `survivors_before` is the number of surviving pre-update windows strictly before the
    /// previous selection.
    fn reconcile_visible_windows(&mut self, mru_windows: &[WindowEntry]) -> (bool, bool, usize) {
        let old_sel_pos = self
            .selected_wid
            .as_deref()
            .and_then(|sel| self.windows.iter().position(|w| w.id == sel))
            .unwrap_or_else(|| self.focus_index.min(self.windows.len()));
        let live_by_id: std::collections::HashMap<&str, &WindowEntry> =
            mru_windows.iter().map(|w| (w.id.as_str(), w)).collect();

        let mut updated = Vec::with_capacity(mru_windows.len());
        let mut seen = HashSet::with_capacity(mru_windows.len());
        let mut survivors_before = 0usize;
        for (idx, existing) in self.windows.iter().enumerate() {
            if let Some(&fresh) = live_by_id.get(existing.id.as_str()) {
                if idx < old_sel_pos {
                    survivors_before += 1;
                }
                updated.push(fresh.clone());
                seen.insert(existing.id.as_str());
            }
        }
        for fresh in mru_windows {
            if !seen.contains(fresh.id.as_str()) {
                updated.push(fresh.clone());
            }
        }

        let changed = updated != self.windows;
        if changed {
            self.windows = updated;
        }
        let selected_survived = if let Some(ref sel) = self.selected_wid
            && let Some(pos) = self.windows.iter().position(|w| w.id == *sel)
        {
            self.focus_index = pos;
            true
        } else {
            self.focus_index = survivors_before.min(self.windows.len() - 1);
            self.selected_wid = Some(self.windows[self.focus_index].id.clone());
            self.selection_overridden = true;
            false
        };
        if let Some(h) = self.hovered_index
            && h >= self.windows.len()
        {
            self.hovered_index = None;
        }
        (changed, selected_survived, survivors_before)
    }

    fn handle_cycle_windows(&mut self, response: Response, now: Instant) -> Vec<SwitcherAction> {
        self.canceled_while_alt_held = false;
        if response.windows.is_empty() {
            let was_visible = self.is_visible;
            self.windows.clear();
            self.focus_index = 0;
            self.reset_hidden_state();
            return if was_visible {
                vec![SwitcherAction::Hide]
            } else {
                Vec::new()
            };
        }

        if !self.is_visible {
            self.last_window_close = None;
            self.closed_wids.clear();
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
            let candidate_wids = build_candidate_wids(&self.windows, idx);
            self.reset_hidden_state();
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

    fn handle_client_focus(&mut self, response: Response, now: Instant) -> Vec<SwitcherAction> {
        if !self.is_visible {
            self.windows = response.windows;
            return Vec::new();
        }

        // Never resurrect a window already pruned during this open overlay session.
        let filtered: Vec<WindowEntry> = response
            .windows
            .into_iter()
            .filter(|w| !self.closed_wids.contains(&w.id))
            .collect();

        if filtered.is_empty() {
            self.windows.clear();
            self.focus_index = 0;
            self.reset_hidden_state();
            return vec![SwitcherAction::Hide];
        }

        // Distinguish a window closing while the switcher is open (Qtile's
        // unmanage() fires client_killed -> client_focus and group.remove() ->
        // layout_all() -> client_focus, and on_live_wids / middle-click may
        // have already pruned the closed window first) from a user deliberately
        // focusing a different window outside the switcher.
        let new_ids: HashSet<&str> = filtered.iter().map(|w| w.id.as_str()).collect();
        let mut window_closed = false;
        for w in &self.windows {
            if !new_ids.contains(w.id.as_str()) {
                self.closed_wids.insert(w.id.clone());
                window_closed = true;
            }
        }
        if window_closed {
            self.last_window_close = Some(now);
        }

        let recent_close = self
            .last_window_close
            .is_some_and(|t| now.saturating_duration_since(t) <= CLOSE_FOCUS_SETTLE_WINDOW);
        let same_front_window = self.windows.len() == filtered.len()
            && self.windows.first().map(|w| w.id.as_str())
                == filtered.first().map(|w| w.id.as_str());

        if !window_closed && !recent_close && !same_front_window {
            self.windows = filtered;
            self.reset_hidden_state();
            return vec![SwitcherAction::Hide];
        }

        let prev_focus_index = self.focus_index;
        let prev_selected = self.selected_wid.clone();
        let windows_changed = self.windows != filtered;
        self.windows = filtered;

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

        if window_closed
            || windows_changed
            || self.focus_index != prev_focus_index
            || self.selected_wid != prev_selected
        {
            vec![SwitcherAction::Redraw]
        } else {
            Vec::new()
        }
    }

    /// Reconcile the open window list against the authoritative live window IDs
    /// reported by Qtile. Needed when a non-focused window closes while the
    /// switcher is open and Qtile emits no `client_focus` IPC message.
    pub fn on_live_wids(
        &mut self,
        live_wids: &HashSet<String>,
        now: Instant,
    ) -> Vec<SwitcherAction> {
        if !self.is_visible {
            return Vec::new();
        }
        let before = self.windows.len();
        self.windows.retain(|w| {
            let alive = live_wids.contains(&w.id);
            if !alive {
                self.closed_wids.insert(w.id.clone());
            }
            alive
        });
        if self.windows.len() == before {
            return Vec::new();
        }
        self.last_window_close = Some(now);

        if self.windows.is_empty() {
            self.focus_index = 0;
            self.reset_hidden_state();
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

    /// Update hover highlight by stable window ID; ignores IDs no longer in the list.
    pub fn on_hover_wid(&mut self, wid: Option<&str>) -> bool {
        let idx = wid.and_then(|target| self.windows.iter().position(|w| w.id == target));
        self.on_hover(idx)
    }

    /// Left-click a card resolved by stable window ID. Discards the click if that
    /// window closed before the event was processed.
    pub fn on_click_wid(&mut self, wid: &str) -> Vec<SwitcherAction> {
        let Some(pos) = self.windows.iter().position(|w| w.id == wid) else {
            return Vec::new();
        };
        self.on_click_card(pos)
    }

    /// Middle-click a card resolved by stable window ID. Discards the click if that
    /// window closed before the event was processed.
    pub fn on_middle_click_wid(&mut self, wid: &str) -> Vec<SwitcherAction> {
        let Some(pos) = self.windows.iter().position(|w| w.id == wid) else {
            return Vec::new();
        };
        self.on_middle_click_card(pos, Instant::now())
    }

    pub fn on_click_card(&mut self, window_index: usize) -> Vec<SwitcherAction> {
        if !self.is_visible || window_index >= self.windows.len() {
            return Vec::new();
        }
        let mut candidates = build_candidate_wids(&self.windows, window_index);
        let wid = candidates.remove(0);
        self.reset_hidden_state();
        self.pending_early_release = None;
        self.canceled_while_alt_held = false;
        vec![
            SwitcherAction::Hide,
            SwitcherAction::FocusClicked {
                wid,
                fallback_wids: candidates,
            },
        ]
    }

    pub fn on_middle_click_card(
        &mut self,
        window_index: usize,
        now: Instant,
    ) -> Vec<SwitcherAction> {
        if !self.is_visible || window_index >= self.windows.len() {
            return Vec::new();
        }
        let closed = self.windows.remove(window_index);
        self.closed_wids.insert(closed.id.clone());
        self.last_window_close = Some(now);
        let mut actions = vec![SwitcherAction::CloseWindow {
            wid: closed.id.clone(),
        }];

        if self.windows.is_empty() {
            self.focus_index = 0;
            self.reset_hidden_state();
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
    fn selected_window_close_survives_duplicate_qtile_client_focus_and_live_wids_race() {
        let mut st = SwitcherState::new();
        let t0 = Instant::now();
        let initial = vec![
            win("10", "A"),
            win("20", "B"),
            win("30", "C"),
            win("40", "D"),
        ];

        // Select "20" (index 1) while 4 windows are open.
        assert_eq!(
            st.on_ipc_message(1, cycle(initial, 1), t0),
            vec![SwitcherAction::Redraw]
        );
        assert_eq!(st.selected_wid.as_deref(), Some("20"));

        // Qtile's unmanage() fires client_killed -> client_focus #1 and then
        // group.remove() -> layout_all() -> client_focus #2 with the same 3 survivors.
        let after_close = vec![win("10", "A"), win("30", "C"), win("40", "D")];
        assert_eq!(
            st.on_ipc_message(2, focus(after_close.clone()), t0 + Duration::from_millis(5)),
            vec![SwitcherAction::Redraw]
        );
        assert!(st.is_visible);
        assert_eq!(st.selected_wid.as_deref(), Some("30"));

        // Second client_focus from group.remove() must NOT dismiss the overlay.
        let actions = st.on_ipc_message(3, focus(after_close), t0 + Duration::from_millis(10));
        assert!(
            !actions.contains(&SwitcherAction::Hide),
            "duplicate client_focus after close must not hide overlay: {actions:?}"
        );
        assert!(st.is_visible, "overlay must stay open with 3 windows left");
        assert_eq!(st.selected_wid.as_deref(), Some("30"));
        assert_eq!(st.focus_index, 1);

        // Also verify on_live_wids pruning selected "30" BEFORE client_focus arrives.
        let live: HashSet<String> = ["10", "40"].into_iter().map(String::from).collect();
        assert_eq!(
            st.on_live_wids(&live, t0 + Duration::from_millis(15)),
            vec![SwitcherAction::Redraw]
        );
        assert!(st.is_visible);
        assert_eq!(st.selected_wid.as_deref(), Some("40"));

        // Late client_focus with the remaining 2 windows (even reordered) must NOT hide.
        let actions = st.on_ipc_message(
            4,
            focus(vec![win("40", "D"), win("10", "A")]),
            t0 + Duration::from_millis(20),
        );
        assert!(
            !actions.contains(&SwitcherAction::Hide),
            "late client_focus after live_wids prune must not hide overlay: {actions:?}"
        );
        assert!(st.is_visible, "overlay must stay open with 2 windows left");
        assert_eq!(st.selected_wid.as_deref(), Some("40"));
    }

    #[test]
    fn escape_cancels_overlay_without_committing_on_subsequent_alt_release() {
        let mut st = SwitcherState::new();
        let t0 = Instant::now();
        let wins = vec![win("10", "A"), win("20", "B"), win("30", "C")];

        st.on_alt_pressed();
        assert_eq!(
            st.on_ipc_message(1, cycle(wins.clone(), 1), t0),
            vec![SwitcherAction::Redraw]
        );
        assert!(st.is_visible);
        assert_eq!(st.selected_wid.as_deref(), Some("20"));

        // Pressing Escape hides the overlay without emitting CommitSelection.
        assert_eq!(st.on_escape(), vec![SwitcherAction::Hide]);
        assert!(!st.is_visible);
        assert_eq!(st.selected_wid, None);

        // Releasing Alt afterward must neither commit nor swallow a fast re-open.
        assert!(
            st.on_alt_released(t0 + Duration::from_millis(10))
                .is_empty()
        );
        assert_eq!(
            st.on_ipc_message(2, cycle(wins, 1), t0 + Duration::from_millis(20)),
            vec![SwitcherAction::Redraw]
        );
        assert!(st.is_visible);
    }

    #[test]
    fn keyboard_tab_and_shift_tab_step_selection_and_commit_with_override() {
        let mut st = SwitcherState::new();
        let t0 = Instant::now();
        let wins = vec![
            win("10", "A"),
            win("20", "B"),
            win("30", "C"),
            win("40", "D"),
        ];

        // Press #1 arrives from Qtile IPC at index 1 ("20").
        st.on_alt_pressed();
        assert_eq!(
            st.on_ipc_message(1, cycle(wins, 1), t0),
            vec![SwitcherAction::Redraw]
        );
        assert_eq!(st.focus_index, 1);
        assert_eq!(st.selected_wid.as_deref(), Some("20"));

        // Press #2, #3, #4 via wl_keyboard Tab advance 1 -> 2 -> 3 -> 0 (wrap).
        assert_eq!(st.on_step(1), vec![SwitcherAction::Redraw]);
        assert_eq!(st.focus_index, 2);
        assert_eq!(st.selected_wid.as_deref(), Some("30"));

        assert_eq!(st.on_step(1), vec![SwitcherAction::Redraw]);
        assert_eq!(st.focus_index, 3);
        assert_eq!(st.selected_wid.as_deref(), Some("40"));

        assert_eq!(st.on_step(1), vec![SwitcherAction::Redraw]);
        assert_eq!(st.focus_index, 0);
        assert_eq!(st.selected_wid.as_deref(), Some("10"));

        // Shift+Tab / ISO_Left_Tab wraps backward 0 -> 3 -> 2 ("30").
        assert_eq!(st.on_step(-1), vec![SwitcherAction::Redraw]);
        assert_eq!(st.focus_index, 3);
        assert_eq!(st.selected_wid.as_deref(), Some("40"));

        assert_eq!(st.on_step(-1), vec![SwitcherAction::Redraw]);
        assert_eq!(st.focus_index, 2);
        assert_eq!(st.selected_wid.as_deref(), Some("30"));

        // Alt release commits "30" with override_focus = true (Qtile stayed at index 1).
        let actions = st.on_alt_released(t0 + Duration::from_millis(50));
        assert_eq!(
            actions,
            vec![
                SwitcherAction::Hide,
                SwitcherAction::CommitSelection {
                    candidate_wids: vec!["30".into(), "40".into(), "20".into(), "10".into()],
                    override_focus: true,
                }
            ]
        );

        // Stepping while hidden is a no-op.
        assert!(st.on_step(1).is_empty());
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

        let actions = st.on_middle_click_card(0, t0);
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

        // Follow-up Qtile client_focus after middle-click close keeps overlay open.
        let follow_up = st.on_ipc_message(
            2,
            focus(vec![win("20", "B"), win("30", "C")]),
            t0 + Duration::from_millis(10),
        );
        assert!(!follow_up.contains(&SwitcherAction::Hide));
        assert!(st.is_visible);
        assert_eq!(st.selected_wid.as_deref(), Some("30"));
    }

    #[test]
    fn live_wids_reconciliation_removes_closed_window_without_client_focus() {
        let mut st = SwitcherState::new();
        let t0 = Instant::now();
        let wins: Vec<_> = (0..40)
            .map(|i| win(&(100 + i).to_string(), &format!("W{i}")))
            .collect();

        // Switcher open at "2 / 40" (index 1, wid "101").
        assert_eq!(
            st.on_ipc_message(1, cycle(wins, 1), t0),
            vec![SwitcherAction::Redraw]
        );
        assert_eq!(st.windows.len(), 40);
        assert_eq!(st.selected_wid.as_deref(), Some("101"));

        // Selected window "101" closes; Qtile sends no client_focus because
        // focus_history[0] ("100") remained focused.
        let mut live: HashSet<String> = (0..40).map(|i| (100 + i).to_string()).collect();
        live.remove("101");

        assert_eq!(st.on_live_wids(&live, t0), vec![SwitcherAction::Redraw]);
        assert!(st.is_visible);
        assert_eq!(st.windows.len(), 39);
        assert_eq!(st.focus_index, 1);
        assert_eq!(st.selected_wid.as_deref(), Some("102"));

        // Now non-selected window "100" closes; selection stays glued to "102" at index 0.
        live.remove("100");
        assert_eq!(st.on_live_wids(&live, t0), vec![SwitcherAction::Redraw]);
        assert_eq!(st.windows.len(), 38);
        assert_eq!(st.focus_index, 0);
        assert_eq!(st.selected_wid.as_deref(), Some("102"));

        let actions = st.on_alt_released(t0);
        assert_eq!(actions[0], SwitcherAction::Hide);
        match &actions[1] {
            SwitcherAction::CommitSelection {
                candidate_wids,
                override_focus,
            } => {
                assert_eq!(candidate_wids[0], "102");
                assert!(*override_focus);
            }
            other => panic!("unexpected action: {other:?}"),
        }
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

    #[test]
    fn cycle_delta_opens_wraps_and_commits_with_mru_snapshot() {
        let mut st = SwitcherState::new();
        let t0 = Instant::now();
        let mru = vec![win("10", "A"), win("20", "B"), win("30", "C")];

        // First forward press selects index 1 ("20").
        assert_eq!(
            st.on_cycle_delta(1, Some(&mru), t0),
            vec![SwitcherAction::Redraw]
        );
        assert!(st.is_visible);
        assert_eq!(st.focus_index, 1);
        assert_eq!(st.selected_wid.as_deref(), Some("20"));

        // Second forward press selects index 2 ("30").
        assert_eq!(st.on_cycle_delta(1, None, t0), vec![SwitcherAction::Redraw]);
        assert_eq!(st.focus_index, 2);
        assert_eq!(st.selected_wid.as_deref(), Some("30"));

        // Reverse press moves back to index 1 ("20").
        assert_eq!(
            st.on_cycle_delta(-1, None, t0),
            vec![SwitcherAction::Redraw]
        );
        assert_eq!(st.focus_index, 1);

        // Cancel hides without committing focus.
        assert_eq!(st.on_cancel(), vec![SwitcherAction::Hide]);
        assert!(!st.is_visible);

        // Opening with reverse press wraps to last window ("30").
        assert_eq!(
            st.on_cycle_delta(-1, Some(&mru), t0),
            vec![SwitcherAction::Redraw]
        );
        assert_eq!(st.focus_index, 2);
        assert_eq!(st.selected_wid.as_deref(), Some("30"));
    }

    #[test]
    fn mru_update_while_open_reconciles_additions_and_closures_preserving_selection() {
        let mut st = SwitcherState::new();
        let t0 = Instant::now();
        let mru = vec![win("10", "A"), win("20", "B"), win("30", "C")];

        st.on_cycle_delta(1, Some(&mru), t0);
        st.on_cycle_delta(1, None, t0);
        assert_eq!(st.selected_wid.as_deref(), Some("30"));
        assert_eq!(st.focus_index, 2);

        // Window "20" closes and new window "40" appears while overlay is open.
        let updated_mru = vec![win("10", "A"), win("30", "C-renamed"), win("40", "D")];
        assert_eq!(st.on_mru_update(&updated_mru), vec![SwitcherAction::Redraw]);
        assert_eq!(st.windows.len(), 3);
        assert_eq!(st.focus_index, 1);
        assert_eq!(st.selected_wid.as_deref(), Some("30"));
        assert_eq!(st.windows[1].name, "C-renamed");
        assert_eq!(st.windows[2].id, "40");
    }

    #[test]
    fn explicit_commit_while_hidden_does_not_arm_early_release() {
        let mut st = SwitcherState::new();
        let t0 = Instant::now();
        let mru = vec![win("10", "A"), win("20", "B")];

        let commit_actions = st.on_ipc_message(
            1,
            Response {
                message_type: MessageType::Commit,
                windows: Vec::new(),
                focus_index: None,
            },
            t0,
        );
        assert!(commit_actions.is_empty());

        // A cycle arriving within 50ms of hidden explicit commit must open the overlay,
        // not auto-commit immediately.
        let cycle_actions = st.on_ipc_message_with_mru(
            2,
            Response {
                message_type: MessageType::CycleNext,
                windows: Vec::new(),
                focus_index: None,
            },
            Some(&mru),
            t0 + Duration::from_millis(5),
        );
        assert_eq!(cycle_actions, vec![SwitcherAction::Redraw]);
        assert!(st.is_visible);
    }

    #[test]
    fn delayed_cycle_cannot_undo_later_cancel() {
        let mut st = SwitcherState::new();
        let t0 = Instant::now();
        let mru = vec![win("10", "A"), win("20", "B")];

        // Cancel arrives with seq=2 before delayed cycle with seq=1.
        let _ = st.on_ipc_message(
            2,
            Response {
                message_type: MessageType::Cancel,
                windows: Vec::new(),
                focus_index: None,
            },
            t0,
        );
        let stale = st.on_ipc_message_with_mru(
            1,
            Response {
                message_type: MessageType::CycleNext,
                windows: Vec::new(),
                focus_index: None,
            },
            Some(&mru),
            t0,
        );
        assert!(stale.is_empty());
        assert!(!st.is_visible);
    }

    #[test]
    fn stale_mru_revision_cannot_overwrite_newer_snapshot_selection() {
        let mut st = SwitcherState::new();
        let t0 = Instant::now();
        let newer = vec![win("10", "A"), win("20", "B"), win("30", "C")];
        let older = vec![win("10", "A"), win("20", "B")];

        st.record_mru_rev(5);
        st.on_cycle_delta(1, Some(&newer), t0);
        st.on_cycle_delta(1, None, t0);
        assert_eq!(st.selected_wid.as_deref(), Some("30"));

        // Older rev=4 arrives late without "30" -> must be ignored.
        let actions = st.on_mru_update_rev(4, &older);
        assert!(actions.is_empty());
        assert_eq!(st.selected_wid.as_deref(), Some("30"));
        assert_eq!(st.windows.len(), 3);
    }

    #[test]
    fn click_and_middle_click_by_wid_discard_closed_window() {
        let mut st = SwitcherState::new();
        let t0 = Instant::now();
        let initial = vec![win("10", "A"), win("20", "B"), win("30", "C")];
        st.on_cycle_delta(1, Some(&initial), t0);

        // Window "10" closes before queued middle-click on "10" is processed.
        st.on_mru_update(&[win("20", "B"), win("30", "C")]);
        assert!(st.on_middle_click_wid("10").is_empty());
        assert!(st.on_click_wid("10").is_empty());
        assert_eq!(st.windows.len(), 2);

        // Middle-click on still-live "30" closes "30" regardless of shifted index.
        let acts = st.on_middle_click_wid("30");
        assert_eq!(
            acts,
            vec![
                SwitcherAction::CloseWindow { wid: "30".into() },
                SwitcherAction::Redraw,
            ]
        );
    }

    #[test]
    fn cycle_delta_while_visible_reconciles_fresh_mru_before_advancing() {
        let mut st = SwitcherState::new();
        let t0 = Instant::now();
        let initial = vec![win("10", "A"), win("20", "B"), win("30", "C")];

        // Open overlay on index 1 ("20"), then step back to index 0 ("10").
        st.on_cycle_delta(1, Some(&initial), t0);
        st.on_cycle_delta(-1, None, t0);
        assert!(st.is_visible);
        assert_eq!(st.selected_wid.as_deref(), Some("10"));

        // Window "20" closes in qtile-rs before the pending MruWake arrives.
        // The next CycleNext passes the fresh MRU snapshot [10, 30].
        let fresh_mru = vec![win("10", "A"), win("30", "C")];
        let actions = st.on_cycle_delta(1, Some(&fresh_mru), t0);
        assert_eq!(actions, vec![SwitcherAction::Redraw]);
        assert!(
            st.windows.iter().all(|w| w.id != "20"),
            "closed window 20 must be reconciled out before advancing"
        );
        assert_eq!(
            st.selected_wid.as_deref(),
            Some("30"),
            "cycle must advance to surviving window 30, not closed window 20"
        );
    }

    #[test]
    fn cycle_delta_when_selected_window_closed_before_wake_advances_to_neighbor() {
        let mut st = SwitcherState::new();
        let t0 = Instant::now();
        let initial = vec![win("10", "A"), win("20", "B"), win("30", "C")];

        st.on_cycle_delta(1, Some(&initial), t0);
        assert_eq!(st.selected_wid.as_deref(), Some("20"));

        // Selected window "20" closes before MruWake arrives; next forward tap lands on "30".
        let fresh_mru = vec![win("10", "A"), win("30", "C")];
        assert_eq!(
            st.on_cycle_delta(1, Some(&fresh_mru), t0),
            vec![SwitcherAction::Redraw]
        );
        assert_eq!(st.selected_wid.as_deref(), Some("30"));

        // If all windows closed, cycle hides cleanly.
        assert_eq!(
            st.on_cycle_delta(1, Some(&[]), t0),
            vec![SwitcherAction::Hide]
        );
        assert!(!st.is_visible);
    }

    #[test]
    fn cycle_delta_after_closing_windows_before_and_at_selection_uses_surviving_neighbors() {
        let t0 = Instant::now();
        let initial = vec![
            win("10", "A"),
            win("20", "B"),
            win("30", "C"),
            win("40", "D"),
            win("50", "E"),
        ];
        // Both "10" (before selection) and "30" (at selection) close; survivors are [20, 40, 50].
        let after_two_closed = vec![win("20", "B"), win("40", "D"), win("50", "E")];

        // Forward (+1) from closed "30" must land on its surviving successor "40", not skip to "50".
        let mut st_fwd = SwitcherState::new();
        st_fwd.on_cycle_delta(1, Some(&initial), t0);
        st_fwd.on_cycle_delta(1, None, t0);
        assert_eq!(st_fwd.focus_index, 2);
        assert_eq!(st_fwd.selected_wid.as_deref(), Some("30"));
        assert_eq!(
            st_fwd.on_cycle_delta(1, Some(&after_two_closed), t0),
            vec![SwitcherAction::Redraw]
        );
        assert_eq!(st_fwd.focus_index, 1);
        assert_eq!(st_fwd.selected_wid.as_deref(), Some("40"));

        // Backward (-1) from closed "30" must land on its surviving predecessor "20", not jump forward to "40".
        let mut st_rev = SwitcherState::new();
        st_rev.on_cycle_delta(1, Some(&initial), t0);
        st_rev.on_cycle_delta(1, None, t0);
        assert_eq!(st_rev.selected_wid.as_deref(), Some("30"));
        assert_eq!(
            st_rev.on_cycle_delta(-1, Some(&after_two_closed), t0),
            vec![SwitcherAction::Redraw]
        );
        assert_eq!(st_rev.focus_index, 0);
        assert_eq!(st_rev.selected_wid.as_deref(), Some("20"));

        // Direct MRU update (without cycling) also lands on immediate surviving successor "40".
        let mut st_mru = SwitcherState::new();
        st_mru.on_cycle_delta(1, Some(&initial), t0);
        st_mru.on_cycle_delta(1, None, t0);
        assert_eq!(
            st_mru.on_mru_update(&after_two_closed),
            vec![SwitcherAction::Redraw]
        );
        assert_eq!(st_mru.focus_index, 1);
        assert_eq!(st_mru.selected_wid.as_deref(), Some("40"));
    }
}
