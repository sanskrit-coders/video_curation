//! SRT subtitle parsing, validation, cue splitting/wrapping, and multi-chunk merging.

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::OnceLock;

use crate::error::{Result, VideoCurationError};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SrtCue {
    pub index: usize,
    pub start_secs: f64,
    pub end_secs: f64,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubtitleChunkItem {
    #[serde(alias = "start")]
    pub start_sec: f64,
    #[serde(alias = "end")]
    pub end_sec: f64,
    #[serde(default)]
    pub speaker: String,
    #[serde(default)]
    pub transcript: String,
    #[serde(default, alias = "text")]
    pub english: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubtitleChunk {
    pub name: String,
    pub offset: f64,
    pub end: f64,
    pub items: Vec<SubtitleChunkItem>,
}

pub fn format_srt_timestamp(secs: f64) -> String {
    let clamped = if secs.is_finite() && secs > 0.0 { secs } else { 0.0 };
    let mut ms_total = (clamped * 1000.0).round() as u64;
    let h = ms_total / 3_600_000;
    ms_total %= 3_600_000;
    let m = ms_total / 60_000;
    ms_total %= 60_000;
    let s = ms_total / 1_000;
    let ms = ms_total % 1_000;
    format!("{h:02}:{m:02}:{s:02},{ms:03}")
}

pub fn parse_srt_timestamp(ts: &str) -> Result<f64> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"^\s*(\d{2}):(\d{2}):(\d{2})[,.](\d{3})\s*$").unwrap()
    });
    let caps = re.captures(ts).ok_or_else(|| {
        VideoCurationError::InvalidInput(format!("Invalid SRT timestamp: {ts:?}"))
    })?;
    let h: f64 = caps[1].parse().map_err(|_| VideoCurationError::InvalidInput(ts.into()))?;
    let m: f64 = caps[2].parse().map_err(|_| VideoCurationError::InvalidInput(ts.into()))?;
    let s: f64 = caps[3].parse().map_err(|_| VideoCurationError::InvalidInput(ts.into()))?;
    let ms: f64 = caps[4].parse().map_err(|_| VideoCurationError::InvalidInput(ts.into()))?;
    Ok(h * 3600.0 + m * 60.0 + s + ms / 1000.0)
}

pub fn split_long_cue(
    start: f64,
    end: f64,
    text: &str,
    max_chars: usize,
    max_dur_secs: f64,
) -> Vec<(f64, f64, String)> {
    let clean = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.is_empty() {
        return Vec::new();
    }
    if clean.chars().count() <= max_chars && (end - start) <= max_dur_secs {
        return vec![(start, end, clean)];
    }
    if (end - start) > max_dur_secs && clean.starts_with('(') && clean.ends_with(')') {
        return vec![(start, end, clean)];
    }

    static SENT_RE: OnceLock<Regex> = OnceLock::new();
    static CLAUSE_RE: OnceLock<Regex> = OnceLock::new();
    let sent_re = SENT_RE.get_or_init(|| Regex::new(r"[.!?]\s+").unwrap());
    let clause_re = CLAUSE_RE.get_or_init(|| Regex::new(r"[,;—]\s+").unwrap());

    let mut parts: Vec<String> = split_keeping_punct(sent_re, &clean);
    if parts.len() == 1 {
        parts = split_keeping_punct(clause_re, &clean);
    }
    if parts.len() == 1 {
        let words: Vec<&str> = clean.split_whitespace().collect();
        if words.len() > 1 {
            let mid = words.len() / 2;
            parts = vec![words[..mid].join(" "), words[mid..].join(" ")];
        }
    }

    let mut grouped: Vec<String> = Vec::new();
    let mut cur = String::new();
    for p in parts {
        if !cur.is_empty() && cur.chars().count() + 1 + p.chars().count() > max_chars {
            grouped.push(cur);
            cur = p;
        } else {
            if !cur.is_empty() {
                cur.push(' ');
            }
            cur.push_str(&p);
        }
    }
    if !cur.is_empty() {
        grouped.push(cur);
    }

    // Avoid unreadable flash cues (< 1.2s or < 14 chars) by merging tiny trailing fragments back.
    while grouped.len() >= 2 {
        let total_chars_now: usize = grouped.iter().map(|g| g.chars().count().max(1)).sum();
        let last_chars = grouped.last().map(|g| g.chars().count()).unwrap_or(0);
        let dur_now = (end - start).max(0.2);
        let last_dur = dur_now * (last_chars as f64) / (total_chars_now.max(1) as f64);
        if last_dur < 1.2 || last_chars < 14 {
            let tail = grouped.pop().unwrap();
            let prev = grouped.last_mut().unwrap();
            prev.push(' ');
            prev.push_str(&tail);
        } else {
            break;
        }
    }

    let total_chars: usize = grouped.iter().map(|g| g.chars().count().max(1)).sum();
    let dur = (end - start).max(0.2);
    let mut out = Vec::with_capacity(grouped.len());
    let mut t = start;
    let n = grouped.len();
    for (i, g) in grouped.into_iter().enumerate() {
        let frac = (g.chars().count().max(1) as f64) / (total_chars as f64);
        let t_next = if i + 1 == n { end } else { t + dur * frac };
        out.push((t, t_next, g));
        t = t_next;
    }
    out
}

fn split_keeping_punct(re: &Regex, text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut last = 0;
    for m in re.find_iter(text) {
        // Keep punctuation character (first char of match) with left segment.
        let split_at = text[m.start()..].chars().next().map(|c| m.start() + c.len_utf8()).unwrap_or(m.start());
        let seg = text[last..split_at].trim();
        // Do not split on leading numbering ("1. "), abbreviations ("cf. "), or initials ("P.B.", "K.S.").
        let last_tok = seg.split_whitespace().last().unwrap_or("");
        let is_initial = last_tok.ends_with('.')
            && last_tok.len() <= 5
            && last_tok
                .split('.')
                .filter(|p| !p.is_empty())
                .all(|p| p.len() == 1 && p.chars().all(|c| c.is_ascii_alphabetic()));
        let is_short_num_or_abbr = seg.ends_with('.')
            && (seg.len() <= 4 && seg[..seg.len() - 1].chars().all(|c| c.is_ascii_digit())
                || seg.eq_ignore_ascii_case("cf.")
                || seg.eq_ignore_ascii_case("e.g.")
                || seg.eq_ignore_ascii_case("i.e.")
                || is_initial);
        if is_short_num_or_abbr {
            continue;
        }
        if !seg.is_empty() {
            out.push(seg.to_string());
        }
        last = m.end();
    }
    let tail = text[last..].trim();
    if !tail.is_empty() {
        out.push(tail.to_string());
    }
    if out.is_empty() {
        vec![text.to_string()]
    } else {
        out
    }
}

pub fn wrap_two_lines(text: &str, max_line: usize) -> String {
    let clean = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.chars().count() <= max_line {
        return clean;
    }
    let words: Vec<&str> = clean.split_whitespace().collect();
    if words.len() <= 1 {
        return clean;
    }
    let mut best_idx: Option<usize> = None;
    let mut best_diff = usize::MAX;
    for i in 1..words.len() {
        let l1 = words[..i].join(" ");
        let l2 = words[i..].join(" ");
        let c1 = l1.chars().count();
        let c2 = l2.chars().count();
        if c1 <= max_line && c2 <= max_line {
            let diff = c1.abs_diff(c2);
            if diff < best_diff {
                best_diff = diff;
                best_idx = Some(i);
            }
        }
    }
    if let Some(i) = best_idx {
        return format!("{}\n{}", words[..i].join(" "), words[i..].join(" "));
    }
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    for w in words {
        if !cur.is_empty() && cur.chars().count() + 1 + w.chars().count() > max_line {
            lines.push(cur);
            cur = w.to_string();
        } else {
            if !cur.is_empty() {
                cur.push(' ');
            }
            cur.push_str(w);
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    if lines.len() > 2 {
        let rest = lines.split_off(1).join(" ");
        lines.push(rest);
    }
    lines.join("\n")
}

pub fn merge_chunk_cues(
    chunks: &[SubtitleChunk],
    max_cue_chars: usize,
    max_cue_dur: f64,
    max_line_chars: usize,
) -> Vec<SrtCue> {
    let mut raw: Vec<(f64, f64, String)> = Vec::new();
    for ch in chunks {
        let dur = (ch.end - ch.offset).max(0.0);
        for it in &ch.items {
            let eng = it.english.trim();
            if eng.is_empty() {
                continue;
            }
            let st = it.start_sec.clamp(0.0, dur);
            let en = it.end_sec.clamp(st + 0.3, dur.max(st + 0.3));
            for (s2, e2, t2) in split_long_cue(ch.offset + st, ch.offset + en, eng, max_cue_chars, max_cue_dur) {
                raw.push((s2, e2, wrap_two_lines(&t2, max_line_chars)));
            }
        }
    }
    raw.sort_by(|a, b| a.0.total_cmp(&b.0));
    for i in 0..raw.len().saturating_sub(1) {
        if raw[i].1 > raw[i + 1].0 {
            raw[i].1 = (raw[i + 1].0 - 0.02).max(raw[i].0 + 0.2);
        }
    }
    raw.into_iter()
        .enumerate()
        .map(|(idx, (start_secs, end_secs, text))| SrtCue {
            index: idx + 1,
            start_secs,
            end_secs,
            text,
        })
        .collect()
}

pub fn render_srt(cues: &[SrtCue]) -> String {
    let mut out = String::new();
    for (i, cue) in cues.iter().enumerate() {
        let idx = i + 1;
        out.push_str(&format!(
            "{idx}\n{} --> {}\n{}\n\n",
            format_srt_timestamp(cue.start_secs),
            format_srt_timestamp(cue.end_secs),
            cue.text.trim()
        ));
    }
    out
}

pub fn parse_srt(content: &str) -> Result<Vec<SrtCue>> {
    let normalized = content.replace("\r\n", "\n");
    let mut cues = Vec::new();
    for block in normalized.trim().split("\n\n") {
        let trimmed = block.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut lines = trimmed.lines();
        let idx_line = lines.next().ok_or_else(|| VideoCurationError::InvalidInput("Missing cue index".into()))?;
        let index: usize = idx_line
            .trim()
            .trim_start_matches('\u{feff}')
            .parse()
            .map_err(|_| VideoCurationError::InvalidInput(format!("Bad cue index: {idx_line:?}")))?;
        let ts_line = lines.next().ok_or_else(|| VideoCurationError::InvalidInput(format!("Missing timestamps in cue {index}")))?;
        let (a, b) = ts_line
            .split_once("-->")
            .ok_or_else(|| VideoCurationError::InvalidInput(format!("Bad timestamp line in cue {index}: {ts_line:?}")))?;
        let start_secs = parse_srt_timestamp(a)?;
        let end_secs = parse_srt_timestamp(b)?;
        if end_secs < start_secs {
            return Err(VideoCurationError::InvalidInput(format!(
                "Cue {index} ends before it starts ({end_secs} < {start_secs})"
            )));
        }
        let text = lines.collect::<Vec<_>>().join("\n");
        if text.trim().is_empty() {
            return Err(VideoCurationError::InvalidInput(format!("Empty text in cue {index}")));
        }
        cues.push(SrtCue {
            index,
            start_secs,
            end_secs,
            text,
        });
    }
    Ok(cues)
}

pub fn write_srt(path: &Path, cues: &[SrtCue]) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(path, render_srt(cues))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_timestamp_roundtrip() {
        assert_eq!(format_srt_timestamp(3723.456), "01:02:03,456");
        let parsed = parse_srt_timestamp("01:02:03,456").unwrap();
        assert!((parsed - 3723.456).abs() < 1e-6);
    }

    #[test]
    fn test_split_and_wrap() {
        let cues = split_long_cue(
            0.0,
            10.0,
            "First sentence is reasonably short. Second sentence makes it exceed eighty-eight characters in length easily.",
            85,
            7.0,
        );
        assert_eq!(cues.len(), 2);
        assert!(cues[0].1 <= cues[1].0 + 1e-9);

        let wrapped = wrap_two_lines("Hypocritical alleged misleading against the honest sect.", 40);
        assert!(wrapped.contains('\n'));
        for line in wrapped.lines() {
            assert!(line.chars().count() <= 40);
        }
        let long_w = wrap_two_lines("May Bhagavan grant them wisdom and may Shudra bhagavatas obtain their rightful entitlement.", 44);
        assert!(long_w.contains("entitlement."));

        let numbered = split_long_cue(
            0.0,
            12.0,
            "1. Ahobila Matha aitihya from upanyasas: given to Kidambi Achchan by Ramanuja and recovered later.",
            85,
            7.0,
        );
        assert!(!numbered.is_empty());
        assert_ne!(numbered[0].2.trim(), "1.");

        let initials = split_long_cue(
            0.0,
            10.0,
            "Biographies trace the rupture to when P.B. Rangacharya visited Pamidipadu, right?",
            65,
            7.0,
        );
        assert!(!initials.iter().any(|c| c.2.ends_with("P.B.")));
        assert!(!initials.iter().any(|c| (c.1 - c.0) < 1.2));
    }

    #[test]
    fn test_merge_and_parse_srt() {
        let chunks = vec![
            SubtitleChunk {
                name: "c1".into(),
                offset: 10.0,
                end: 18.0,
                items: vec![
                    SubtitleChunkItem {
                        start_sec: 0.0,
                        end_sec: 4.5,
                        speaker: "A".into(),
                        transcript: "".into(),
                        english: "Hello world.".into(),
                    },
                    SubtitleChunkItem {
                        start_sec: 4.0,
                        end_sec: 8.0,
                        speaker: "A".into(),
                        transcript: "".into(),
                        english: "Second line.".into(),
                    },
                ],
            },
        ];
        let merged = merge_chunk_cues(&chunks, 88, 7.0, 44);
        assert_eq!(merged.len(), 2);
        assert!(merged[0].end_secs <= merged[1].start_secs);
        let rendered = render_srt(&merged);
        let reparsed = parse_srt(&rendered).unwrap();
        assert_eq!(reparsed.len(), 2);
        assert_eq!(reparsed[1].text, "Second line.");
    }
}
