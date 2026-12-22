//! Gemini TTS synthesis (with key rotation, cleaning, and chime prepend), audio pronunciation
//! auditing, and declarative slide-deck video + SRT assembly.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::error::{Result, VideoCurationError};
use crate::ffmpeg_ops::{
    clean_tts_audio, concat_videos, generate_chime_wav, probe_media, render_slide_clip,
    ConcatClipSpec, RotationFix, DEFAULT_TARGET_LUFS,
};
use crate::srt::{merge_chunk_cues, parse_srt, write_srt, SubtitleChunk, SubtitleChunkItem};

pub const DEFAULT_TTS_MODEL: &str = "gemini-3.8-flash-tts";
pub const DEFAULT_AUDIT_MODEL: &str = "gemini-3-flash-preview";
pub const DEFAULT_TTS_LANG: &str = "kn-IN";
pub const DEFAULT_TTS_VOICE: &str = "Sadaltager";
pub const SAMPLE_RATE_24K: u32 = 24_000;
pub const DEFAULT_TOKENS_REL: &str = "gitland/vvasuki-git/sysconf/kunchikA/tokens.toml";

const LOW_PRIORITY_KEYS: &[&str] = &[
    "gemini_friends.dokania_mohit_3",
    "gemini_friends.vidyAdhara_1",
    "gemini.dokania_mohita_pro",
];

#[derive(Debug, Clone)]
pub struct GeminiKey {
    pub name: String,
    pub key: String,
}

pub fn default_tokens_path() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    home.join(DEFAULT_TOKENS_REL)
}

pub fn load_gemini_keys_from_str(toml_str: &str) -> Result<Vec<GeminiKey>> {
    let val: toml::Value = toml::from_str(toml_str)
        .map_err(|e| VideoCurationError::InvalidInput(format!("Invalid tokens.toml: {e}")))?;
    let mut keys = Vec::new();
    for group in ["gemini", "gemini_friends"] {
        if let Some(tbl) = val.get(group).and_then(|v| v.as_table()) {
            for (k, entry) in tbl {
                let Some(et) = entry.as_table() else {
                    continue;
                };
                let status = et.get("status").and_then(|v| v.as_str()).unwrap_or("");
                if status.contains("DEAD") {
                    continue;
                }
                if let Some(api_key) = et.get("key").and_then(|v| v.as_str()) {
                    if !api_key.trim().is_empty() {
                        keys.push(GeminiKey {
                            name: format!("{group}.{k}"),
                            key: api_key.trim().to_string(),
                        });
                    }
                }
            }
        }
    }
    keys.sort_by(|a, b| {
        let pa = LOW_PRIORITY_KEYS.contains(&a.name.as_str());
        let pb = LOW_PRIORITY_KEYS.contains(&b.name.as_str());
        pa.cmp(&pb).then_with(|| a.name.cmp(&b.name))
    });
    Ok(keys)
}

pub fn load_gemini_keys(tokens_path: Option<&Path>) -> Result<Vec<GeminiKey>> {
    let mut out = Vec::new();
    if let Ok(env_key) = std::env::var("GEMINI_API_KEY") {
        if !env_key.trim().is_empty() {
            out.push(GeminiKey {
                name: "env.GEMINI_API_KEY".into(),
                key: env_key.trim().to_string(),
            });
        }
    }
    let path = tokens_path
        .map(PathBuf::from)
        .unwrap_or_else(default_tokens_path);
    if path.exists() {
        let raw = fs::read_to_string(&path)?;
        out.extend(load_gemini_keys_from_str(&raw)?);
    }
    if out.is_empty() {
        return Err(VideoCurationError::InvalidInput(format!(
            "No usable Gemini API keys found (checked GEMINI_API_KEY and {})",
            path.display()
        )));
    }
    Ok(out)
}

/// Read a 16-bit mono 24 kHz PCM WAV (`RIFF` container), ignoring trailing non-`data` metadata chunks.
pub fn read_pcm16_mono_24k(path: &Path) -> Result<Vec<i16>> {
    let bytes = fs::read(path)?;
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(VideoCurationError::InvalidInput(format!(
            "{} is not a RIFF/WAVE file",
            path.display()
        )));
    }
    let mut pos = 12usize;
    let mut channels = None;
    let mut sample_rate = None;
    let mut bits_per_sample = None;
    let mut data_slice: Option<&[u8]> = None;

    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        pos += 8;
        let end = pos.saturating_add(size).min(bytes.len());
        if id == b"fmt " && end - pos >= 16 {
            let fmt = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]);
            if fmt != 1 {
                return Err(VideoCurationError::InvalidInput(format!(
                    "{} is not uncompressed PCM (format={fmt})",
                    path.display()
                )));
            }
            channels = Some(u16::from_le_bytes([bytes[pos + 2], bytes[pos + 3]]));
            sample_rate = Some(u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()));
            bits_per_sample = Some(u16::from_le_bytes([bytes[pos + 14], bytes[pos + 15]]));
        } else if id == b"data" {
            data_slice = Some(&bytes[pos..end]);
        }
        pos = end + (size % 2);
    }

    if channels != Some(1) || sample_rate != Some(SAMPLE_RATE_24K) || bits_per_sample != Some(16) {
        return Err(VideoCurationError::InvalidInput(format!(
            "{} must be 24kHz mono 16-bit PCM (got ch={channels:?}, sr={sample_rate:?}, bps={bits_per_sample:?})",
            path.display()
        )));
    }
    let data = data_slice.ok_or_else(|| {
        VideoCurationError::InvalidInput(format!("{} has no data chunk", path.display()))
    })?;
    let mut samples = Vec::with_capacity(data.len() / 2);
    for pair in data.chunks_exact(2) {
        samples.push(i16::from_le_bytes([pair[0], pair[1]]));
    }
    Ok(samples)
}

pub fn write_pcm16_mono_24k(path: &Path, samples: &[i16]) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let data_len = (samples.len() * 2) as u32;
    let riff_len = 36u32 + data_len;
    let byte_rate = SAMPLE_RATE_24K * 2;
    let mut wav = Vec::with_capacity(44 + data_len as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&riff_len.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&SAMPLE_RATE_24K.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        wav.extend_from_slice(&s.to_le_bytes());
    }
    fs::write(path, wav)?;
    Ok(())
}

/// Prepend `[lead_ms silence] + [chime_wav] + [gap_ms silence]` before `speech_wav` and write to `out_wav`.
pub fn prepend_chime_to_wav(
    speech_wav: &Path,
    chime_wav: &Path,
    out_wav: &Path,
    lead_ms: u32,
    gap_ms: u32,
) -> Result<()> {
    let chime = read_pcm16_mono_24k(chime_wav)?;
    let speech = read_pcm16_mono_24k(speech_wav)?;
    let lead_n = ((SAMPLE_RATE_24K as u64 * lead_ms as u64) / 1000) as usize;
    let gap_n = ((SAMPLE_RATE_24K as u64 * gap_ms as u64) / 1000) as usize;
    let mut combined = Vec::with_capacity(lead_n + chime.len() + gap_n + speech.len());
    combined.resize(lead_n, 0i16);
    combined.extend_from_slice(&chime);
    combined.resize(combined.len() + gap_n, 0i16);
    combined.extend_from_slice(&speech);
    write_pcm16_mono_24k(out_wav, &combined)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccentCheckResult {
    pub accent: String,
    pub indianness: u8,
    #[serde(default)]
    pub butchered: Vec<String>,
}

pub async fn check_wav_indian_accent(
    wav_path: &Path,
    tokens_path: Option<&Path>,
) -> Result<AccentCheckResult> {
    let prompt = "Evaluate ONLY the speaker's English accent and cadence (ignoring topic/vocabulary) plus Sanskrit/Tamil pronunciation. Check specifically for Hindi-style schwa deletion on Sanskrit words (e.g. 'Math' instead of 'Matha', 'Anushthan' instead of 'Anushthana', 'Dashavatar' instead of 'Dashavatara'). Return ONLY strict JSON (no markdown fences): {\"accent\": \"indian\" or \"american\" or \"other\", \"indianness\": <integer 1-10 where 1=American/Western English and 9-10=clear Indian English>, \"butchered\": [<any mispronounced, Americanized, or schwa-elided English or Sanskrit/Tamil words>]}.";
    let (reply, _) = audit_audio_pronunciation(&AudioAuditOptions {
        input: wav_path.to_path_buf(),
        model: DEFAULT_AUDIT_MODEL.into(),
        prompt: prompt.into(),
        tokens_path: tokens_path.map(PathBuf::from),
    })
    .await?;
    let trimmed = reply.trim();
    let start = trimmed.find('{').unwrap_or(0);
    let end = trimmed.rfind('}').map(|i| i + 1).unwrap_or(trimmed.len());
    let parsed: AccentCheckResult = serde_json::from_str(&trimmed[start..end]).map_err(|e| {
        VideoCurationError::ExternalTool(format!("Bad accent check JSON {trimmed:?}: {e}"))
    })?;
    Ok(parsed)
}

#[derive(Debug, Clone)]
pub struct TtsGenOptions {
    pub text: String,
    pub output: PathBuf,
    pub model: String,
    pub language_code: String,
    pub voice_name: String,
    pub with_chime: bool,
    pub chime_wav: Option<PathBuf>,
    pub lead_ms: u32,
    pub gap_ms: u32,
    pub fade_ms: u32,
    pub silence_db: f64,
    pub verify_accent: bool,
    pub max_attempts: usize,
    pub tokens_path: Option<PathBuf>,
}

impl Default for TtsGenOptions {
    fn default() -> Self {
        Self {
            text: String::new(),
            output: PathBuf::new(),
            model: DEFAULT_TTS_MODEL.into(),
            language_code: DEFAULT_TTS_LANG.into(),
            voice_name: DEFAULT_TTS_VOICE.into(),
            with_chime: false,
            chime_wav: None,
            lead_ms: 30,
            gap_ms: 60,
            fade_ms: 15,
            silence_db: -42.0,
            verify_accent: false,
            max_attempts: 5,
            tokens_path: None,
        }
    }
}

pub async fn call_gemini_tts(
    client: &reqwest::Client,
    keys: &[GeminiKey],
    model: &str,
    language_code: &str,
    voice_name: &str,
    text: &str,
) -> Result<(Vec<u8>, String)> {
    let body = json!({
        "contents": [{
            "parts": [{ "text": text }]
        }],
        "generationConfig": {
            "responseModalities": ["AUDIO"],
            "speechConfig": {
                "languageCode": language_code,
                "voiceConfig": {
                    "prebuiltVoiceConfig": {
                        "voiceName": voice_name
                    }
                }
            }
        }
    });

    let mut errors = Vec::new();
    for k in keys {
        let url = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent?key={}",
            k.key
        );
        for transient_try in 0..2 {
            match client.post(&url).json(&body).send().await {
                Ok(resp) => {
                    let status = resp.status();
                    let txt = resp.text().await.unwrap_or_default();
                    if status.as_u16() == 503 && transient_try == 0 {
                        tokio::time::sleep(Duration::from_secs(3)).await;
                        continue;
                    }
                    if !status.is_success() {
                        errors.push(format!("{}: HTTP {status}: {}", k.name, &txt[..txt.len().min(160)]));
                        break;
                    }
                    let val: serde_json::Value = match serde_json::from_str(&txt) {
                        Ok(v) => v,
                        Err(e) => {
                            errors.push(format!("{}: bad JSON: {e}", k.name));
                            break;
                        }
                    };
                    let b64 = val
                        .pointer("/candidates/0/content/parts/0/inlineData/data")
                        .and_then(|v| v.as_str());
                    let Some(b64_str) = b64 else {
                        errors.push(format!("{}: missing inlineData audio in response", k.name));
                        break;
                    };
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(b64_str.trim())
                        .map_err(|e| VideoCurationError::ExternalTool(format!("Base64 audio decode: {e}")))?;
                    return Ok((bytes, k.name.clone()));
                }
                Err(e) => {
                    errors.push(format!("{}: request error: {e}", k.name));
                    break;
                }
            }
        }
    }
    Err(VideoCurationError::ExternalTool(format!(
        "All {} Gemini key(s) failed for TTS: {}",
        keys.len(),
        errors.join(" | ")
    )))
}

pub async fn synthesize_gemini_tts(opts: &TtsGenOptions) -> Result<String> {
    if opts.text.trim().is_empty() {
        return Err(VideoCurationError::InvalidInput("TTS text must not be empty".into()));
    }
    let keys = load_gemini_keys(opts.tokens_path.as_deref())?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(90))
        .build()
        .map_err(|e| VideoCurationError::ExternalTool(format!("HTTP client init: {e}")))?;

    if let Some(parent) = opts.output.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let attempts = if opts.verify_accent { opts.max_attempts.max(1) } else { 1 };
    let mut last_key = String::new();
    let raw_path = opts.output.with_extension("tts_raw.bin");
    let clean_path = opts.output.with_extension("tts_clean.wav");
    let best_path = opts.output.with_extension("tts_best.wav");
    let mut best_score: Option<(usize, i32)> = None; // (butchered_len, -indianness_if_indian)

    for attempt in 1..=attempts {
        let (raw_bytes, key_used) = call_gemini_tts(
            &client,
            &keys,
            &opts.model,
            &opts.language_code,
            &opts.voice_name,
            &opts.text,
        )
        .await?;
        last_key = key_used;

        fs::write(&raw_path, &raw_bytes)?;
        clean_tts_audio(&raw_path, &clean_path, opts.fade_ms, opts.silence_db)?;
        let _ = fs::remove_file(&raw_path);

        if opts.verify_accent {
            match check_wav_indian_accent(&clean_path, opts.tokens_path.as_deref()).await {
                Ok(chk) => {
                    let is_indian = chk.accent.eq_ignore_ascii_case("indian");
                    let ok = is_indian && chk.indianness >= 8 && chk.butchered.is_empty();
                    let score = (
                        if is_indian { 0usize } else { 100usize } + chk.butchered.len(),
                        -(chk.indianness as i32),
                    );
                    if best_score.map(|b| score < b).unwrap_or(true) {
                        best_score = Some(score);
                        let _ = fs::copy(&clean_path, &best_path);
                    }
                    if ok {
                        break;
                    }
                    eprintln!(
                        "[tts-gen] attempt {attempt}/{attempts} got accent={} indianness={} butchered={:?}; {}",
                        chk.accent,
                        chk.indianness,
                        chk.butchered,
                        if attempt < attempts { "retrying..." } else { "using best candidate" }
                    );
                    continue;
                }
                Err(e) => {
                    eprintln!("[tts-gen] accent check warning on attempt {attempt}: {e}");
                    break;
                }
            }
        }
        break;
    }
    if best_path.exists() {
        let _ = fs::rename(&best_path, &clean_path);
    }

    if opts.with_chime {
        let chime_path = match &opts.chime_wav {
            Some(p) => {
                if !p.exists() {
                    generate_chime_wav(p, 0.28, SAMPLE_RATE_24K)?;
                }
                p.clone()
            }
            None => {
                let p = opts.output.with_extension("chime.tmp.wav");
                generate_chime_wav(&p, 0.28, SAMPLE_RATE_24K)?;
                p
            }
        };
        prepend_chime_to_wav(&clean_path, &chime_path, &opts.output, opts.lead_ms, opts.gap_ms)?;
        let _ = fs::remove_file(&clean_path);
        if opts.chime_wav.is_none() {
            let _ = fs::remove_file(&chime_path);
        }
    } else {
        fs::rename(&clean_path, &opts.output)?;
    }

    Ok(last_key)
}

#[derive(Debug, Clone)]
pub struct AudioAuditOptions {
    pub input: PathBuf,
    pub model: String,
    pub prompt: String,
    pub tokens_path: Option<PathBuf>,
}

pub async fn audit_audio_pronunciation(opts: &AudioAuditOptions) -> Result<(String, String)> {
    let ext = opts
        .input
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let (audio_bytes, mime_type, temp_mp3) = if matches!(ext.as_str(), "mp3" | "wav" | "ogg") {
        let bytes = fs::read(&opts.input)?;
        let mt = match ext.as_str() {
            "mp3" => "audio/mp3",
            "wav" => "audio/wav",
            _ => "audio/ogg",
        };
        (bytes, mt.to_string(), None)
    } else {
        let tmp = std::env::temp_dir().join(format!("vc_audit_{}.mp3", std::process::id()));
        let out = std::process::Command::new("ffmpeg")
            .args(["-y", "-v", "error", "-i"])
            .arg(&opts.input)
            .args(["-vn", "-ac", "1", "-ar", "16000", "-b:a", "48k"])
            .arg(&tmp)
            .output()?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(VideoCurationError::ExternalTool(format!(
                "ffmpeg audio extract failed: {err}"
            )));
        }
        let bytes = fs::read(&tmp)?;
        (bytes, "audio/mp3".to_string(), Some(tmp))
    };
    if let Some(t) = temp_mp3 {
        let _ = fs::remove_file(t);
    }

    let keys = load_gemini_keys(opts.tokens_path.as_deref())?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|e| VideoCurationError::ExternalTool(format!("HTTP client init: {e}")))?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&audio_bytes);
    let body = json!({
        "contents": [{
            "parts": [
                {
                    "inlineData": {
                        "mimeType": mime_type,
                        "data": b64
                    }
                },
                { "text": opts.prompt }
            ]
        }]
    });

    let mut errors = Vec::new();
    for k in &keys {
        let url = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent?key={}",
            opts.model, k.key
        );
        match client.post(&url).json(&body).send().await {
            Ok(resp) => {
                let status = resp.status();
                let txt = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    errors.push(format!("{}: HTTP {status}: {}", k.name, &txt[..txt.len().min(160)]));
                    continue;
                }
                let val: serde_json::Value = serde_json::from_str(&txt)?;
                let reply = val
                    .pointer("/candidates/0/content/parts/0/text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if !reply.trim().is_empty() {
                    return Ok((reply, k.name.clone()));
                }
                errors.push(format!("{}: empty text response", k.name));
            }
            Err(e) => errors.push(format!("{}: {e}", k.name)),
        }
    }
    Err(VideoCurationError::ExternalTool(format!(
        "All {} Gemini key(s) failed for audio audit: {}",
        keys.len(),
        errors.join(" | ")
    )))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DeckCaptionSpec {
    /// Simple text string (auto-allocated evenly over the slide speech window).
    Plain(String),
    /// Fractional span `[0.0..1.0]` inside the slide speech window.
    Fractional {
        start_frac: f64,
        end_frac: f64,
        text: String,
    },
    /// Explicit seconds inside the slide clip.
    Explicit(SubtitleChunkItem),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DeckItem {
    Slide {
        id: String,
        image: PathBuf,
        #[serde(default)]
        tts_text: Option<String>,
        #[serde(default)]
        audio: Option<PathBuf>,
        #[serde(default)]
        duration: Option<f64>,
        #[serde(default)]
        atempo: Option<f64>,
        #[serde(default)]
        with_chime: Option<bool>,
        #[serde(default)]
        captions: Vec<DeckCaptionSpec>,
    },
    VideoClip {
        id: String,
        path: PathBuf,
        #[serde(default)]
        rotation: Option<String>,
        #[serde(default)]
        items: Vec<SubtitleChunkItem>,
    },
}

fn default_w() -> u32 {
    1280
}
fn default_h() -> u32 {
    720
}
fn default_fps() -> u32 {
    30
}
fn default_crf() -> u8 {
    20
}
fn default_lufs() -> f64 {
    DEFAULT_TARGET_LUFS
}
fn default_true() -> bool {
    true
}
fn default_model() -> String {
    DEFAULT_TTS_MODEL.into()
}
fn default_lang() -> String {
    DEFAULT_TTS_LANG.into()
}
fn default_voice() -> String {
    DEFAULT_TTS_VOICE.into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeckManifest {
    #[serde(default = "default_w")]
    pub width: u32,
    #[serde(default = "default_h")]
    pub height: u32,
    #[serde(default = "default_fps")]
    pub fps: u32,
    #[serde(default = "default_crf")]
    pub crf: u8,
    #[serde(default = "default_lufs")]
    pub target_lufs: f64,
    #[serde(default = "default_true")]
    pub with_chime: bool,
    #[serde(default = "default_true")]
    pub verify_accent: bool,
    #[serde(default = "default_model")]
    pub model: String,
    #[serde(default = "default_lang")]
    pub language_code: String,
    #[serde(default = "default_voice")]
    pub voice_name: String,
    pub slides: Vec<DeckItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChapterEntry {
    pub timestamp: String,
    pub offset_secs: f64,
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeckBuildSummary {
    pub output_mp4: PathBuf,
    pub output_srt: Option<PathBuf>,
    pub total_duration_secs: f64,
    pub srt_cues: usize,
    pub chapters: Vec<ChapterEntry>,
}

pub fn expand_caption_specs(
    specs: &[DeckCaptionSpec],
    lead_secs: f64,
    clip_dur_secs: f64,
) -> Vec<SubtitleChunkItem> {
    if specs.is_empty() {
        return Vec::new();
    }
    let avail_start = lead_secs.min((clip_dur_secs - 0.2).max(0.0));
    let avail_end = (clip_dur_secs - 0.15).max(avail_start + 0.2);
    let span = (avail_end - avail_start).max(0.2);
    let plain_count = specs
        .iter()
        .filter(|s| matches!(s, DeckCaptionSpec::Plain(_)))
        .count();
    let mut plain_idx = 0usize;
    let mut items = Vec::with_capacity(specs.len());

    for spec in specs {
        match spec {
            DeckCaptionSpec::Plain(txt) => {
                let n = plain_count.max(1) as f64;
                let f0 = (plain_idx as f64) / n;
                let f1 = ((plain_idx + 1) as f64) / n;
                plain_idx += 1;
                items.push(SubtitleChunkItem {
                    start_sec: avail_start + f0 * span,
                    end_sec: avail_start + f1 * span,
                    speaker: String::new(),
                    transcript: String::new(),
                    english: txt.clone(),
                });
            }
            DeckCaptionSpec::Fractional {
                start_frac,
                end_frac,
                text,
            } => {
                items.push(SubtitleChunkItem {
                    start_sec: avail_start + start_frac.clamp(0.0, 1.0) * span,
                    end_sec: avail_start + end_frac.clamp(0.0, 1.0) * span,
                    speaker: String::new(),
                    transcript: String::new(),
                    english: text.clone(),
                });
            }
            DeckCaptionSpec::Explicit(it) => items.push(it.clone()),
        }
    }
    items
}

fn format_mmss(secs: f64) -> String {
    let total = secs.round().max(0.0) as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

fn file_mtime(p: &Path) -> Option<std::time::SystemTime> {
    fs::metadata(p).ok().and_then(|m| m.modified().ok())
}

pub async fn build_deck(
    manifest_path: &Path,
    work_dir: &Path,
    output_mp4: &Path,
    output_srt: Option<&Path>,
    tokens_path: Option<&Path>,
    force_tts: bool,
) -> Result<DeckBuildSummary> {
    let raw = fs::read_to_string(manifest_path)?;
    let manifest: DeckManifest = serde_json::from_str(&raw)?;
    let tts_dir = work_dir.join("tts");
    let clips_dir = work_dir.join("clips");
    fs::create_dir_all(&tts_dir)?;
    fs::create_dir_all(&clips_dir)?;

    let chime_wav = tts_dir.join("chime.wav");
    if manifest.with_chime && !chime_wav.exists() {
        generate_chime_wav(&chime_wav, 0.28, SAMPLE_RATE_24K)?;
    }

    let mut clip_specs = Vec::with_capacity(manifest.slides.len());
    let mut chunks = Vec::with_capacity(manifest.slides.len());
    let mut chapters = Vec::with_capacity(manifest.slides.len());
    let mut offset = 0.0f64;

    for (idx, item) in manifest.slides.iter().enumerate() {
        match item {
            DeckItem::Slide {
                id,
                image,
                tts_text,
                audio,
                duration,
                atempo,
                with_chime,
                captions,
            } => {
                let use_chime = with_chime.unwrap_or(manifest.with_chime);
                let audio_path: Option<PathBuf> = if let Some(a) = audio {
                    Some(a.clone())
                } else if let Some(txt) = tts_text {
                    let wav = tts_dir.join(format!("{id}.wav"));
                    if force_tts || !wav.exists() {
                        if use_chime && !chime_wav.exists() {
                            generate_chime_wav(&chime_wav, 0.28, SAMPLE_RATE_24K)?;
                        }
                        synthesize_gemini_tts(&TtsGenOptions {
                            text: txt.clone(),
                            output: wav.clone(),
                            model: manifest.model.clone(),
                            language_code: manifest.language_code.clone(),
                            voice_name: manifest.voice_name.clone(),
                            with_chime: use_chime,
                            chime_wav: if use_chime { Some(chime_wav.clone()) } else { None },
                            verify_accent: manifest.verify_accent,
                            tokens_path: tokens_path.map(PathBuf::from),
                            ..Default::default()
                        })
                        .await?;
                    }
                    Some(wav)
                } else {
                    None
                };

                let target_dur = match (duration, audio_path.as_ref()) {
                    (Some(d), _) => *d,
                    (None, Some(ap)) => {
                        let info = probe_media(ap)?;
                        let tempo = atempo.unwrap_or(1.0).max(0.2);
                        ((info.duration_secs / tempo) + 0.55).max(2.3)
                    }
                    (None, None) => 3.0,
                };

                let slide_mp4 = clips_dir.join(format!("{id}.mp4"));
                let needs_render = match (
                    file_mtime(&slide_mp4),
                    file_mtime(image),
                    audio_path.as_deref().and_then(file_mtime),
                ) {
                    (Some(out_m), Some(img_m), Some(aud_m)) => out_m < img_m || out_m < aud_m,
                    (Some(out_m), Some(img_m), None) => out_m < img_m,
                    _ => true,
                };
                if needs_render {
                    render_slide_clip(
                        image,
                        audio_path.as_deref(),
                        target_dur,
                        *atempo,
                        0,
                        manifest.fps,
                        Some(manifest.target_lufs),
                        &slide_mp4,
                    )?;
                }

                let actual_dur = probe_media(&slide_mp4)?.duration_secs;
                chapters.push(ChapterEntry {
                    timestamp: format_mmss(offset),
                    offset_secs: offset,
                    id: id.clone(),
                });
                clip_specs.push(ConcatClipSpec {
                    path: slide_mp4,
                    rotation: RotationFix::None,
                });

                let lead = if idx == 0 { 0.32 } else { 0.37 };
                let items = expand_caption_specs(captions, lead, actual_dur);
                chunks.push(SubtitleChunk {
                    name: id.clone(),
                    offset,
                    end: offset + actual_dur,
                    items,
                });
                offset += actual_dur;
            }
            DeckItem::VideoClip {
                id,
                path,
                rotation,
                items,
            } => {
                let rot = match rotation.as_deref() {
                    Some(r) => RotationFix::parse(r)?,
                    None => RotationFix::None,
                };
                let dur = probe_media(path)?.duration_secs;
                chapters.push(ChapterEntry {
                    timestamp: format_mmss(offset),
                    offset_secs: offset,
                    id: id.clone(),
                });
                clip_specs.push(ConcatClipSpec {
                    path: path.clone(),
                    rotation: rot,
                });
                chunks.push(SubtitleChunk {
                    name: id.clone(),
                    offset,
                    end: offset + dur,
                    items: items.clone(),
                });
                offset += dur;
            }
        }
    }

    concat_videos(
        &clip_specs,
        output_mp4,
        manifest.width,
        manifest.height,
        manifest.fps,
        manifest.crf,
        Some(manifest.target_lufs),
    )?;

    let mut srt_cues = 0usize;
    if let Some(srt_path) = output_srt {
        let cues = merge_chunk_cues(&chunks, 88, 7.0, 44);
        write_srt(srt_path, &cues)?;
        let written = fs::read_to_string(srt_path)?;
        let parsed = parse_srt(&written)?;
        srt_cues = parsed.len();
    }

    Ok(DeckBuildSummary {
        output_mp4: output_mp4.to_path_buf(),
        output_srt: output_srt.map(PathBuf::from),
        total_duration_secs: offset,
        srt_cues,
        chapters,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_load_gemini_keys_from_str() {
        let sample = r#"
[gemini.a_primary]
key = "k1"

[gemini.dead_key]
key = "k_dead"
status = "DEAD"

[gemini_friends.dokania_mohit_3]
key = "k_low"

[gemini_friends.b_friend]
key = "k2"
"#;
        let keys = load_gemini_keys_from_str(sample).unwrap();
        let names: Vec<&str> = keys.iter().map(|k| k.name.as_str()).collect();
        assert_eq!(names, vec!["gemini.a_primary", "gemini_friends.b_friend", "gemini_friends.dokania_mohit_3"]);
    }

    #[test]
    fn test_wav_pcm_and_prepend_chime() {
        let dir = std::env::temp_dir();
        let chime = dir.join("vc_test_deck_chime.wav");
        let speech = dir.join("vc_test_deck_speech.wav");
        let out = dir.join("vc_test_deck_out.wav");

        generate_chime_wav(&chime, 0.1, SAMPLE_RATE_24K).unwrap();
        write_pcm16_mono_24k(&speech, &[100i16; 2400]).unwrap();
        // Append trailing non-audio chunk to speech WAV to ensure parser handles Gemini-style metadata
        let mut bytes = fs::read(&speech).unwrap();
        bytes.extend_from_slice(b"junk");
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes.extend_from_slice(b"abcd");
        fs::write(&speech, bytes).unwrap();

        prepend_chime_to_wav(&speech, &chime, &out, 30, 60).unwrap();
        let combined = read_pcm16_mono_24k(&out).unwrap();
        let expected_len = 720 + 2400 + 1440 + 2400; // 30ms + 100ms + 60ms + 100ms
        assert_eq!(combined.len(), expected_len);
        assert!(combined[..720].iter().all(|&s| s == 0));
        assert!(combined[combined.len() - 2400..].iter().all(|&s| s == 100));

        let _ = fs::remove_file(&chime);
        let _ = fs::remove_file(&speech);
        let _ = fs::remove_file(&out);
    }

    #[test]
    fn test_deck_manifest_parse_and_captions() {
        let j = r#"{
            "slides": [
                {
                    "kind": "slide",
                    "id": "01_intro",
                    "image": "01.png",
                    "tts_text": "Hello",
                    "captions": [
                        "First line.",
                        {"start_frac": 0.5, "end_frac": 1.0, "text": "Second half."}
                    ]
                }
            ]
        }"#;
        let m: DeckManifest = serde_json::from_str(j).unwrap();
        assert_eq!(m.width, 1280);
        assert_eq!(m.slides.len(), 1);
        let DeckItem::Slide { captions, .. } = &m.slides[0] else {
            panic!("expected slide");
        };
        let items = expand_caption_specs(captions, 0.32, 10.32);
        assert_eq!(items.len(), 2);
        assert!((items[0].start_sec - 0.32).abs() < 1e-6);
        assert!((items[1].end_sec - 10.17).abs() < 1e-6);
    }
}
