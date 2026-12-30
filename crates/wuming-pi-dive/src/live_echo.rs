//! Transcript echo suppressor for full-duplex Live mode — 1:1 Rust port of Freefall's `live/echo.py`.
//!
//! Prevents speaker-to-microphone feedback (Freefall's own voice coming back into ASR as fake
//! user speech) from triggering phantom actions or watchdog dispatches, while NEVER dropping
//! spoken stop words (`stop`, `停`, `停下`, `取消`).

use std::collections::VecDeque;

const ECHO_WINDOW_S: f64 = 10.0;
const ECHO_MIN_WORDS: usize = 6;
const ECHO_FLOOR_WORDS: usize = 4;
const TAIL_FLOOR_WORDS: usize = 2;
const ECHO_COVER: f64 = 0.80;
const ECHO_KEEP: usize = 8;
const ECHO_MAX_WORDS: usize = 400;

const ANSWERS: &[&str] = &[
    "yes", "yeah", "yep", "ok", "okay", "sure", "please", "no", "nope", "oui", "si", "sí", "ja",
    "好", "好的", "是", "是的", "对", "确认", "不", "不要", "不用", "取消",
];

fn is_cjk(c: char) -> bool {
    matches!(
        c,
        '\u{3040}'..='\u{30ff}'
            | '\u{3400}'..='\u{4dbf}'
            | '\u{4e00}'..='\u{9fff}'
            | '\u{f900}'..='\u{faff}'
    )
}

/// Tokenize text into lowercase English/alphanumeric words and individual CJK characters.
pub fn tokenize(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if is_cjk(ch) {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            out.push(ch.to_string());
        } else if ch.is_alphanumeric() || ch == '\'' {
            for lc in ch.to_lowercase() {
                cur.push(lc);
            }
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
        if out.len() >= ECHO_MAX_WORDS {
            break;
        }
    }
    if !cur.is_empty() && out.len() < ECHO_MAX_WORDS {
        out.push(cur);
    }
    out
}

pub fn word_count(text: &str) -> usize {
    tokenize(text).len()
}

fn stem(w: &str) -> String {
    match w {
        "i" | "you" | "we" | "me" | "us" | "我" | "你" | "您" => return "_p".into(),
        "my" | "your" | "our" => return "_pp".into(),
        _ => {}
    }
    let w = w.strip_suffix("'s").unwrap_or(w);
    if !w.is_ascii() || w.len() <= 3 {
        return w.to_string();
    }
    let mut s = w.to_string();
    for (suf, keep) in [("ies", "y"), ("ied", "y"), ("ing", ""), ("ed", ""), ("s", "")] {
        if s.ends_with(suf) && s.len() - suf.len() >= 3 && !s.ends_with("ss") {
            s.truncate(s.len() - suf.len());
            s.push_str(keep);
            break;
        }
    }
    let bytes = s.as_bytes();
    if bytes.len() >= 2 && bytes[bytes.len() - 1] == bytes[bytes.len() - 2] {
        let c = bytes[bytes.len() - 1] as char;
        if !"aeiou".contains(c) {
            s.pop();
        }
    }
    if s.len() > 3 && s.ends_with('e') {
        s.pop();
    }
    s
}

/// Longest common subsequence indices inside `b` (`said`).
fn common_indices(a: &[String], b: &[String]) -> Vec<usize> {
    let m = a.len();
    let n = b.len();
    if m == 0 || n == 0 {
        return Vec::new();
    }
    let mut dp = vec![vec![0u16; n + 1]; m + 1];
    for i in 1..=m {
        for j in 1..=n {
            dp[i][j] = if a[i - 1] == b[j - 1] {
                dp[i - 1][j - 1] + 1
            } else {
                dp[i - 1][j].max(dp[i][j - 1])
            };
        }
    }
    let mut hits = Vec::new();
    let (mut i, mut j) = (m, n);
    while i > 0 && j > 0 {
        if a[i - 1] == b[j - 1] {
            hits.push(j - 1);
            i -= 1;
            j -= 1;
        } else if dp[i - 1][j] >= dp[i][j - 1] {
            i -= 1;
        } else {
            j -= 1;
        }
    }
    hits.reverse();
    hits
}

#[derive(Debug, Clone)]
struct Said {
    played: bool,
    stems: Vec<String>,
    sentences: Vec<(usize, usize, bool)>, // (start, end, is_question)
    heard_to: Option<usize>,
}

impl Said {
    fn new(text: &str, played: bool) -> Self {
        let mut stems = Vec::new();
        let mut sentences = Vec::new();
        let mut start = 0usize;
        for (idx, ch) in text.char_indices() {
            let is_end = matches!(ch, '.' | '?' | '!' | '。' | '？' | '！');
            if is_end {
                let seg = &text[start..idx + ch.len_utf8()];
                let seg_stems: Vec<String> = tokenize(seg).into_iter().map(|w| stem(&w)).collect();
                if !seg_stems.is_empty() {
                    let s0 = stems.len();
                    let take = (ECHO_MAX_WORDS.saturating_sub(s0)).min(seg_stems.len());
                    stems.extend(seg_stems.into_iter().take(take));
                    let asks = seg.trim_end().ends_with(['?', '？']);
                    sentences.push((s0, stems.len(), asks));
                }
                start = idx + ch.len_utf8();
            }
        }
        if start < text.len() && stems.len() < ECHO_MAX_WORDS {
            let seg = &text[start..];
            let seg_stems: Vec<String> = tokenize(seg).into_iter().map(|w| stem(&w)).collect();
            if !seg_stems.is_empty() {
                let s0 = stems.len();
                let take = (ECHO_MAX_WORDS.saturating_sub(s0)).min(seg_stems.len());
                stems.extend(seg_stems.into_iter().take(take));
                let asks = seg.trim_end().ends_with(['?', '？']);
                sentences.push((s0, stems.len(), asks));
            }
        }
        Self {
            played,
            stems,
            sentences,
            heard_to: None,
        }
    }

    fn sentence_of(&self, i: usize) -> Option<(usize, usize, bool)> {
        self.sentences.iter().copied().find(|&(a, b, _)| i >= a && i < b)
    }

    fn leads(&self, hits: &[usize]) -> bool {
        hits.iter().any(|&h| {
            self.sentence_of(h)
                .is_some_and(|(s0, _, _)| hits.contains(&s0) || hits.contains(&(s0 + 1)))
        })
    }

    fn hear(&mut self, hits: &[usize]) -> Option<&'static str> {
        let ans = self.answered(hits);
        if !hits.is_empty() && self.leads(hits) {
            self.heard_to = hits.last().copied();
        }
        ans
    }

    fn answered(&self, hits: &[usize]) -> Option<&'static str> {
        if hits.is_empty() || !self.sentences.iter().any(|&(_, _, asks)| asks) {
            return None;
        }
        if self.leads(hits) {
            return None;
        }
        if let Some(ht) = self.heard_to {
            if hits[0] > ht {
                return None;
            }
        }
        if hits.iter().all(|&h| self.sentence_of(h).is_some_and(|(_, _, a)| a)) {
            return Some("tail");
        }
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EchoVerdict {
    User,
    Echo,
    Tail,
}

/// Drops user transcripts that match the assistant's own recent spoken/shown replies.
#[derive(Debug, Clone)]
pub struct TranscriptEcho {
    window_s: f64,
    recent: VecDeque<(f64, Said)>,
}

impl Default for TranscriptEcho {
    fn default() -> Self {
        Self::new(ECHO_WINDOW_S)
    }
}

impl TranscriptEcho {
    pub fn new(window_s: f64) -> Self {
        Self {
            window_s,
            recent: VecDeque::new(),
        }
    }

    pub fn clear(&mut self) {
        self.recent.clear();
    }

    pub fn note(&mut self, text: &str, now_s: f64, played: bool) {
        let said = Said::new(text, played);
        if said.stems.len() >= ECHO_FLOOR_WORDS {
            self.recent.push_back((now_s, said));
            while self.recent.len() > ECHO_KEEP {
                self.recent.pop_front();
            }
        }
    }

    pub fn verdict(&mut self, text: &str, now_s: f64) -> EchoVerdict {
        while let Some(&(t, _)) = self.recent.front() {
            if now_s - t > self.window_s {
                self.recent.pop_front();
            } else {
                break;
            }
        }
        if crate::audio::is_spoken_stop(text) || crate::sayhand_phrases::is_stop(text) {
            return EchoVerdict::User;
        }
        let words = tokenize(text);
        if words.is_empty() {
            return EchoVerdict::User;
        }
        let heard: Vec<String> = words.iter().map(|w| stem(w)).collect();
        let mut verdict = EchoVerdict::User;
        for (_, reply) in &mut self.recent {
            if reply.stems.is_empty() {
                continue;
            }
            if ANSWERS.contains(&words[0].as_str()) && reply.stems[0] != stem(&words[0]) {
                continue;
            }
            let need = ECHO_FLOOR_WORDS.max(ECHO_MIN_WORDS.min(reply.stems.len()));
            let hits = common_indices(&heard, &reply.stems);
            let answer = reply.hear(&hits);
            if (hits.len() as f64) < ECHO_COVER * (heard.len() as f64) {
                continue;
            }
            if answer.is_none() && words.len() >= ECHO_FLOOR_WORDS && hits.len() >= need {
                verdict = EchoVerdict::Echo;
            } else if answer == Some("tail")
                && reply.played
                && verdict == EchoVerdict::User
                && (words.len() >= ECHO_FLOOR_WORDS
                    || (words.len() >= TAIL_FLOOR_WORDS && words.len() == hits.len()))
            {
                verdict = EchoVerdict::Tail;
            }
        }
        verdict
    }

    pub fn is_echo(&mut self, text: &str, now_s: f64) -> bool {
        self.verdict(text, now_s) == EchoVerdict::Echo
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suppresses_english_and_chinese_echoes_but_never_stop_words() {
        let mut echo = TranscriptEcho::default();
        echo.note("窗户已经帮您关闭了，请问还有什么需要？", 10.0, true);
        assert_eq!(echo.verdict("窗户已经帮您关闭了", 12.0), EchoVerdict::Echo);
        assert_eq!(echo.verdict("帮我打开浏览器", 12.5), EchoVerdict::User);
        assert_eq!(echo.verdict("停下", 13.0), EchoVerdict::User);

        echo.note("Should I delete the old invoices?", 20.0, true);
        assert_eq!(echo.verdict("Should I delete the old invoices", 21.0), EchoVerdict::Echo);
        assert_eq!(echo.verdict("Yes, delete the old invoices", 21.5), EchoVerdict::User);
        assert_eq!(echo.verdict("delete old invoices", 22.0), EchoVerdict::Tail);
    }
}
