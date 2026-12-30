//! Stuck-run recovery engine & dead-line blocker — 1:1 Rust port of Freefall's `brain/recover.py`.
//!
//! Notices turns that make no progress, detects repeated refusals and A-B-A-B oscillations,
//! blocks actions that repeatedly changed nothing (`dead` set) until progress resumes, and
//! explains to the planner WHY its actions failed with concrete alternative strategies.

use std::collections::{BTreeMap, BTreeSet};

pub const NO_PROGRESS_TURNS: usize = 2;
pub const REPEAT_TURNS: usize = 3;
pub const SKIPPED_TURNS_LIMIT: usize = 2;
pub const STUCK_MSG: &str = "lines that changed nothing were written again after they were skipped";

const SILENT_KEYS: &[&str] = &["press cmd+s", "press cmd+c", "press ctrl+s", "press ctrl+c", "press control+s", "press control+c"];
const NEVER_SKIPPED: &[&str] = &["type", "el_type"];
const POINTER_VERBS: &[&str] = &["click", "double", "drag", "scroll", "el_press", "el_named"];

/// Canonical key per action so `press shift+ctrl+o` and `press ctrl+shift+o` match identically.
pub fn line_key(verb: &str, as_written: &str, keys: Option<&[String]>) -> String {
    if verb == "press" {
        if let Some(ks) = keys {
            if !ks.is_empty() {
                let mut mods: Vec<String> = ks[..ks.len() - 1]
                    .iter()
                    .map(|k| k.to_ascii_lowercase())
                    .collect();
                mods.sort();
                let last = ks[ks.len() - 1].to_ascii_lowercase();
                mods.push(last);
                return format!("press {}", mods.join("+"));
            }
        }
    }
    as_written.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[derive(Debug, Clone, Default)]
pub struct TurnOutcome {
    pub acts: Vec<String>,
    pub verbs: Vec<String>,
    pub changed: bool,
    pub not_run: BTreeSet<String>,
    pub refused: BTreeMap<String, String>,
    pub skipped_here: usize,
    pub front: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct RecoverVerdict {
    pub feedback: Vec<String>,
    pub stuck: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Recover {
    pub background: bool,
    pub history: Vec<TurnOutcome>,
    pub dead: BTreeSet<String>,
    np_streak: usize,
    skipped_turns: usize,
    told_at: isize,
}

impl Recover {
    pub fn new(background: bool) -> Self {
        Self {
            background,
            history: Vec::new(),
            dead: BTreeSet::new(),
            np_streak: 0,
            skipped_turns: 0,
            told_at: -10,
        }
    }

    fn counted(&self, o: &TurnOutcome) -> Vec<String> {
        let mut out = Vec::new();
        for (key, verb) in o.acts.iter().zip(o.verbs.iter()) {
            if o.not_run.contains(key) {
                continue;
            }
            if SILENT_KEYS.contains(&key.to_ascii_lowercase().as_str())
                || NEVER_SKIPPED.contains(&verb.as_str())
            {
                continue;
            }
            if self.background && !POINTER_VERBS.contains(&verb.as_str()) {
                continue;
            }
            out.push(key.clone());
        }
        out
    }

    fn maybe_progress(&self, o: &TurnOutcome) -> bool {
        let ran_count = o.acts.iter().filter(|k| !o.not_run.contains(*k)).count();
        self.counted(o).len() < ran_count
    }

    fn no_progress(&self, o: &TurnOutcome) -> bool {
        let acts = self.counted(o);
        if (acts.is_empty() && o.refused.is_empty()) || self.maybe_progress(o) {
            return false;
        }
        !o.changed
    }

    /// True if this action line already produced no progress in recent turns and should be skipped.
    pub fn blocks(&self, verb: &str, key: &str) -> bool {
        !NEVER_SKIPPED.contains(&verb) && self.dead.contains(key)
    }

    pub fn end_turn(&mut self, o: TurnOutcome) -> RecoverVerdict {
        self.history.push(o);
        let n = self.history.len() as isize;
        let mut fb = Vec::new();
        let last = self.history.last().unwrap().clone();
        let acts = self.counted(&last);

        if !acts.is_empty() && last.skipped_here >= acts.len() {
            self.skipped_turns += 1;
            if self.skipped_turns >= SKIPPED_TURNS_LIMIT {
                return RecoverVerdict {
                    feedback: Vec::new(),
                    stuck: Some(STUCK_MSG.to_string()),
                };
            }
        } else {
            self.skipped_turns = 0;
        }

        if last.skipped_here > 0 {
            let mut skipped = Vec::new();
            for k in &last.acts {
                if self.dead.contains(k) && !skipped.contains(k) {
                    skipped.push(k.clone());
                }
            }
            if !skipped.is_empty() {
                fb.push(format!(
                    "Not run: {}. These changed nothing in your last turns, so Pi-Dive did not run them again. Write a different action.",
                    skipped.join("; ")
                ));
            }
        }

        if self.no_progress(&last) {
            self.np_streak += 1;
        } else {
            self.np_streak = 0;
            if last.changed || self.maybe_progress(&last) {
                self.dead.clear();
            }
        }

        let why = if self.np_streak >= NO_PROGRESS_TURNS {
            Some("np")
        } else if self.refused_twice() {
            Some("refused")
        } else if self.repeats_no_progress() {
            Some("repeat_np")
        } else if self.same_actions() {
            Some("repeat")
        } else {
            None
        };

        let Some(why) = why else {
            return RecoverVerdict {
                feedback: fb,
                stuck: None,
            };
        };

        let failed = self.recent_acts();
        if why != "repeat" {
            let start = self.history.len().saturating_sub(NO_PROGRESS_TURNS);
            let to_block: Vec<String> = self.history[start..]
                .iter()
                .filter(|t| self.no_progress(t))
                .flat_map(|t| self.counted(t))
                .collect();
            self.dead.extend(to_block);
        }

        if n - self.told_at > 1 {
            self.told_at = n;
            fb.push(why_text(
                &failed,
                &self.recent_refused(),
                last.front.as_deref(),
            ));
        }

        RecoverVerdict {
            feedback: fb,
            stuck: None,
        }
    }

    fn recent_acts(&self) -> Vec<String> {
        let mut out = Vec::new();
        let start = self.history.len().saturating_sub(NO_PROGRESS_TURNS);
        for t in &self.history[start..] {
            for k in self.counted(t).into_iter().chain(t.refused.keys().cloned()) {
                if !out.contains(&k) {
                    out.push(k);
                }
            }
        }
        out
    }

    fn recent_refused(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        let start = self.history.len().saturating_sub(NO_PROGRESS_TURNS);
        for t in &self.history[start..] {
            for (k, v) in &t.refused {
                out.insert(k.clone(), v.clone());
            }
        }
        out
    }

    fn refused_twice(&self) -> bool {
        if self.history.len() < 2 {
            return false;
        }
        let a = &self.history[self.history.len() - 1];
        let b = &self.history[self.history.len() - 2];
        a.refused.keys().any(|k| b.refused.contains_key(k))
    }

    fn same_actions(&self) -> bool {
        let start = self.history.len().saturating_sub(4);
        let h: Vec<Vec<String>> = self.history[start..]
            .iter()
            .map(|t| self.counted(t))
            .collect();
        if h.len() >= REPEAT_TURNS {
            let last = h.last().unwrap();
            if !last.is_empty() && h[h.len() - REPEAT_TURNS..].iter().all(|x| x == last) {
                return true;
            }
        }
        h.len() == 4 && !h[0].is_empty() && !h[1].is_empty() && h[0] != h[1] && h[0] == h[2] && h[1] == h[3]
    }

    fn repeats_no_progress(&self) -> bool {
        if self.history.len() < 2 {
            return false;
        }
        let core = |t: &TurnOutcome| -> Vec<String> {
            self.counted(t)
                .into_iter()
                .filter(|k| !k.starts_with("open "))
                .collect()
        };
        let last = core(self.history.last().unwrap());
        if last.is_empty() {
            return false;
        }
        let start = self.history.len().saturating_sub(4);
        let end = self.history.len() - 1;
        self.history[start..end]
            .iter()
            .any(|t| self.no_progress(t) && core(t) == last)
    }
}

/// Diagnostic explanation sent to the planner when stuck (Freefall `recover.why_text` parity).
pub fn why_text(
    failed: &[String],
    refused: &BTreeMap<String, String>,
    front: Option<&str>,
) -> String {
    let front_clean: Option<String> = front.and_then(|f| {
        let s: String = f.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(60).collect();
        (!s.is_empty()).then_some(s)
    });
    let shown = if failed.is_empty() {
        "the same actions".to_string()
    } else {
        failed.iter().take(4).cloned().collect::<Vec<_>>().join("; ")
    };
    let keys: Vec<&String> = failed
        .iter()
        .filter(|k| k.starts_with("press ") && !k.starts_with("press #") && !k.starts_with("press \""))
        .collect();
    let opens: Vec<&String> = failed.iter().filter(|k| k.starts_with("open ")).collect();
    let clicks: Vec<&String> = failed
        .iter()
        .filter(|k| {
            matches!(
                k.split_whitespace().next().unwrap_or(""),
                "click" | "double" | "drag" | "scroll"
            )
        })
        .collect();

    let mut reasons = Vec::new();
    if !keys.is_empty() {
        let who = front_clean.as_deref().unwrap_or("the app");
        reasons.push(format!(
            "a shortcut does nothing when {who} has no window open, when the wrong field or window has focus, or when it does not apply here"
        ));
    }
    if !opens.is_empty() {
        let open_list: String = opens.iter().take(2).map(|s| s.as_str()).collect::<Vec<_>>().join("; ");
        let tail = match front_clean.as_deref() {
            Some(f) => format!("{f} is still in front"),
            None => "nothing changed".into(),
        };
        reasons.push(format!("{open_list} ran but {tail}"));
    }
    if !clicks.is_empty() {
        reasons.push("the click hit nothing that reacts there".into());
    }
    for (line, reason) in refused.iter().take(3) {
        reasons.push(format!("{line} was refused ({reason}) and will be refused again"));
    }
    if reasons.is_empty() {
        reasons.push("the action had no effect here".into());
    }

    format!(
        "No progress: your last turns ran {shown} and nothing changed on screen or in the element table. Likely why: {}. Fix that first (open a window, focus the right field, switch to the tab or window that has it, pick an enabled control) or take another way to the goal, such as the menu bar or keyboard shortcut. Prefer press #N or press \"Name\" from the element table over blind coordinate clicks. Never use Send, Delete, Buy or Pay as a way around: do only what the task asked.",
        reasons.join("; ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_dead_lines_after_two_no_progress_turns_and_clears_on_progress() {
        let mut rec = Recover::new(false);
        let k = line_key("press", "press alt+left", Some(&["option".into(), "left".into()]));
        let o = TurnOutcome {
            acts: vec![k.clone()],
            verbs: vec!["press".into()],
            changed: false,
            front: Some("Chrome".into()),
            ..Default::default()
        };
        let v1 = rec.end_turn(o.clone());
        assert!(v1.feedback.is_empty());
        assert!(!rec.blocks("press", &k));

        let v2 = rec.end_turn(o);
        assert!(!v2.feedback.is_empty());
        assert!(v2.feedback[0].contains("No progress"));
        assert!(rec.blocks("press", &k));
        assert!(!rec.blocks("type", &k)); // typing is never skipped

        // Progress clears dead lines
        let v3 = rec.end_turn(TurnOutcome {
            acts: vec!["click 200 200".into()],
            verbs: vec!["click".into()],
            changed: true,
            ..Default::default()
        });
        assert!(v3.stuck.is_none());
        assert!(!rec.blocks("press", &k));
    }

    #[test]
    fn detects_ab_ab_oscillation_loop() {
        let mut rec = Recover::new(false);
        let mk = |cmd: &str| TurnOutcome {
            acts: vec![cmd.into()],
            verbs: vec!["click".into()],
            changed: true,
            ..Default::default()
        };
        assert!(rec.end_turn(mk("click 10 10")).feedback.is_empty());
        assert!(rec.end_turn(mk("click 20 20")).feedback.is_empty());
        assert!(rec.end_turn(mk("click 10 10")).feedback.is_empty());
        let v4 = rec.end_turn(mk("click 20 20"));
        assert!(!v4.feedback.is_empty());
    }
}
