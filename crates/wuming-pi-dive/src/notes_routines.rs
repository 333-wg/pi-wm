//! Per-app persistent notes (`app-notes.json`) and portable Saved Routines (`routines.json`).
//!
//! Mirrors Freefall's privacy guarantees:
//! - App Notes: up to 10 apps, 5 notes each, sent ONLY when that app is active/targeted, never disables safety confirmations.
//! - Saved Routines: portable action recipes storing ONLY actionable element role + label (or search word index),
//!   NEVER raw pixel coordinates, NEVER typed secrets or password fields.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::commands::{parse_line, quote, Command, CoordinateSpace, Parsed};
use crate::elements::{is_actionable_role, ElementTable};
use crate::prompt::plain_note;
use crate::protocol::AxElement;
use crate::safety::redact_secrets;

pub const MAX_NOTE_APPS: usize = 10;
pub const MAX_NOTES_PER_APP: usize = 5;
pub const MAX_ROUTINE_STEPS: usize = 40;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AppNotesStore {
    pub enabled: bool,
    pub apps: BTreeMap<String, Vec<String>>,
}

impl AppNotesStore {
    pub fn load(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str::<Self>(&s).ok())
            .unwrap_or_else(|| Self {
                enabled: true,
                apps: BTreeMap::new(),
            })
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).map_err(|e| e.to_string())?;
        }
        let body = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        fs::write(path, body).map_err(|e| e.to_string())
    }

    pub fn add(&mut self, app: &str, note: &str) -> Result<(), String> {
        let app_key = plain_note(app);
        let clean_note = plain_note(note);
        if app_key.is_empty() || clean_note.is_empty() {
            return Err("app name and note cannot be empty".into());
        }
        if !self.apps.contains_key(&app_key) && self.apps.len() >= MAX_NOTE_APPS {
            return Err(format!("maximum of {MAX_NOTE_APPS} apps reached"));
        }
        let entry = self.apps.entry(app_key).or_default();
        if entry.len() >= MAX_NOTES_PER_APP {
            return Err(format!("maximum of {MAX_NOTES_PER_APP} notes per app reached"));
        }
        if !entry.contains(&clean_note) {
            entry.push(clean_note);
        }
        Ok(())
    }

    pub fn remove_app(&mut self, app: &str) -> bool {
        let key = plain_note(app);
        self.apps.remove(&key).is_some()
    }

    pub fn clear(&mut self) {
        self.apps.clear();
    }

    pub fn notes_for(&self, active_app: Option<&str>) -> Vec<String> {
        if !self.enabled {
            return Vec::new();
        }
        let Some(name) = active_app else {
            return Vec::new();
        };
        let lower = name.trim().to_ascii_lowercase();
        for (k, v) in &self.apps {
            if k.to_ascii_lowercase() == lower {
                return v.clone();
            }
        }
        Vec::new()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutineStep {
    /// `press` | `focus` | `type` | `plan`
    pub action: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub role: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    /// 1-based word index in the original request (only for search-field typing; never literal typed secrets).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub word: Option<usize>,
}

impl RoutineStep {
    pub fn plan() -> Self {
        Self {
            action: "plan".into(),
            role: String::new(),
            label: String::new(),
            word: None,
        }
    }

    /// Resolve a saved routine step against the live element table; returns `None` if ambiguous or missing.
    pub fn resolve(&self, table: &ElementTable, request: &str) -> Option<Command> {
        if self.action == "plan" || table.truncated {
            return None;
        }
        let matches: Vec<(u32, &AxElement)> = table
            .elements
            .iter()
            .filter(|(_, el)| {
                el.role == self.role && el.display_name().unwrap_or("") == self.label
            })
            .map(|(&n, el)| (n, el))
            .collect();
        if matches.len() != 1 {
            return None;
        }
        let (n, el) = matches[0];
        if el.enabled == Some(false) || el.dialog.is_some() || el.is_password() {
            return None;
        }
        let line = match self.action.as_str() {
            "press" => format!("press #{n}"),
            "focus" => format!("focus #{n}"),
            "type" => {
                let idx = self.word?;
                let word = request.split_whitespace().nth(idx.checked_sub(1)?)?;
                format!("type #{n} {}", quote(word))
            }
            _ => return None,
        };
        match parse_line(&line, table.width, table.height, CoordinateSpace::Pixels, Some(table), 0)? {
            Parsed::Command(c) => Some(c),
            Parsed::Rejected(_) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedRoutine {
    pub name: String,
    pub request: String,
    pub target: String,
    pub steps: Vec<RoutineStep>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Default)]
pub struct RoutineRecorder {
    pub request: String,
    pub target: String,
    pub steps: Vec<RoutineStep>,
    pub eligible: bool,
}

impl RoutineRecorder {
    pub fn start(request: impl Into<String>, target: impl Into<String>) -> Self {
        let req = request.into();
        let tgt = target.into();
        let eligible = !req.trim().is_empty()
            && !tgt.trim().is_empty()
            && redact_secrets(&req) == req
            && !req.to_ascii_lowercase().contains("password");
        Self {
            request: req,
            target: tgt,
            steps: Vec::new(),
            eligible,
        }
    }

    pub fn acknowledge(&mut self, cmd: &Command, hit: Option<&AxElement>) {
        if !self.eligible || !cmd.is_mutating() {
            return;
        }
        if self.steps.len() >= MAX_ROUTINE_STEPS || cmd.verb == "type" {
            self.eligible = false;
            return;
        }
        let Some(el) = hit else {
            self.steps.push(RoutineStep::plan());
            return;
        };
        if el.is_password() || el.dialog.is_some() || !is_actionable_role(&el.role) {
            self.steps.push(RoutineStep::plan());
            return;
        }
        let Some(label) = el.display_name() else {
            self.steps.push(RoutineStep::plan());
            return;
        };
        if redact_secrets(label) != label {
            self.eligible = false;
            return;
        }
        match cmd.verb.as_str() {
            "el_press" | "click" => self.steps.push(RoutineStep {
                action: "press".into(),
                role: el.role.clone(),
                label: label.to_string(),
                word: None,
            }),
            "el_focus" => self.steps.push(RoutineStep {
                action: "focus".into(),
                role: el.role.clone(),
                label: label.to_string(),
                word: None,
            }),
            "el_type" => {
                let is_search = el.role == "AXSearchField"
                    || label.to_ascii_lowercase().contains("search")
                    || label.contains("搜索");
                let text = cmd.str_arg("text").unwrap_or("");
                if !is_search {
                    self.eligible = false;
                    return;
                }
                let word_idx = self
                    .request
                    .split_whitespace()
                    .position(|w| w == text)
                    .map(|i| i + 1);
                if let Some(idx) = word_idx {
                    self.steps.push(RoutineStep {
                        action: "type".into(),
                        role: el.role.clone(),
                        label: label.to_string(),
                        word: Some(idx),
                    });
                } else {
                    self.eligible = false;
                }
            }
            _ => self.steps.push(RoutineStep::plan()),
        }
    }

    pub fn finish(&self, status: &str, name: &str) -> Option<SavedRoutine> {
        if status != "done" || !self.eligible || self.steps.is_empty() {
            return None;
        }
        Some(SavedRoutine {
            name: plain_note(name),
            request: self.request.clone(),
            target: self.target.clone(),
            steps: self.steps.clone(),
            created_at: chrono::Utc::now().timestamp_millis(),
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RoutinesStore {
    pub routines: BTreeMap<String, SavedRoutine>,
}

impl RoutinesStore {
    pub fn load(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str::<Self>(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).map_err(|e| e.to_string())?;
        }
        let body = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        fs::write(path, body).map_err(|e| e.to_string())
    }

    pub fn upsert(&mut self, routine: SavedRoutine) {
        self.routines.insert(routine.name.to_ascii_lowercase(), routine);
    }

    pub fn get(&self, name: &str) -> Option<&SavedRoutine> {
        self.routines.get(&name.trim().to_ascii_lowercase())
    }

    pub fn remove(&mut self, name: &str) -> bool {
        self.routines.remove(&name.trim().to_ascii_lowercase()).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_and_resolves_safe_routine() {
        let mut rec = RoutineRecorder::start("Find Jev in Directory", "Directory");
        let search_el = AxElement {
            n: Some(1),
            role: "field".into(),
            title: Some("Search".into()),
            x: 10,
            y: 10,
            w: 100,
            h: 30,
            ..Default::default()
        };
        let btn_el = AxElement {
            n: Some(2),
            role: "button".into(),
            title: Some("Go".into()),
            x: 120,
            y: 10,
            w: 40,
            h: 30,
            ..Default::default()
        };
        let table = ElementTable::from_elements("t", 1, 800, 600, vec![search_el.clone(), btn_el.clone()], false);
        let c1 = match parse_line("type #1 \"Jev\"", 800, 600, CoordinateSpace::Pixels, Some(&table), 0).unwrap() {
            Parsed::Command(c) => c,
            _ => panic!(),
        };
        let c2 = match parse_line("press #2", 800, 600, CoordinateSpace::Pixels, Some(&table), 1).unwrap() {
            Parsed::Command(c) => c,
            _ => panic!(),
        };
        rec.acknowledge(&c1, Some(&search_el));
        rec.acknowledge(&c2, Some(&btn_el));
        let routine = rec.finish("done", "find-jev").unwrap();
        assert_eq!(routine.steps.len(), 2);
        let replayed = routine.steps[0].resolve(&table, "Find Alice in Directory").unwrap();
        assert_eq!(replayed.str_arg("text"), Some("Alice"));
    }
}
