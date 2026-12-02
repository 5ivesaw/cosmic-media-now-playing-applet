// SPDX-License-Identifier: GPL-3.0-only

//! Multi-source synchronized lyrics & YouTube captions engine with cross-source
//! timeline alignment and local disk caching.
//!
//! Works out of the box with any MPRIS player (Spotify, Firefox, Chromium,
//! YouTube / YouTube Music, VLC, Rhythmbox, Amberol, mpv, SawStream, etc.):
//! - Consumes `sawstream:lyricsFile` directly when published by SawStream.
//! - Otherwise queries BetterLyrics (Apple Music word/line TTML), LRC.red /
//!   Binimum (studio TTML), NetEase Cloud Music (word-by-word YRC + LRC),
//!   LRCLIB, KuGou, and YouTube TimedText captions (`srv3` XML) in parallel,
//!   scores by word-sync fidelity and duration match, cross-aligns studio
//!   lyrics onto YouTube video timelines when needed, and caches locally.

use crate::config::LyricsMode;
use crate::constants::{MAX_LYRICS_FILE_BYTES, USER_AGENT};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// A single timed word inside a lyric line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricWord {
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
}

/// A timed lyric line with word-level timings (native or synthesized).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricLine {
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
    #[serde(default)]
    pub words: Vec<LyricWord>,
}

/// Full parsed lyrics payload for the active track.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LyricsTrack {
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub synced: bool,
    #[serde(default)]
    pub word_synced: bool,
    #[serde(default)]
    pub offset_ms: i64,
    #[serde(default)]
    pub duration_ms: i64,
    #[serde(default)]
    pub lines: Vec<LyricLine>,
}

/// What the panel lyric zone should render at the current playback instant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PanelLyricCue {
    /// No active lyric (intro, outro, or unavailable) — show normal track title.
    None,
    /// Between verses during a longer instrumental gap.
    Instrumental,
    /// Word-by-word focus: a single active word.
    Word { word: String },
    /// Short sentence / smart phrase chunk with active word highlight index.
    Phrase { words: Vec<String>, active_idx: usize },
}

/// Three-line context for the media popup's synced lyric strip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PopupLyricContext {
    pub prev: Option<String>,
    pub current_words: Vec<String>,
    pub active_word_idx: usize,
    pub next: Option<String>,
}

/// Compositor + Wayland scanout + audio-visual lead for native word-synced lyrics.
const WORD_SYNC_LEAD_MS: i64 = 75;
/// Lead for studio/label line-synced sources (NetEase, Apple Line, YTMusic, local .lrc).
const LINE_SYNC_LEAD_MS: i64 = 160;
/// Lead for community-tapped LRC sources (LRCLIB / KuGou), which typically lag vocal onset
/// by ~300–700ms due to human tapping reaction time.
const COMMUNITY_LRC_LEAD_MS: i64 = 380;
/// Instrumental hold after a line ends before showing a musical-note break.
const INSTRUMENTAL_HOLD_MS: i64 = 2_400;
/// After the final lyric line ends, return to showing the full track title.
const OUTRO_RETURN_MS: i64 = 3_500;

impl LyricsTrack {
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// Source- and compositor-aware lead compensation (in ms) so lyrics land
    /// right as the vocal is heard, instead of trailing a beat behind.
    pub fn sync_lead_ms(&self) -> i64 {
        if self.word_synced {
            return WORD_SYNC_LEAD_MS;
        }
        let base = self.source.split('+').next().unwrap_or(&self.source);
        match base {
            "lrclib" | "kugou" => COMMUNITY_LRC_LEAD_MS,
            _ if self.synced => LINE_SYNC_LEAD_MS,
            _ => 0,
        }
    }

    /// Effective timeline position in milliseconds, including track offset,
    /// global user offset, and display/source lead compensation.
    pub fn effective_ms(&self, raw_pos_ms: i64, extra_offset_ms: i64) -> i64 {
        raw_pos_ms + self.offset_ms + extra_offset_ms + self.sync_lead_ms()
    }

    /// Ensure every line has sorted, non-empty `words` timings.
    pub fn normalize(mut self) -> Self {
        self.lines.sort_by_key(|l| (l.start_ms, l.end_ms));
        self.lines.retain(|l| !is_noise_or_credit(&l.text, l.start_ms));
        self.lines.dedup_by(|a, b| a.start_ms == b.start_ms && a.text == b.text);
        let total_lines = self.lines.len();
        for i in 0..total_lines {
            let next_start = self
                .lines
                .get(i + 1)
                .map(|l| l.start_ms)
                .unwrap_or(self.lines[i].start_ms + 4_500);
            let line = &mut self.lines[i];
            let had_native_end = line.end_ms > line.start_ms;
            if !had_native_end {
                line.end_ms = next_start.min(line.start_ms + 5_500).max(line.start_ms + 1_000);
            } else if i + 1 < total_lines && line.end_ms > next_start + 400 {
                line.end_ms = next_start.max(line.start_ms + 300);
            }
            if line.words.is_empty() {
                let word_end = if had_native_end {
                    line.end_ms
                } else {
                    let n_words = line.text.split_whitespace().count().max(1) as i64;
                    let n_chars = line.text.chars().count() as i64;
                    let natural = (n_chars * 65 + n_words * 85).max(750);
                    line.start_ms + (line.end_ms - line.start_ms).min(natural)
                };
                line.words = synthesize_words(&line.text, line.start_ms, word_end);
            }
        }
        self.lines.retain(|l| !l.text.trim().is_empty() && !l.words.is_empty());
        self
    }

    /// Human-friendly badge text for the popup (e.g. "Apple / BetterLyrics · Word Sync").
    pub fn source_badge(&self) -> String {
        let base = self.source.split('+').next().unwrap_or(&self.source);
        let name = match base {
            "betterlyrics" => "Apple / BetterLyrics",
            "binimum" => "Apple / LRC.red",
            "netease-yrc" | "netease-lrc" => "NetEase",
            "lrclib" | "lrclib-plain" => "LRCLIB",
            "ytmusic" | "ytmusic-plain" => "YouTube Music",
            "kugou" => "KuGou",
            "youtube-subs" => "YouTube Subs",
            "youtube-captions" => "YouTube Captions",
            "local-lrc" => "Local .lrc",
            "embedded-sylt" | "embedded-lrc" | "embedded-plain" => "Embedded",
            "lyrics-ovh" => "Lyrics.ovh",
            other if !other.is_empty() => other,
            _ => "Lyrics",
        };
        let aligned = self.source.contains("+aligned");
        let kind = if self.word_synced {
            if aligned { "Word · Aligned" } else { "Word Sync" }
        } else if self.synced {
            if aligned { "Synced · Aligned" } else { "Synced" }
        } else {
            "Estimated"
        };
        format!("{name} · {kind}")
    }

    /// Resolve what the top-bar panel pill should render at `raw_pos_ms`.
    pub fn panel_cue(
        &self,
        raw_pos_ms: i64,
        extra_offset_ms: i64,
        mode: LyricsMode,
        lyric_area_px: f32,
    ) -> PanelLyricCue {
        if mode == LyricsMode::Off || self.lines.is_empty() {
            return PanelLyricCue::None;
        }
        let pos_ms = self.effective_ms(raw_pos_ms, extra_offset_ms);
        let first = &self.lines[0];
        if pos_ms < first.start_ms {
            return PanelLyricCue::None;
        }

        let Some(idx) = active_line_index(&self.lines, pos_ms) else {
            return PanelLyricCue::None;
        };
        let line = &self.lines[idx];
        let is_last = idx + 1 >= self.lines.len();

        if is_last && pos_ms > line.end_ms + OUTRO_RETURN_MS {
            return PanelLyricCue::None;
        }
        if !is_last && pos_ms > line.end_ms + INSTRUMENTAL_HOLD_MS {
            let next = &self.lines[idx + 1];
            if pos_ms < next.start_ms {
                return PanelLyricCue::Instrumental;
            }
        }

        let word_idx = active_word_index(&line.words, pos_ms);

        match mode {
            LyricsMode::Off => PanelLyricCue::None,
            LyricsMode::Words => {
                let word = line
                    .words
                    .get(word_idx)
                    .map(|w| w.text.clone())
                    .unwrap_or_else(|| line.text.clone());
                PanelLyricCue::Word { word }
            }
            LyricsMode::Phrases => {
                let max_chars = ((lyric_area_px / 7.2).floor() as usize).clamp(13, 56);
                let chunks = chunk_words(&line.words, max_chars);
                let chunk = chunks
                    .iter()
                    .find(|(start, end)| word_idx >= *start && word_idx < *end)
                    .or_else(|| chunks.last())
                    .copied()
                    .unwrap_or((0, line.words.len()));
                let slice = &line.words[chunk.0..chunk.1];
                let words = slice.iter().map(|w| w.text.clone()).collect();
                let local_active = word_idx.saturating_sub(chunk.0).min(slice.len().saturating_sub(1));
                PanelLyricCue::Phrase {
                    words,
                    active_idx: local_active,
                }
            }
        }
    }

    /// Exact milliseconds until the very next lyric word, phrase, line, or
    /// instrumental boundary — lets the UI sleep right up to the exact target
    /// millisecond with near-zero CPU and zero polling jitter.
    pub fn next_transition_ms(&self, raw_pos_ms: i64, extra_offset_ms: i64) -> Option<i64> {
        if self.lines.is_empty() {
            return None;
        }
        let pos_ms = self.effective_ms(raw_pos_ms, extra_offset_ms);
        let first = &self.lines[0];
        if pos_ms < first.start_ms {
            return Some((first.start_ms - pos_ms).max(1));
        }

        let idx = active_line_index(&self.lines, pos_ms)?;
        let line = &self.lines[idx];
        let mut next_event: Option<i64> = None;
        let mut consider = |ts: i64| {
            if ts > pos_ms {
                next_event = Some(match next_event {
                    Some(cur) => cur.min(ts),
                    None => ts,
                });
            }
        };

        let next_word_idx = line.words.partition_point(|w| w.start_ms <= pos_ms);
        if let Some(w) = line.words.get(next_word_idx) {
            consider(w.start_ms);
        }

        if let Some(next_line) = self.lines.get(idx + 1) {
            consider(next_line.start_ms);
            let inst_at = line.end_ms + INSTRUMENTAL_HOLD_MS + 1;
            if inst_at < next_line.start_ms {
                consider(inst_at);
            }
        } else {
            consider(line.end_ms + OUTRO_RETURN_MS + 1);
        }

        next_event.map(|ts| (ts - pos_ms).max(1))
    }

    /// Resolve a 3-line synced lyric context for the media popup.
    pub fn popup_context(&self, raw_pos_ms: i64, extra_offset_ms: i64) -> Option<PopupLyricContext> {
        if self.lines.is_empty() {
            return None;
        }
        let pos_ms = self.effective_ms(raw_pos_ms, extra_offset_ms);
        if pos_ms < self.lines[0].start_ms {
            return Some(PopupLyricContext {
                prev: None,
                current_words: vec!["♪".to_string()],
                active_word_idx: 0,
                next: Some(self.lines[0].text.clone()),
            });
        }
        let idx = active_line_index(&self.lines, pos_ms)?;
        let line = &self.lines[idx];
        let prev = idx.checked_sub(1).and_then(|i| self.lines.get(i)).map(|l| l.text.clone());
        let next = self.lines.get(idx + 1).map(|l| l.text.clone());
        let active_word_idx = active_word_index(&line.words, pos_ms);
        Some(PopupLyricContext {
            prev,
            current_words: line.words.iter().map(|w| w.text.clone()).collect(),
            active_word_idx,
            next,
        })
    }
}

fn active_line_index(lines: &[LyricLine], pos_ms: i64) -> Option<usize> {
    let idx = lines.partition_point(|l| l.start_ms <= pos_ms);
    idx.checked_sub(1)
}

fn active_word_index(words: &[LyricWord], pos_ms: i64) -> usize {
    if words.is_empty() {
        return 0;
    }
    let idx = words.partition_point(|w| w.start_ms <= pos_ms);
    idx.saturating_sub(1).min(words.len() - 1)
}

/// Split a line's words into short, balanced, natural phrases that fit `max_chars`.
fn chunk_words(words: &[LyricWord], max_chars: usize) -> Vec<(usize, usize)> {
    if words.is_empty() {
        return Vec::new();
    }
    let total_chars = words_display_len(words);
    if total_chars <= max_chars || words.len() <= 2 {
        return vec![(0, words.len())];
    }

    let num_chunks = total_chars.div_ceil(max_chars).max(2);
    let target = (total_chars / num_chunks).clamp(10, max_chars);

    let mut chunks = Vec::with_capacity(num_chunks + 1);
    let mut start = 0;
    while start < words.len() {
        if words_display_len(&words[start..]) <= max_chars {
            chunks.push((start, words.len()));
            break;
        }
        let mut end = start;
        let mut len = 0usize;
        let mut best_punct_end: Option<usize> = None;

        while end < words.len() {
            let wlen = words[end].text.chars().count();
            let next_len = if end == start { wlen } else { len + 1 + wlen };
            if end > start && next_len > max_chars {
                break;
            }
            len = next_len;
            end += 1;
            let last = words[end - 1].text.as_str();
            if len >= target.saturating_sub(5)
                && last.ends_with([',', ';', ':', '—', '–', '.', '!', '?'])
            {
                best_punct_end = Some(end);
            }
            if len >= target && best_punct_end.is_some() {
                break;
            }
            if len >= target && end < words.len() && words.len() - end >= 2 {
                break;
            }
        }
        let chosen_end = best_punct_end.unwrap_or(end).max(start + 1);
        chunks.push((start, chosen_end));
        start = chosen_end;
    }
    chunks
}

fn words_display_len(words: &[LyricWord]) -> usize {
    if words.is_empty() {
        return 0;
    }
    let chars: usize = words.iter().map(|w| w.text.chars().count()).sum();
    chars + words.len().saturating_sub(1)
}

fn synthesize_words(text: &str, start_ms: i64, end_ms: i64) -> Vec<LyricWord> {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    if tokens.is_empty() {
        return Vec::new();
    }
    let span = (end_ms - start_ms).max(tokens.len() as i64 * 120) as f64;
    if tokens.len() == 1 {
        return vec![LyricWord {
            start_ms,
            end_ms: start_ms + span as i64,
            text: tokens[0].to_string(),
        }];
    }
    let weights: Vec<f64> = tokens
        .iter()
        .map(|tok| {
            let letters = tok.chars().filter(|c| c.is_alphanumeric()).count() as f64;
            let mut w = (letters + 0.8).max(1.8);
            if tok.ends_with([',', ';', ':', '—', '–']) {
                w += 1.5;
            } else if tok.ends_with(['.', '!', '?']) {
                w += 2.0;
            }
            w
        })
        .collect();
    let total: f64 = weights.iter().sum::<f64>().max(1.0);
    let mut cursor = start_ms as f64;
    let mut out = Vec::with_capacity(tokens.len());
    let len = tokens.len();
    for (idx, (tok, w)) in tokens.into_iter().zip(weights).enumerate() {
        let dur = (span * w) / total;
        let ws = cursor.round() as i64;
        let we = if idx + 1 == len {
            end_ms.max(ws + 60)
        } else {
            (cursor + dur).round() as i64
        };
        out.push(LyricWord {
            start_ms: ws,
            end_ms: we.max(ws + 60),
            text: tok.to_string(),
        });
        cursor += dur;
    }
    out
}

fn is_noise_or_credit(text: &str, start_ms: i64) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return true;
    }
    if t.chars().all(|c| matches!(c, '♪' | '♫' | '•' | '·' | '.' | '-' | '–' | '—' | ' ')) {
        return true;
    }
    let low = t.to_lowercase();
    for prefix in [
        "作词", "作曲", "编曲", "制作人", "混音", "母带", "录音", "演唱",
        "lyricist:", "composer:", "written by:", "composed by:", "produced by:",
        "lyrics by:", "music by:", "vocals by:",
    ] {
        if low.starts_with(prefix) {
            return true;
        }
    }
    if start_ms <= 2_000 && (t.contains("作词") || t.contains("作曲") || t.contains("编曲")) {
        return true;
    }
    false
}

/// Safely read a SawStream lyrics JSON file from disk (bounded regular file).
pub async fn load_from_file(path_str: String) -> Option<LyricsTrack> {
    use tokio::io::AsyncReadExt;

    let path = Path::new(&path_str);
    let file = tokio::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .await
        .ok()?;
    let meta = file.metadata().await.ok()?;
    if !meta.is_file() || meta.len() > MAX_LYRICS_FILE_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_LYRICS_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    if bytes.len() as u64 > MAX_LYRICS_FILE_BYTES {
        return None;
    }
    let parsed: LyricsTrack = serde_json::from_slice(&bytes).ok()?;
    let normalized = parsed.normalize();
    (!normalized.is_empty()).then_some(normalized)
}

// ── Native Multi-Source Fetcher & YouTube Captions Engine ───────────────────

struct Candidate {
    track: LyricsTrack,
    video_locked: bool,
}

fn cache_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    Some(base.join("cosmic-media-now-playing-applet").join("lyrics"))
}

fn cache_file_for(video_id: Option<&str>, title: &str, artist: &str) -> Option<PathBuf> {
    let dir = cache_dir()?;
    if let Some(vid) = video_id {
        return Some(dir.join(format!("yt-{vid}.json")));
    }
    // Simple deterministic FNV-1a 64-bit hash so no extra crate is needed.
    let mut h: u64 = 0xcbf29ce484222325;
    for b in format!("{}|{}", norm_str(artist), norm_str(title)).bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    Some(dir.join(format!("trk-{h:016x}.json")))
}

/// Extract an 11-char YouTube video id from a track URL (`xesam:url`).
fn extract_youtube_id(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    let vid = if host == "youtu.be" {
        parsed.path_segments()?.next()?.to_string()
    } else if host == "youtube.com" || host.ends_with(".youtube.com") {
        if parsed.path() == "/watch" {
            parsed
                .query_pairs()
                .find(|(k, _)| k == "v")
                .map(|(_, v)| v.into_owned())?
        } else {
            let mut segs = parsed.path_segments()?;
            let first = segs.next()?;
            if matches!(first, "shorts" | "embed" | "live") {
                segs.next()?.to_string()
            } else {
                return None;
            }
        }
    } else {
        return None;
    };
    let valid = vid.len() == 11
        && vid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    valid.then_some(vid)
}

fn norm_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = true;
    for c in s.chars().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() {
            out.push(c);
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim().to_string()
}

fn token_similarity(a: &str, b: &str) -> f64 {
    let na = norm_str(a);
    let nb = norm_str(b);
    let ta: HashSet<&str> = na.split_whitespace().collect();
    let tb: HashSet<&str> = nb.split_whitespace().collect();
    if ta.is_empty() || tb.is_empty() {
        return 0.0;
    }
    let inter = ta.intersection(&tb).count() as f64;
    if inter == 0.0 {
        return 0.0;
    }
    (2.0 * inter) / (ta.len() + tb.len()) as f64
}

fn artist_matches(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if token_similarity(a, b) >= 0.45 {
        return true;
    }
    let ca: String = norm_str(a).chars().filter(|c| !c.is_whitespace()).collect();
    let cb: String = norm_str(b).chars().filter(|c| !c.is_whitespace()).collect();
    !ca.is_empty()
        && !cb.is_empty()
        && (ca == cb || (ca.len() >= 4 && cb.contains(&ca)) || (cb.len() >= 4 && ca.contains(&cb)))
}

fn strip_noise_brackets(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let open = chars[i];
        if open == '(' || open == '[' {
            let close = if open == '(' { ')' } else { ']' };
            if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == close) {
                let inner: String = chars[i + 1..i + 1 + rel_end].iter().collect();
                let low = inner.to_lowercase();
                let is_noise = [
                    "official", "video", "audio", "lyric", "hd", "4k", "hq", "mv", "m/v",
                    "explicit", "clean", "remaster", "visualizer", "visualiser", "topic",
                    "radio edit", "album version", "single version", "full song",
                ]
                .iter()
                .any(|k| low.contains(k));
                if is_noise {
                    i += rel_end + 2;
                    continue;
                }
            }
        }
        out.push(open);
        i += 1;
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clean_metadata(raw_title: &str, raw_artist: &str) -> (String, String) {
    let mut artist = raw_artist.trim().to_string();
    for suffix in [" - Topic", " - topic", "VEVO", "vevo", " Official", " official"] {
        if let Some(stripped) = artist.strip_suffix(suffix) {
            artist = stripped.trim().to_string();
        }
    }
    if matches!(
        artist.to_lowercase().as_str(),
        "" | "youtube" | "unknown" | "local file" | "various artists"
    ) {
        artist.clear();
    }

    let mut title = strip_noise_brackets(raw_title).trim_matches([' ', '-', '–', '—', '|']).to_string();
    if title.is_empty() {
        title = raw_title.trim().to_string();
    }

    for sep in [" - ", " – ", " — ", " | "] {
        if let Some((left, right)) = title.split_once(sep) {
            let (l, r) = (left.trim(), right.trim());
            if !l.is_empty() && !r.is_empty() {
                if artist.is_empty() {
                    artist = l.to_string();
                    title = r.to_string();
                    break;
                } else if artist_matches(l, &artist) {
                    if l.contains(' ') && !artist.contains(' ') {
                        artist = l.to_string();
                    }
                    title = r.to_string();
                    break;
                } else if artist_matches(r, &artist) {
                    if r.contains(' ') && !artist.contains(' ') {
                        artist = r.to_string();
                    }
                    title = l.to_string();
                    break;
                }
            }
        }
    }

    let title = strip_noise_brackets(&title).trim_matches([' ', '-', '–', '—', '|']).to_string();
    (if title.is_empty() { raw_title.trim().to_string() } else { title }, artist)
}

/// Native multi-source lyrics + YouTube captions fetcher for ANY MPRIS player.
/// Queries BetterLyrics, LRC.red/Binimum, NetEase YRC/LRC, LRCLIB, KuGou, and
/// YouTube TimedText captions (`srv3`) with cross-source alignment & disk cache.
pub async fn fetch_multi_source(
    title: String,
    artist: String,
    length_us: i64,
    track_url: Option<String>,
) -> Option<LyricsTrack> {
    let (clean_title, clean_artist) = clean_metadata(&title, &artist);
    if clean_title.is_empty() {
        return None;
    }
    let dur_s = (length_us / 1_000_000).max(0);
    let dur_ms = dur_s * 1_000;
    let video_id = track_url.as_deref().and_then(extract_youtube_id);

    // 1. Instant local disk cache hit.
    let cache_path = cache_file_for(video_id.as_deref(), &clean_title, &clean_artist);
    if let Some(ref path) = cache_path {
        if let Some(cached) = load_from_file(path.to_string_lossy().into_owned()).await {
            return Some(cached);
        }
    }

    let client = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(std::time::Duration::from_secs(6))
        .build()
        .ok()?;

    // 2. Query 5 studio/community lyric providers in parallel.
    let (r_bl, r_bin, r_ne, r_lrc, r_kg) = tokio::join!(
        fetch_betterlyrics(&client, &clean_title, &clean_artist, dur_s),
        fetch_binimum(&client, &clean_title, &clean_artist, dur_s),
        fetch_netease(&client, &clean_title, &clean_artist, dur_s),
        fetch_lrclib(&client, &clean_title, &clean_artist, dur_s),
        fetch_kugou(&client, &clean_title, &clean_artist, dur_s),
    );

    let mut candidates: Vec<Candidate> = [r_bl, r_bin, r_ne, r_lrc, r_kg]
        .into_iter()
        .flatten()
        .collect();

    // 3. YouTube Captions / TimedText: fetch when playing a YouTube URL AND either
    //    (a) no synced lyrics were found (videos, podcasts, covers, talks!), OR
    //    (b) top studio lyrics duration differs from the video by >1.8s (music video intro!).
    let mut yt_anchor: Option<LyricsTrack> = None;
    if let Some(ref vid) = video_id {
        let need_yt = if candidates.is_empty() {
            true
        } else if dur_s > 0 {
            let best_pre = candidates
                .iter()
                .max_by(|a, b| score_candidate(a, dur_s).total_cmp(&score_candidate(b, dur_s)));
            best_pre.is_some_and(|c| {
                c.track.duration_ms > 0
                    && ((c.track.duration_ms as f64 / 1000.0) - dur_s as f64).abs() > 1.8
            })
        } else {
            false
        };
        if need_yt {
            if let Some(yt_cand) = fetch_youtube_captions(&client, vid, dur_ms).await {
                yt_anchor = Some(yt_cand.track.clone());
                candidates.push(yt_cand);
            }
        }
    }

    if candidates.is_empty() {
        return None;
    }

    // 4. Cross-source timeline alignment: shift high-res studio word-synced lyrics
    //    onto the YouTube video's exact timeline when a video intro/offset exists.
    if let Some(ref anchor) = yt_anchor {
        for cand in &mut candidates {
            if cand.video_locked || !cand.track.synced {
                continue;
            }
            if let Some(delta_ms) = align_to_anchor(&cand.track, anchor) {
                if delta_ms.abs() >= 180 {
                    shift_track(&mut cand.track, delta_ms);
                    cand.track.source = format!("{}+aligned({delta_ms:+}ms)", cand.track.source);
                }
                cand.video_locked = true;
                if dur_ms > 0 {
                    cand.track.duration_ms = dur_ms;
                }
            }
        }
    }

    let winner = candidates
        .into_iter()
        .max_by(|a, b| score_candidate(a, dur_s).total_cmp(&score_candidate(b, dur_s)))?
        .track;

    // 5. Persist synced winner to disk cache for 0ms repeat plays.
    if let Some(ref path) = cache_path {
        if winner.synced {
            if let Some(parent) = path.parent() {
                let _ = tokio::fs::create_dir_all(parent).await;
            }
            if let Ok(json) = serde_json::to_vec(&winner) {
                let _ = tokio::fs::write(path, json).await;
            }
        }
    }

    Some(winner)
}

fn score_candidate(cand: &Candidate, dur_s: i64) -> f64 {
    let mut score = if cand.track.word_synced {
        55.0
    } else if cand.track.synced {
        30.0
    } else {
        5.0
    };
    let base = cand.track.source.split('+').next().unwrap_or(&cand.track.source);
    score += match base {
        "betterlyrics" => 28.0,
        "binimum" => 26.0,
        "netease-yrc" => 24.0,
        "netease-lrc" => 19.0,
        "ytmusic" => 17.0,
        "lrclib" => 11.0,
        "kugou" => 8.0,
        "youtube-subs" => 6.0,
        "youtube-captions" => -42.0,
        _ => 0.0,
    };
    if cand.video_locked && cand.track.synced {
        score += 22.0;
    }
    if dur_s > 0 && cand.track.duration_ms > 0 && !cand.video_locked {
        let diff = ((cand.track.duration_ms as f64 / 1000.0) - dur_s as f64).abs();
        if diff <= 1.5 {
            score += 32.0;
        } else if diff <= 3.5 {
            score += 20.0;
        } else if diff <= 7.0 {
            score += 8.0;
        } else if diff > 15.0 {
            score -= 28.0;
        }
    }
    if cand.track.lines.len() < 4 {
        score -= 30.0;
    }
    score
}

fn align_to_anchor(target: &LyricsTrack, anchor: &LyricsTrack) -> Option<i64> {
    let a_lines: Vec<(String, i64)> = anchor
        .lines
        .iter()
        .map(|l| (norm_str(&l.text), l.start_ms))
        .filter(|(t, _)| t.len() >= 8)
        .collect();
    let t_lines: Vec<(String, i64)> = target
        .lines
        .iter()
        .map(|l| (norm_str(&l.text), l.start_ms))
        .filter(|(t, _)| t.len() >= 8)
        .collect();
    if a_lines.len() < 3 || t_lines.len() < 3 {
        return None;
    }
    let mut deltas = Vec::new();
    for (tt, tms) in &t_lines {
        if tt.split_whitespace().count() < 3 {
            continue;
        }
        let mut matched: Vec<i64> = Vec::new();
        for (at, ams) in &a_lines {
            if token_similarity(tt, at) >= 0.72 {
                matched.push(ams - tms);
            }
        }
        if matched.len() == 1 {
            deltas.push(matched[0]);
        }
    }
    if deltas.len() < 3 {
        return None;
    }
    deltas.sort_unstable();
    let med = deltas[deltas.len() / 2];
    let inliers: Vec<i64> = deltas.iter().copied().filter(|d| (d - med).abs() <= 1_200).collect();
    if inliers.len() < 3 || (inliers.len() * 100) / deltas.len() < 55 {
        return None;
    }
    let refined = inliers[inliers.len() / 2];
    (refined.abs() <= 65_000).then_some(refined)
}

fn shift_track(track: &mut LyricsTrack, delta_ms: i64) {
    for line in &mut track.lines {
        line.start_ms = (line.start_ms + delta_ms).max(0);
        line.end_ms = (line.end_ms + delta_ms).max(line.start_ms + 100);
        for w in &mut line.words {
            w.start_ms = (w.start_ms + delta_ms).max(0);
            w.end_ms = (w.end_ms + delta_ms).max(w.start_ms + 50);
        }
    }
}

// ── Provider 1: BetterLyrics (Apple Music Word/Line TTML) ───────────────────

#[derive(Deserialize)]
struct BetterLyricsResp {
    ttml: Option<String>,
}

async fn fetch_betterlyrics(
    client: &reqwest::Client,
    title: &str,
    artist: &str,
    dur_s: i64,
) -> Option<Candidate> {
    if artist.is_empty() {
        return None;
    }
    let dur_str = dur_s.to_string();
    let mut params = vec![("s", title), ("a", artist)];
    if dur_s > 0 {
        params.push(("d", dur_str.as_str()));
    }
    let url = reqwest::Url::parse_with_params("https://lyrics-api.boidu.dev/getLyrics", &params).ok()?;
    let resp = client.get(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = resp.bytes().await.ok()?;
    let parsed: BetterLyricsResp = serde_json::from_slice(&bytes).ok()?;
    let ttml = parsed.ttml?;
    let track = parse_ttml(&ttml, "betterlyrics", dur_s * 1_000)?;
    Some(Candidate { track, video_locked: false })
}

// ── Provider 2: LRC.red / Binimum (Studio Apple Music TTML) ─────────────────

#[derive(Deserialize)]
struct BinimumResp {
    #[serde(default)]
    results: Vec<BinimumItem>,
}

#[derive(Deserialize)]
struct BinimumItem {
    track_name: Option<String>,
    song_name: Option<String>,
    artist_name: Option<String>,
    duration: Option<i64>,
    timing_type: Option<String>,
    #[serde(rename = "lyricsUrl")]
    lyrics_url: Option<String>,
}

async fn fetch_binimum(
    client: &reqwest::Client,
    title: &str,
    artist: &str,
    dur_s: i64,
) -> Option<Candidate> {
    if artist.is_empty() {
        return None;
    }
    let dur_str = dur_s.to_string();
    let mut params = vec![("title", title), ("artist", artist)];
    if dur_s > 0 {
        params.push(("duration", dur_str.as_str()));
    }
    let url = reqwest::Url::parse_with_params("https://lyrics-api.binimum.org/v2/lyrics/get", &params).ok()?;
    let resp = client.get(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = resp.bytes().await.ok()?;
    let parsed: BinimumResp = serde_json::from_slice(&bytes).ok()?;
    let best = parsed
        .results
        .into_iter()
        .filter_map(|item| {
            let lurl = item.lyrics_url.as_deref()?;
            if !lurl.starts_with("https://") {
                return None;
            }
            let t_name = item.track_name.as_deref().or(item.song_name.as_deref()).unwrap_or("");
            let a_name = item.artist_name.as_deref().unwrap_or("");
            let t_sim = token_similarity(title, t_name);
            let a_sim = token_similarity(artist, a_name);
            if t_sim < 0.50 || (!artist_matches(artist, a_name) && a_sim < 0.35) {
                return None;
            }
            let mut sc = t_sim * 55.0 + a_sim * 35.0;
            if item.timing_type.as_deref().is_some_and(|t| t.eq_ignore_ascii_case("word")) {
                sc += 25.0;
            }
            if let Some(d) = item.duration.filter(|&d| d > 0 && dur_s > 0) {
                let diff = (d - dur_s).abs();
                if diff <= 2 { sc += 30.0; } else if diff <= 5 { sc += 14.0; } else if diff > 15 { sc -= 25.0; }
            }
            Some((sc, item))
        })
        .max_by(|a, b| a.0.total_cmp(&b.0))?
        .1;

    let ttml_resp = client.get(best.lyrics_url?).send().await.ok()?;
    if !ttml_resp.status().is_success() {
        return None;
    }
    let ttml_text = ttml_resp.text().await.ok()?;
    let dur_ms = best.duration.unwrap_or(dur_s) * 1_000;
    let track = parse_ttml(&ttml_text, "binimum", dur_ms)?;
    Some(Candidate { track, video_locked: false })
}

// ── Provider 3: NetEase Cloud Music (Word-by-Word YRC + Studio LRC) ─────────

#[derive(Deserialize)]
struct NetEaseSearchResp {
    result: Option<NetEaseSearchResult>,
}
#[derive(Deserialize)]
struct NetEaseSearchResult {
    #[serde(default)]
    songs: Vec<NetEaseSong>,
}
#[derive(Deserialize)]
struct NetEaseSong {
    id: u64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    dt: i64,
    #[serde(default)]
    ar: Vec<NetEaseArtist>,
}
#[derive(Deserialize)]
struct NetEaseArtist {
    #[serde(default)]
    name: String,
}
#[derive(Deserialize)]
struct NetEaseLyricResp {
    lrc: Option<NetEaseLyricBody>,
    yrc: Option<NetEaseLyricBody>,
}
#[derive(Deserialize)]
struct NetEaseLyricBody {
    lyric: Option<String>,
}

async fn fetch_netease(
    client: &reqwest::Client,
    title: &str,
    artist: &str,
    dur_s: i64,
) -> Option<Candidate> {
    let q = if artist.is_empty() {
        title.to_string()
    } else {
        format!("{artist} {title}")
    };
    let search_url = reqwest::Url::parse_with_params(
        "https://music.163.com/api/cloudsearch/pc",
        &[("s", q.as_str()), ("type", "1"), ("limit", "6")],
    )
    .ok()?;
    let resp = client
        .post(search_url)
        .header("Referer", "https://music.163.com/")
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = resp.bytes().await.ok()?;
    let parsed: NetEaseSearchResp = serde_json::from_slice(&bytes).ok()?;
    let songs = parsed.result?.songs;
    let best = songs
        .into_iter()
        .filter_map(|s| {
            let artists: String = s.ar.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(" ");
            let t_sim = token_similarity(title, &s.name);
            let a_sim = if artist.is_empty() { 0.5 } else { token_similarity(artist, &artists) };
            if t_sim < 0.35 || (!artist.is_empty() && a_sim < 0.25 && !artist_matches(artist, &artists)) {
                return None;
            }
            let mut sc = t_sim * 50.0 + a_sim * 35.0;
            if dur_s > 0 && s.dt > 0 {
                let diff = (s.dt as f64 / 1000.0 - dur_s as f64).abs();
                if diff <= 2.0 { sc += 30.0; } else if diff <= 5.0 { sc += 15.0; } else if diff > 15.0 { sc -= 20.0; }
            }
            Some((sc, s))
        })
        .max_by(|a, b| a.0.total_cmp(&b.0))?
        .1;

    let id_str = best.id.to_string();
    let lyr_url = reqwest::Url::parse_with_params(
        "https://music.163.com/api/song/lyric",
        &[("id", id_str.as_str()), ("lv", "1"), ("yv", "1"), ("tv", "-1")],
    )
    .ok()?;
    let r2 = client
        .get(lyr_url)
        .header("Referer", "https://music.163.com/")
        .send()
        .await
        .ok()?;
    if !r2.status().is_success() {
        return None;
    }
    let b2 = r2.bytes().await.ok()?;
    let lyr: NetEaseLyricResp = serde_json::from_slice(&b2).ok()?;
    let dur_ms = if best.dt > 0 { best.dt } else { dur_s * 1_000 };

    if let Some(yrc) = lyr.yrc.and_then(|y| y.lyric).filter(|s| !s.trim().is_empty()) {
        if let Some(track) = parse_yrc(&yrc, dur_ms) {
            return Some(Candidate { track, video_locked: false });
        }
    }
    if let Some(lrc) = lyr.lrc.and_then(|l| l.lyric).filter(|s| !s.trim().is_empty()) {
        if let Some(track) = parse_lrc(&lrc, "netease-lrc", dur_ms) {
            return Some(Candidate { track, video_locked: false });
        }
    }
    None
}

// ── Provider 4: LRCLIB ──────────────────────────────────────────────────────

#[derive(Deserialize)]
struct LrclibItem {
    #[serde(rename = "trackName", default)]
    track_name: String,
    #[serde(rename = "artistName", default)]
    artist_name: String,
    #[serde(rename = "syncedLyrics")]
    synced_lyrics: Option<String>,
    duration: Option<f64>,
    #[serde(default)]
    instrumental: bool,
}

async fn fetch_lrclib(
    client: &reqwest::Client,
    title: &str,
    artist: &str,
    dur_s: i64,
) -> Option<Candidate> {
    if !artist.is_empty() {
        let dur_str = dur_s.to_string();
        let mut params = vec![("track_name", title), ("artist_name", artist)];
        if dur_s > 0 {
            params.push(("duration", dur_str.as_str()));
        }
        if let Ok(url) = reqwest::Url::parse_with_params("https://lrclib.net/api/get", &params) {
            if let Ok(resp) = client.get(url).send().await {
                if resp.status().is_success() {
                    if let Ok(bytes) = resp.bytes().await {
                        if let Ok(item) = serde_json::from_slice::<LrclibItem>(&bytes) {
                            if !item.instrumental {
                                if let Some(raw) = item.synced_lyrics {
                                    let dur_ms = item
                                        .duration
                                        .map(|d| (d * 1000.0) as i64)
                                        .unwrap_or(dur_s * 1_000);
                                    if let Some(track) = parse_lrc(&raw, "lrclib", dur_ms) {
                                        return Some(Candidate { track, video_locked: false });
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let q = if artist.is_empty() {
        title.to_string()
    } else {
        format!("{artist} {title}")
    };
    let url = reqwest::Url::parse_with_params("https://lrclib.net/api/search", &[("q", q.as_str())]).ok()?;
    let resp = client.get(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = resp.bytes().await.ok()?;
    let items: Vec<LrclibItem> = serde_json::from_slice(&bytes).ok()?;
    let best = items
        .into_iter()
        .filter(|i| {
            !i.instrumental
                && i.synced_lyrics.as_deref().is_some_and(|s| !s.trim().is_empty())
                && token_similarity(title, &i.track_name) >= 0.35
                && (artist.is_empty()
                    || token_similarity(artist, &i.artist_name) >= 0.25
                    || artist_matches(artist, &i.artist_name))
        })
        .min_by_key(|i| {
            if dur_s > 0 {
                i.duration.map(|d| (d - dur_s as f64).abs() as i64).unwrap_or(999)
            } else {
                0
            }
        })?;
    let dur_ms = best.duration.map(|d| (d * 1000.0) as i64).unwrap_or(dur_s * 1_000);
    let track = parse_lrc(best.synced_lyrics.as_deref()?, "lrclib", dur_ms)?;
    Some(Candidate { track, video_locked: false })
}

// ── Provider 5: KuGou ───────────────────────────────────────────────────────

#[derive(Deserialize)]
struct KugouSearchResp {
    #[serde(default)]
    candidates: Vec<KugouCand>,
}
#[derive(Deserialize)]
struct KugouCand {
    id: String,
    accesskey: String,
    #[serde(default)]
    song: String,
    #[serde(default)]
    singer: String,
    #[serde(default)]
    duration: i64,
}
#[derive(Deserialize)]
struct KugouDlResp {
    content: Option<String>,
}

async fn fetch_kugou(
    client: &reqwest::Client,
    title: &str,
    artist: &str,
    dur_s: i64,
) -> Option<Candidate> {
    let kw = if artist.is_empty() {
        title.to_string()
    } else {
        format!("{artist} - {title}")
    };
    let dur_ms_str = (dur_s * 1_000).to_string();
    let mut params = vec![("ver", "1"), ("man", "yes"), ("client", "mobi"), ("keyword", kw.as_str())];
    if dur_s > 0 {
        params.push(("duration", dur_ms_str.as_str()));
    }
    let url = reqwest::Url::parse_with_params("https://krcs.kugou.com/search", &params).ok()?;
    let resp = client.get(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = resp.bytes().await.ok()?;
    let parsed: KugouSearchResp = serde_json::from_slice(&bytes).ok()?;
    let best = parsed
        .candidates
        .into_iter()
        .take(6)
        .filter_map(|c| {
            let t_sim = token_similarity(title, &c.song);
            let a_sim = if artist.is_empty() { 0.5 } else { token_similarity(artist, &c.singer) };
            if t_sim < 0.35 || (!artist.is_empty() && a_sim < 0.20 && !artist_matches(artist, &c.singer)) {
                return None;
            }
            let mut sc = t_sim * 40.0 + a_sim * 30.0;
            if dur_s > 0 && c.duration > 0 {
                let diff = (c.duration as f64 / 1000.0 - dur_s as f64).abs();
                if diff <= 2.0 { sc += 30.0; } else if diff <= 5.0 { sc += 15.0; } else if diff > 15.0 { sc -= 20.0; }
            }
            Some((sc, c))
        })
        .max_by(|a, b| a.0.total_cmp(&b.0))?
        .1;

    let dl_url = reqwest::Url::parse_with_params(
        "https://krcs.kugou.com/download",
        &[
            ("ver", "1"),
            ("client", "pc"),
            ("id", best.id.as_str()),
            ("accesskey", best.accesskey.as_str()),
            ("fmt", "lrc"),
            ("charset", "utf8"),
        ],
    )
    .ok()?;
    let r2 = client.get(dl_url).send().await.ok()?;
    if !r2.status().is_success() {
        return None;
    }
    let b2 = r2.bytes().await.ok()?;
    let dl: KugouDlResp = serde_json::from_slice(&b2).ok()?;
    let decoded = base64::engine::general_purpose::STANDARD.decode(dl.content?).ok()?;
    let raw_lrc = String::from_utf8_lossy(&decoded);
    let dur_ms = if best.duration > 0 { best.duration } else { dur_s * 1_000 };
    let track = parse_lrc(&raw_lrc, "kugou", dur_ms)?;
    Some(Candidate { track, video_locked: false })
}

// ── Provider 6: YouTube TimedText Captions / Transcriptions (srv3 XML) ──────

#[derive(Deserialize)]
struct YtPlayerResp {
    captions: Option<YtCaptions>,
}
#[derive(Deserialize)]
struct YtCaptions {
    #[serde(rename = "playerCaptionsTracklistRenderer")]
    renderer: Option<YtCaptionRenderer>,
}
#[derive(Deserialize)]
struct YtCaptionRenderer {
    #[serde(rename = "captionTracks", default)]
    tracks: Vec<YtCaptionTrack>,
}
#[derive(Deserialize)]
struct YtCaptionTrack {
    #[serde(rename = "baseUrl", default)]
    base_url: String,
    #[serde(rename = "languageCode", default)]
    language_code: String,
    kind: Option<String>,
}

async fn fetch_youtube_captions(
    client: &reqwest::Client,
    video_id: &str,
    dur_ms: i64,
) -> Option<Candidate> {
    let body = serde_json::json!({
        "videoId": video_id,
        "context": {
            "client": {
                "clientName": "ANDROID",
                "clientVersion": "20.10.38",
                "hl": "en",
                "gl": "US"
            }
        }
    });
    let yt_ua = "com.google.android.youtube/20.10.38 (Linux; U; Android 14)";
    let resp = client
        .post("https://www.youtube.com/youtubei/v1/player")
        .header("User-Agent", yt_ua)
        .header("Content-Type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = resp.bytes().await.ok()?;
    let parsed: YtPlayerResp = serde_json::from_slice(&bytes).ok()?;
    let tracks = parsed.captions?.renderer?.tracks;
    let chosen = tracks
        .into_iter()
        .filter(|t| !t.base_url.is_empty())
        .min_by_key(|t| {
            let is_asr = u8::from(t.kind.as_deref() == Some("asr"));
            let not_en = u8::from(!t.language_code.to_lowercase().starts_with("en"));
            (is_asr, not_en)
        })?;
    let is_manual = chosen.kind.as_deref() != Some("asr");
    let xml = client
        .get(&chosen.base_url)
        .header("User-Agent", yt_ua)
        .send()
        .await
        .ok()?
        .text()
        .await
        .ok()?;
    let source = if is_manual { "youtube-subs" } else { "youtube-captions" };
    let track = parse_youtube_xml(&xml, source, dur_ms)?;
    Some(Candidate { track, video_locked: true })
}

// ── Parsers: TTML, NetEase YRC, Standard/Enhanced LRC, YouTube TimedText ────

fn parse_ttml_time(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if let Some(ms) = s.strip_suffix("ms") {
        return ms.parse::<f64>().ok().map(|v| v.round() as i64);
    }
    if let Some(sec) = s.strip_suffix('s') {
        return sec.parse::<f64>().ok().map(|v| (v * 1000.0).round() as i64);
    }
    let parts: Vec<&str> = s.split(':').collect();
    match parts.as_slice() {
        [sec] => sec.parse::<f64>().ok().map(|v| (v * 1000.0).round() as i64),
        [min, sec] => {
            let m: i64 = min.parse().ok()?;
            let s: f64 = sec.parse().ok()?;
            Some(((m as f64) * 60.0 + s).mul_add(1000.0, 0.0).round() as i64)
        }
        [hr, min, sec] => {
            let h: i64 = hr.parse().ok()?;
            let m: i64 = min.parse().ok()?;
            let s: f64 = sec.parse().ok()?;
            Some(((h * 3600 + m * 60) as f64 + s).mul_add(1000.0, 0.0).round() as i64)
        }
        _ => None,
    }
}

fn parse_ttml(xml: &str, source: &str, fallback_dur_ms: i64) -> Option<LyricsTrack> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    let root = doc.root_element();
    let mut word_synced = root
        .attributes()
        .find(|a| a.name() == "timing")
        .is_some_and(|a| a.value().eq_ignore_ascii_case("word"));
    let mut dur_ms = fallback_dur_ms;
    let mut lines = Vec::new();

    for node in doc.descendants() {
        if node.tag_name().name() == "body" {
            if let Some(d) = node.attribute("dur").and_then(parse_ttml_time) {
                dur_ms = d;
            }
        }
        if node.tag_name().name() != "p" {
            continue;
        }
        let Some(p_begin) = node.attribute("begin").and_then(parse_ttml_time) else {
            continue;
        };
        let p_end = node.attribute("end").and_then(parse_ttml_time).unwrap_or(0);

        let mut merged_words: Vec<LyricWord> = Vec::new();
        let mut has_timed_spans = false;
        let mut need_new_word = true;

        for child in node.children() {
            if child.is_text() {
                if child.text().is_some_and(|t| t.chars().any(char::is_whitespace)) {
                    need_new_word = true;
                }
                continue;
            }
            if child.tag_name().name() != "span" {
                continue;
            }
            let role = child
                .attributes()
                .find(|a| a.name() == "role")
                .map(|a| a.value().to_ascii_lowercase());
            if matches!(role.as_deref(), Some("x-bg" | "x-translation" | "x-roman")) {
                continue;
            }
            let Some(s_begin) = child.attribute("begin").and_then(parse_ttml_time) else {
                continue;
            };
            let s_end = child
                .attribute("end")
                .and_then(parse_ttml_time)
                .unwrap_or(s_begin + 300);
            let raw_txt: String = child
                .descendants()
                .filter(|n| n.is_text())
                .filter_map(|n| n.text())
                .collect();
            if raw_txt.is_empty() {
                continue;
            }
            has_timed_spans = true;
            let starts_ws = raw_txt.chars().next().is_some_and(char::is_whitespace);
            let ends_ws = raw_txt.chars().last().is_some_and(char::is_whitespace);
            let piece = raw_txt.trim();
            if piece.is_empty() {
                need_new_word = true;
                continue;
            }
            if need_new_word || starts_ws || merged_words.is_empty() {
                merged_words.push(LyricWord {
                    start_ms: s_begin,
                    end_ms: s_end.max(s_begin + 50),
                    text: piece.to_string(),
                });
            } else if let Some(prev) = merged_words.last_mut() {
                prev.text.push_str(piece);
                prev.end_ms = prev.end_ms.max(s_end);
            }
            need_new_word = ends_ws;
        }

        if has_timed_spans && !merged_words.is_empty() {
            word_synced = true;
            let full = merged_words
                .iter()
                .map(|w| w.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            let end = if p_end > p_begin {
                p_end
            } else {
                merged_words.last().map_or(p_begin + 1_500, |w| w.end_ms)
            };
            lines.push(LyricLine {
                start_ms: p_begin,
                end_ms: end,
                text: full,
                words: merged_words,
            });
        } else {
            let mut parts = String::new();
            for child in node.children() {
                if let Some(t) = child.text() {
                    parts.push_str(t);
                } else if child.tag_name().name() == "span" {
                    let role = child
                        .attributes()
                        .find(|a| a.name() == "role")
                        .map(|a| a.value().to_ascii_lowercase());
                    if !matches!(role.as_deref(), Some("x-bg" | "x-translation" | "x-roman")) {
                        for n in child.descendants().filter(|n| n.is_text()) {
                            if let Some(t) = n.text() {
                                parts.push_str(t);
                            }
                        }
                    }
                }
            }
            let full = parts.split_whitespace().collect::<Vec<_>>().join(" ");
            if !full.is_empty() {
                lines.push(LyricLine {
                    start_ms: p_begin,
                    end_ms: p_end,
                    text: full,
                    words: Vec::new(),
                });
            }
        }
    }

    if lines.len() < 3 {
        return None;
    }
    let track = LyricsTrack {
        source: source.to_string(),
        synced: true,
        word_synced,
        offset_ms: 0,
        duration_ms: dur_ms,
        lines,
    }
    .normalize();
    (!track.is_empty()).then_some(track)
}

fn parse_yrc(yrc: &str, dur_ms: i64) -> Option<LyricsTrack> {
    let mut lines = Vec::new();
    for raw_line in yrc.lines() {
        let s = raw_line.trim();
        if !s.starts_with('[') {
            continue;
        }
        let Some(close) = s.find(']') else { continue };
        let header = &s[1..close];
        let Some((st_s, du_s)) = header.split_once(',') else { continue };
        let (Ok(l_start), Ok(l_dur)) = (st_s.parse::<i64>(), du_s.parse::<i64>()) else {
            continue;
        };
        let mut rest = &s[close + 1..];
        let mut merged: Vec<LyricWord> = Vec::new();
        let mut need_new_word = true;

        while let Some(open) = rest.find('(') {
            let after_open = &rest[open + 1..];
            let Some(cp) = after_open.find(')') else { break };
            let nums: Vec<&str> = after_open[..cp].split(',').collect();
            let text_start = &after_open[cp + 1..];
            let next_paren = text_start.find('(').unwrap_or(text_start.len());
            let raw_tok = &text_start[..next_paren];
            rest = &text_start[next_paren..];

            if nums.len() >= 2 {
                if let (Ok(ws), Ok(wd)) = (nums[0].parse::<i64>(), nums[1].parse::<i64>()) {
                    let starts_ws = raw_tok.chars().next().is_some_and(char::is_whitespace);
                    let ends_ws = raw_tok.chars().last().is_some_and(char::is_whitespace);
                    let piece = raw_tok.trim();
                    if piece.is_empty() {
                        need_new_word = true;
                        continue;
                    }
                    let we = (ws + wd).max(ws + 50);
                    if need_new_word || starts_ws || merged.is_empty() {
                        merged.push(LyricWord {
                            start_ms: ws,
                            end_ms: we,
                            text: piece.to_string(),
                        });
                    } else if let Some(prev) = merged.last_mut() {
                        prev.text.push_str(piece);
                        prev.end_ms = prev.end_ms.max(we);
                    }
                    need_new_word = ends_ws;
                }
            }
        }
        let full = merged
            .iter()
            .map(|w| w.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        if !full.is_empty() && !is_noise_or_credit(&full, l_start) {
            lines.push(LyricLine {
                start_ms: l_start,
                end_ms: l_start + l_dur,
                text: full,
                words: merged,
            });
        }
    }
    if lines.len() < 4 {
        return None;
    }
    let track = LyricsTrack {
        source: "netease-yrc".to_string(),
        synced: true,
        word_synced: true,
        offset_ms: 0,
        duration_ms: dur_ms,
        lines,
    }
    .normalize();
    (!track.is_empty()).then_some(track)
}

fn parse_youtube_xml(xml: &str, source: &str, dur_ms: i64) -> Option<LyricsTrack> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    let mut lines = Vec::new();
    let mut any_word_ts = false;

    for node in doc.descendants() {
        if node.tag_name().name() == "p" {
            let Some(t_start) = node.attribute("t").and_then(|v| v.parse::<i64>().ok()) else {
                continue;
            };
            let d_dur = node
                .attribute("d")
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(3_000);
            let segs: Vec<roxmltree::Node> =
                node.children().filter(|c| c.tag_name().name() == "s").collect();
            let mut words = Vec::new();
            let full = if !segs.is_empty() {
                let has_offsets = segs.iter().any(|s| s.attribute("t").is_some());
                let mut parts = Vec::new();
                for (idx, s) in segs.iter().enumerate() {
                    let tok = s
                        .text()
                        .unwrap_or("")
                        .replace('\n', " ")
                        .trim()
                        .to_string();
                    if tok.is_empty() || tok == "♪" || tok == "♫" {
                        continue;
                    }
                    parts.push(tok.clone());
                    if has_offsets {
                        any_word_ts = true;
                        let off = s
                            .attribute("t")
                            .and_then(|v| v.parse::<i64>().ok())
                            .unwrap_or(0);
                        let ws = t_start + off;
                        let nxt_off = segs[idx + 1..]
                            .iter()
                            .find_map(|n| n.attribute("t").and_then(|v| v.parse::<i64>().ok()));
                        let we = nxt_off.map_or(t_start + d_dur, |o| t_start + o);
                        for sub in tok.split_whitespace() {
                            words.push(LyricWord {
                                start_ms: ws,
                                end_ms: we.max(ws + 80),
                                text: sub.to_string(),
                            });
                        }
                    }
                }
                parts.join(" ")
            } else {
                node.descendants()
                    .filter(|n| n.is_text())
                    .filter_map(|n| n.text())
                    .collect::<String>()
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            let clean = full.trim_matches(['♪', '♫', ' ']).trim();
            if clean.is_empty() || clean.starts_with('[') && clean.ends_with(']') {
                continue;
            }
            lines.push(LyricLine {
                start_ms: t_start,
                end_ms: t_start + d_dur,
                text: clean.to_string(),
                words: if any_word_ts { words } else { Vec::new() },
            });
        }
    }

    // Classic <transcript><text start="sec" dur="sec"> fallback.
    if lines.is_empty() {
        for node in doc.descendants() {
            if node.tag_name().name() != "text" {
                continue;
            }
            let Some(st) = node.attribute("start").and_then(|v| v.parse::<f64>().ok()) else {
                continue;
            };
            let du = node
                .attribute("dur")
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or(3.0);
            let full = node
                .text()
                .unwrap_or("")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let clean = full.trim_matches(['♪', '♫', ' ']).trim();
            if clean.is_empty() || clean.starts_with('[') && clean.ends_with(']') {
                continue;
            }
            let t_start = (st * 1000.0).round() as i64;
            lines.push(LyricLine {
                start_ms: t_start,
                end_ms: t_start + (du * 1000.0).round() as i64,
                text: clean.to_string(),
                words: Vec::new(),
            });
        }
    }

    if lines.len() < 4 {
        return None;
    }
    let track = LyricsTrack {
        source: source.to_string(),
        synced: true,
        word_synced: any_word_ts,
        offset_ms: 0,
        duration_ms: dur_ms,
        lines,
    }
    .normalize();
    (!track.is_empty()).then_some(track)
}

fn parse_lrc(raw: &str, source: &str, duration_ms: i64) -> Option<LyricsTrack> {
    let mut lines = Vec::new();
    for line in raw.lines() {
        let mut rest = line.trim();
        if rest.is_empty() {
            continue;
        }
        let mut stamps = Vec::new();
        while rest.starts_with('[') {
            let Some(close) = rest.find(']') else { break };
            let tag = &rest[1..close];
            if let Some(ms) = parse_lrc_stamp(tag) {
                stamps.push(ms);
                rest = &rest[close + 1..];
            } else {
                break;
            }
        }
        let text = rest.trim();
        if stamps.is_empty() || text.is_empty() {
            continue;
        }
        for ts in stamps {
            lines.push(LyricLine {
                start_ms: ts,
                end_ms: 0,
                text: text.to_string(),
                words: Vec::new(),
            });
        }
    }
    if lines.len() < 3 {
        return None;
    }
    let track = LyricsTrack {
        source: source.to_string(),
        synced: true,
        word_synced: false,
        offset_ms: 0,
        duration_ms,
        lines,
    }
    .normalize();
    (!track.is_empty()).then_some(track)
}

fn parse_lrc_stamp(tag: &str) -> Option<i64> {
    let (min_s, sec_part) = tag.split_once(':')?;
    let mins: i64 = min_s.parse().ok()?;
    let (sec_s, frac_s) = sec_part
        .split_once('.')
        .or_else(|| sec_part.split_once(':'))
        .unwrap_or((sec_part, "0"));
    let secs: i64 = sec_s.parse().ok()?;
    let frac: i64 = match frac_s.len() {
        0 => 0,
        1 => frac_s.parse::<i64>().ok()? * 100,
        2 => frac_s.parse::<i64>().ok()? * 10,
        _ => frac_s[..3].parse::<i64>().ok()?,
    };
    Some((mins * 60 + secs) * 1000 + frac)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_words_splits_long_line_cleanly() {
        let words = synthesize_words(
            "We're one in the river and one again after the fall",
            0,
            6000,
        );
        let chunks = chunk_words(&words, 24);
        assert!(chunks.len() >= 2);
        assert_eq!(chunks.first().unwrap().0, 0);
        assert_eq!(chunks.last().unwrap().1, words.len());
    }

    #[test]
    fn panel_cue_switches_from_title_to_phrase_and_word() {
        let track = LyricsTrack {
            source: "betterlyrics".into(),
            synced: true,
            word_synced: true,
            offset_ms: 0,
            duration_ms: 10_000,
            lines: vec![LyricLine {
                start_ms: 1000,
                end_ms: 4000,
                text: "Life is a waterfall".into(),
                words: vec![
                    LyricWord { start_ms: 1000, end_ms: 1700, text: "Life".into() },
                    LyricWord { start_ms: 1700, end_ms: 2100, text: "is".into() },
                    LyricWord { start_ms: 2100, end_ms: 2400, text: "a".into() },
                    LyricWord { start_ms: 2400, end_ms: 4000, text: "waterfall".into() },
                ],
            }],
        };
        assert_eq!(track.panel_cue(200, 0, LyricsMode::Phrases, 200.0), PanelLyricCue::None);
        assert_eq!(
            track.panel_cue(2500, 0, LyricsMode::Words, 200.0),
            PanelLyricCue::Word { word: "waterfall".into() }
        );
        assert_eq!(
            track.panel_cue(2500, 0, LyricsMode::Phrases, 200.0),
            PanelLyricCue::Phrase {
                words: vec!["Life".into(), "is".into(), "a".into(), "waterfall".into()],
                active_idx: 3,
            }
        );
    }

    #[test]
    fn ttml_merges_syllables_without_spaces() {
        let xml = r#"<tt xmlns="http://www.w3.org/ns/ttml" xmlns:itunes="http://music.apple.com/lyric-ttml-internal" itunes:timing="Word"><body dur="3:55.000"><div>
            <p begin="1.000" end="2.000"><span begin="1.000" end="1.300">f</span><span begin="1.300" end="1.600">a</span><span begin="1.600" end="2.000">ll</span></p>
            <p begin="3.000" end="4.000"><span begin="3.000" end="3.500">one</span> <span begin="3.500" end="4.000">two</span></p>
            <p begin="5.000" end="6.000"><span begin="5.000" end="6.000">three</span></p>
        </div></body></tt>"#;
        let track = parse_ttml(xml, "betterlyrics", 0).unwrap();
        assert!(track.word_synced);
        assert_eq!(track.lines[0].text, "fall");
        assert_eq!(track.lines[0].words.len(), 1);
        assert_eq!(track.lines[1].text, "one two");
        assert_eq!(track.lines[1].words.len(), 2);
    }
}
