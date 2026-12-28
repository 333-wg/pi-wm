//! Freefall-parity `ActOrWait` smart screen settle, `FrameRing`, and `StreamGuard`.
//!
//! Ported from:
//! - `src/freefall/brain/settle.py`
//! - `src/freefall/brain/stream_guard.py`
//! - `src/freefall/capture/ring.py`

use std::collections::{BTreeMap, VecDeque};

use crate::elements::ElementTable;

/// Screen is considered still after this duration without a real change (seconds).
pub const QUIET_S: f64 = 0.30;
/// Window count change younger than this may still be sliding/animating in.
pub const OPEN_S: f64 = 0.35;
/// Extra settle cap past `react_s` when screen is actively loading or animating.
pub const SETTLE_EXTRA_S: f64 = 1.0;
/// Reaction timeout waiting for the first visible screen change after an action.
pub const DEFAULT_REACT_S: f64 = 1.5;
/// A thin strip <= 4px on either side is a blinking text caret or focus ring.
pub const CARET_PX: i64 = 4;
/// Small square <= 1% of frame area repeating >= 3 times in 1s is a loading spinner.
pub const SPINNER_SHARE: f64 = 0.01;
pub const SPINNER_REPEATS: usize = 3;

const BUSY_ROLES: &[&str] = &[
    "AXBusyIndicator",
    "AXProgressIndicator",
    "progress bar",
    "progressbar",
    "busy",
];

#[derive(Debug, Clone)]
pub struct RingFrame {
    pub seq: u32,
    pub t: f64,
    pub width: u32,
    pub height: u32,
    pub changed: bool,
    pub changed_rect: Option<[i64; 4]>,
    pub windows: Option<u32>,
}

/// Bounded ring of recent frame observations for change & settle analysis.
#[derive(Debug, Clone)]
pub struct FrameRing {
    cap: usize,
    frames: VecDeque<RingFrame>,
    pub changes: u64,
}

impl Default for FrameRing {
    fn default() -> Self {
        Self::new(48)
    }
}

impl FrameRing {
    pub fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(4),
            frames: VecDeque::new(),
            changes: 0,
        }
    }

    pub fn push(&mut self, frame: RingFrame) {
        if frame.changed {
            self.changes += 1;
        }
        self.frames.push_back(frame);
        while self.frames.len() > self.cap {
            self.frames.pop_front();
        }
    }

    pub fn newest(&self) -> Option<&RingFrame> {
        self.frames.back()
    }

    pub fn all(&self) -> Vec<RingFrame> {
        self.frames.iter().cloned().collect()
    }
}

fn inside(r: [i64; 4], area: [i64; 4], margin: i64) -> bool {
    r[0] >= area[0] - margin
        && r[1] >= area[1] - margin
        && r[0] + r[2] <= area[0] + area[2] + margin
        && r[1] + r[3] <= area[1] + area[3] + margin
}

fn is_caret(r: [i64; 4]) -> bool {
    r[2].min(r[3]) <= CARET_PX
}

fn overlaps(a: [i64; 4], b: [i64; 4]) -> bool {
    a[0] < b[0] + b[2] && b[0] < a[0] + a[2] && a[1] < b[1] + b[3] && b[1] < a[1] + a[3]
}

/// Areas that were already changing on their own before `since` (video, ticker, clock).
pub fn churn_areas(frames: &[RingFrame], since: f64) -> Vec<[i64; 4]> {
    let mut rects = Vec::new();
    for f in frames {
        if f.t > since || !f.changed {
            continue;
        }
        if let Some(r) = f.changed_rect {
            let area = (r[2].max(0) * r[3].max(0)) as f64;
            let frame_area = (f.width as f64 * f.height as f64).max(1.0);
            if !is_caret(r) && area < 0.5 * frame_area {
                rects.push(r);
            }
        }
    }
    let mut churn = Vec::new();
    for (i, &r) in rects.iter().enumerate() {
        if rects[..i]
            .iter()
            .any(|&o| inside(r, o, 8) || inside(o, r, 8))
        {
            churn.push(r);
        }
    }
    churn
}

/// Changed frames after `since` that represent genuine UI movement (not a caret or prior churn).
pub fn real_changes<'a>(
    frames: &'a [RingFrame],
    since: f64,
    churn: &[[i64; 4]],
) -> Vec<&'a RingFrame> {
    let mut out = Vec::new();
    for f in frames {
        if !f.changed || f.t <= since {
            continue;
        }
        if let Some(r) = f.changed_rect {
            if is_caret(r) || churn.iter().any(|&a| inside(r, a, 8)) {
                continue;
            }
        }
        out.push(f);
    }
    out
}

fn small_square(f: &RingFrame) -> Option<[i64; 4]> {
    let r = f.changed_rect?;
    if is_caret(r) || r[2] <= 0 || r[3] <= 0 {
        return None;
    }
    let area = (r[2] * r[3]) as f64;
    let frame_area = (f.width as f64 * f.height as f64).max(1.0);
    let ratio = r[2] as f64 / r[3] as f64;
    if area <= SPINNER_SHARE * frame_area && (0.5..=2.0).contains(&ratio) {
        Some(r)
    } else {
        None
    }
}

/// True if a small square region repeated >=3 times in the last second after `since` (spinner).
pub fn has_spinner(frames: &[RingFrame], since: f64, now: f64) -> bool {
    let recent: Vec<&RingFrame> = frames
        .iter()
        .filter(|f| f.changed && f.changed_rect.is_some() && f.t > now - 1.0 && f.t > since)
        .collect();
    let Some(last) = recent.last() else {
        return false;
    };
    let Some(r) = small_square(last) else {
        return false;
    };
    let same = recent
        .iter()
        .filter(|f| {
            small_square(f)
                .is_some_and(|o| inside(o, r, 8) || inside(r, o, 8))
        })
        .count();
    same >= SPINNER_REPEATS
}

/// True if a progress/busy accessibility element overlaps a recent screen change.
pub fn has_busy_element(
    frames: &[RingFrame],
    since: f64,
    now: f64,
    table: Option<&ElementTable>,
) -> bool {
    let (Some(table), Some(newest)) = (table, frames.last()) else {
        return false;
    };
    if table.frame_seq < newest.seq {
        return false;
    }
    let moved: Vec<[i64; 4]> = frames
        .iter()
        .filter(|f| f.changed && f.t > now - 1.0 && f.t > since)
        .filter_map(|f| f.changed_rect)
        .collect();
    if moved.is_empty() {
        return false;
    }
    for el in table.elements.values() {
        if BUSY_ROLES.contains(&el.role.as_str()) {
            let box_rect = [el.x, el.y, el.w, el.h];
            if moved.iter().any(|&r| overlaps(box_rect, r)) {
                return true;
            }
        }
    }
    false
}

/// True if window count changed after `since` and arrived less than `OPEN_S` ago.
pub fn window_opening(frames: &[RingFrame], since: f64, now: f64) -> bool {
    let before = frames.iter().rfind(|f| f.t <= since);
    let newest = frames.last();
    let (Some(b), Some(n)) = (before, newest) else {
        return false;
    };
    if n.t <= since {
        return false;
    }
    match (b.windows, n.windows) {
        (Some(w0), Some(w1)) if w0 != w1 => (now - n.t) < OPEN_S,
        _ => false,
    }
}

/// Decide whether the screen is settled or still animating/loading.
#[derive(Debug, Clone, PartialEq)]
pub enum SettleDecision {
    Settled,
    Changing { until: f64 },
    Loading,
    Opening,
}

pub fn evaluate_settle(
    frames: &[RingFrame],
    since: f64,
    now: f64,
    churn: &[[i64; 4]],
    table: Option<&ElementTable>,
    quiet_s: f64,
) -> SettleDecision {
    let changes = real_changes(frames, since, churn);
    if let Some(last) = changes.last() {
        let still_at = last.t + quiet_s;
        if still_at > now {
            return SettleDecision::Changing { until: still_at };
        }
    }
    if has_busy_element(frames, since, now, table) || has_spinner(frames, since, now) {
        return SettleDecision::Loading;
    }
    if window_opening(frames, since, now) {
        return SettleDecision::Opening;
    }
    SettleDecision::Settled
}

/// Deduplicates, orders, and checks streamed chunks so a retried/reordered reply
/// never runs the same command twice (`src/freefall/brain/stream_guard.py`).
#[derive(Debug, Default)]
pub struct StreamGuard {
    pub text: String,
    pub attempt: u32,
    got: String,
    pending: BTreeMap<usize, String>,
    pub repeats: usize,
    pub reordered: usize,
    pub restarts: usize,
    pub diverged: Option<String>,
}

const MAX_PENDING: usize = 256;

impl StreamGuard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn missing(&self) -> usize {
        self.pending.len()
    }

    /// Feed a plain sequential delta chunk (no offset metadata).
    pub fn feed_plain(&mut self, chunk: &str) -> String {
        if self.diverged.is_some() {
            return String::new();
        }
        self.got.push_str(chunk);
        self.emit()
    }

    /// Feed a positioned chunk `(attempt, byte_offset, text)`.
    pub fn feed_positioned(&mut self, attempt: u32, offset: usize, s: &str) -> String {
        if self.diverged.is_some() {
            return String::new();
        }
        if attempt < self.attempt {
            self.repeats += 1;
            return String::new();
        }
        if attempt > self.attempt {
            self.attempt = attempt;
            self.restarts += 1;
            self.got.clear();
            self.pending.clear();
        }
        let end = offset.saturating_add(s.len());
        let have = self.got.len();
        if end <= have {
            if !self.got.is_char_boundary(offset)
                || !self.got.is_char_boundary(end)
                || &self.got[offset..end] != s
            {
                return self.stop("the same part of the reply arrived with different text");
            }
            self.repeats += 1;
            return String::new();
        }
        if offset > have {
            if let Some(existing) = self.pending.get(&offset) {
                if existing != s {
                    return self.stop("the same part of the reply arrived with different text");
                }
                self.repeats += 1;
                return String::new();
            }
            if self.pending.len() >= MAX_PENDING {
                return self.stop("too many chunks out of order");
            }
            self.pending.insert(offset, s.to_string());
            self.reordered += 1;
            return String::new();
        }
        let overlap = have - offset;
        if !self.got.is_char_boundary(offset)
            || !s.is_char_boundary(overlap)
            || &self.got[offset..] != &s[..overlap]
        {
            return self.stop("the same part of the reply arrived with different text");
        }
        self.got.push_str(&s[overlap..]);
        self.drain();
        self.emit()
    }

    fn drain(&mut self) {
        while let Some((&o, _)) = self.pending.first_key_value() {
            let have = self.got.len();
            if o > have {
                return;
            }
            let s = self.pending.remove(&o).unwrap();
            let end = o + s.len();
            if end <= have {
                if !self.got.is_char_boundary(o)
                    || !self.got.is_char_boundary(end)
                    || &self.got[o..end] != s
                {
                    let _ = self.stop("the same part of the reply arrived with different text");
                    return;
                }
                continue;
            }
            let overlap = have - o;
            if !self.got.is_char_boundary(o)
                || !s.is_char_boundary(overlap)
                || &self.got[o..] != &s[..overlap]
            {
                let _ = self.stop("the same part of the reply arrived with different text");
                return;
            }
            self.got.push_str(&s[overlap..]);
        }
    }

    fn emit(&mut self) -> String {
        if self.diverged.is_some() {
            return String::new();
        }
        let n = self.text.len();
        if self.got.len() <= n {
            if !self.text.is_char_boundary(self.got.len()) || self.text[..self.got.len()] != self.got {
                return self.stop("the model started its reply over with different lines");
            }
            return String::new();
        }
        if !self.got.is_char_boundary(n) || self.got[..n] != self.text {
            return self.stop("the model started its reply over with different lines");
        }
        let new_part = self.got[n..].to_string();
        self.text = self.got.clone();
        new_part
    }

    fn stop(&mut self, why: &str) -> String {
        self.diverged = Some(why.to_string());
        self.pending.clear();
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settle_ignores_caret_and_prior_churn_but_catches_real_ui_change() {
        let frames = vec![
            // Video playing at (10, 10, 200, 120) before action at t=5.0
            RingFrame { seq: 1, t: 1.0, width: 1280, height: 720, changed: true, changed_rect: Some([10, 10, 200, 120]), windows: Some(1) },
            RingFrame { seq: 2, t: 2.0, width: 1280, height: 720, changed: true, changed_rect: Some([12, 12, 196, 116]), windows: Some(1) },
            // Blinking caret after action
            RingFrame { seq: 3, t: 5.1, width: 1280, height: 720, changed: true, changed_rect: Some([400, 200, 2, 18]), windows: Some(1) },
            // Video frame after action
            RingFrame { seq: 4, t: 5.2, width: 1280, height: 720, changed: true, changed_rect: Some([12, 12, 196, 116]), windows: Some(1) },
        ];
        let churn = churn_areas(&frames, 5.0);
        assert_eq!(churn.len(), 1);
        assert!(real_changes(&frames, 5.0, &churn).is_empty());

        // Now real page navigation happens outside churn
        let mut with_real = frames;
        with_real.push(RingFrame {
            seq: 5,
            t: 5.4,
            width: 1280,
            height: 720,
            changed: true,
            changed_rect: Some([300, 100, 700, 500]),
            windows: Some(1),
        });
        assert_eq!(real_changes(&with_real, 5.0, &churn).len(), 1);
        assert_eq!(
            evaluate_settle(&with_real, 5.0, 5.5, &churn, None, QUIET_S),
            SettleDecision::Changing { until: 5.7 }
        );
        assert_eq!(
            evaluate_settle(&with_real, 5.0, 5.8, &churn, None, QUIET_S),
            SettleDecision::Settled
        );
    }

    #[test]
    fn stream_guard_deduplicates_reorders_and_catches_divergence() {
        let mut g = StreamGuard::new();
        assert_eq!(g.feed_positioned(0, 6, "10 20\n"), "");
        assert_eq!(g.reordered, 1);
        assert_eq!(g.feed_positioned(0, 0, "click "), "click 10 20\n");
        assert_eq!(g.feed_positioned(0, 0, "click "), "");
        assert_eq!(g.repeats, 1);
        // Diverging restart is caught
        assert_eq!(g.feed_positioned(1, 0, "scroll "), "");
        assert!(g.diverged.is_some());
    }
}
