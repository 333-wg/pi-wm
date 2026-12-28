//! Screen overlay drawing primitives for Guide mode and live visual annotations.
//!
//! Mirrors Freefall's `draw` system: boxes/highlights, circles, ellipses, curved arrows,
//! numbered step badges, labels, glass cards, straight lines, freehand strokes, pen/marker paths,
//! answer cards, companion pointer flight (`point`), `@id` replacement, `erase`, and `clear`.

use serde::{Deserialize, Serialize};

pub const MAX_STROKES_PER_TURN: usize = 24;
pub const MAX_STROKE_POINTS: usize = 200;

pub const DRAW_VERBS: &[&str] = &[
    "box",
    "highlight",
    "circle",
    "ellipse",
    "arrow",
    "step",
    "label",
    "card",
    "line",
    "stroke",
    "pen",
    "marker",
    "erase",
    "clear",
    "answer",
    "point_at",
];

pub fn is_draw_verb(v: &str) -> bool {
    DRAW_VERBS.contains(&v)
}

pub fn alias(v: &str) -> &str {
    match v {
        "rect" | "rectangle" | "outline" => "box",
        "oval" => "ellipse",
        "badge" => "step",
        "tag" | "text" => "label",
        "freehand" | "path" => "stroke",
        "highlighter" => "marker",
        "remove" => "erase",
        other => other,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DrawStyle {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default = "default_color")]
    pub color: String,
    #[serde(default = "default_width")]
    pub width: f32,
    #[serde(default)]
    pub keep: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<String>,
}

fn default_color() -> String {
    "#ff6b2b".into()
}

fn default_width() -> f32 {
    3.0
}

impl Default for DrawStyle {
    fn default() -> Self {
        Self {
            id: None,
            color: default_color(),
            width: default_width(),
            keep: false,
            speed: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DrawShape {
    Box {
        x: i64,
        y: i64,
        w: i64,
        h: i64,
        label: Option<String>,
        style: DrawStyle,
    },
    Circle {
        x: i64,
        y: i64,
        r: i64,
        label: Option<String>,
        style: DrawStyle,
    },
    Ellipse {
        x: i64,
        y: i64,
        w: i64,
        h: i64,
        label: Option<String>,
        style: DrawStyle,
    },
    Arrow {
        x1: i64,
        y1: i64,
        x2: i64,
        y2: i64,
        label: Option<String>,
        style: DrawStyle,
    },
    Step {
        number: i64,
        x: i64,
        y: i64,
        label: Option<String>,
        style: DrawStyle,
    },
    Label {
        x: i64,
        y: i64,
        text: String,
        style: DrawStyle,
    },
    Card {
        x: i64,
        y: i64,
        text: String,
        style: DrawStyle,
    },
    Line {
        x1: i64,
        y1: i64,
        x2: i64,
        y2: i64,
        style: DrawStyle,
    },
    Stroke {
        points: Vec<[i64; 2]>,
        marker: bool,
        style: DrawStyle,
    },
    Point {
        x: i64,
        y: i64,
        label: Option<String>,
        style: DrawStyle,
    },
    Answer {
        text: String,
        x: Option<i64>,
        y: Option<i64>,
        style: DrawStyle,
    },
    Erase {
        id: String,
    },
    Clear,
}

impl DrawShape {
    pub fn id(&self) -> Option<&str> {
        match self {
            DrawShape::Box { style, .. }
            | DrawShape::Circle { style, .. }
            | DrawShape::Ellipse { style, .. }
            | DrawShape::Arrow { style, .. }
            | DrawShape::Step { style, .. }
            | DrawShape::Label { style, .. }
            | DrawShape::Card { style, .. }
            | DrawShape::Line { style, .. }
            | DrawShape::Stroke { style, .. }
            | DrawShape::Point { style, .. }
            | DrawShape::Answer { style, .. } => style.id.as_deref(),
            DrawShape::Erase { id } => Some(id.as_str()),
            DrawShape::Clear => None,
        }
    }
}

/// Normalize named colors or `#RRGGBB` into `#RRGGBB`.
pub fn parse_color(raw: &str) -> Option<String> {
    let s = raw.trim().to_ascii_lowercase();
    let hex = match s.as_str() {
        "orange" | "accent" => "#ff6b2b",
        "red" | "danger" => "#ef4444",
        "green" | "ok" => "#10b981",
        "blue" | "info" => "#3b82f6",
        "yellow" | "amber" | "warn" => "#f59e0b",
        "purple" | "violet" => "#8b5cf6",
        "pink" => "#ec4899",
        "cyan" | "teal" => "#06b6d4",
        "white" => "#ffffff",
        "black" => "#111827",
        _ => {
            if s.len() == 7 && s.starts_with('#') && s[1..].bytes().all(|b| b.is_ascii_hexdigit()) {
                return Some(s);
            }
            return None;
        }
    };
    Some(hex.to_string())
}

/// Parse trailing style options (`@id`, `color=...`, `width=N`, `keep`, `speed=slow|fast`).
pub fn parse_style_tokens(tokens: &[&str]) -> (DrawStyle, Vec<String>) {
    let mut style = DrawStyle::default();
    let mut rest = Vec::new();
    for &tok in tokens {
        if let Some(id) = tok.strip_prefix('@') {
            if !id.is_empty() && id.len() <= 40 {
                style.id = Some(id.to_string());
                continue;
            }
        }
        if tok.eq_ignore_ascii_case("keep") {
            style.keep = true;
            continue;
        }
        if let Some(c) = tok.strip_prefix("color=") {
            if let Some(hex) = parse_color(c) {
                style.color = hex;
                continue;
            }
        }
        if let Some(w) = tok.strip_prefix("width=") {
            if let Ok(val) = w.parse::<f32>() {
                style.width = val.clamp(1.0, 24.0);
                continue;
            }
        }
        if let Some(sp) = tok.strip_prefix("speed=") {
            if matches!(sp, "slow" | "fast" | "normal") {
                style.speed = Some(sp.to_string());
                continue;
            }
        }
        rest.push(tok.to_string());
    }
    (style, rest)
}

/// Clip a rectangle to frame bounds `[0, width] x [0, height]`.
pub fn clip_rect(x: i64, y: i64, w: i64, h: i64, frame_w: i64, frame_h: i64) -> Option<(i64, i64, i64, i64)> {
    if frame_w <= 0 || frame_h <= 0 {
        return None;
    }
    let x1 = x.clamp(0, frame_w);
    let y1 = y.clamp(0, frame_h);
    let x2 = (x + w).clamp(0, frame_w);
    let y2 = (y + h).clamp(0, frame_h);
    let cw = x2 - x1;
    let ch = y2 - y1;
    if cw <= 0 || ch <= 0 {
        None
    } else {
        Some((x1, y1, cw, ch))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_style_options_and_clips_rects() {
        let (st, rest) = parse_style_tokens(&["@btn1", "color=green", "width=5", "keep", "extra"]);
        assert_eq!(st.id.as_deref(), Some("btn1"));
        assert_eq!(st.color, "#10b981");
        assert_eq!(st.width, 5.0);
        assert!(st.keep);
        assert_eq!(rest, vec!["extra"]);

        assert_eq!(clip_rect(-10, 5, 50, 40, 100, 100), Some((0, 5, 40, 40)));
        assert_eq!(clip_rect(200, 200, 10, 10, 100, 100), None);
    }
}
