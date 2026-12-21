//! FFmpeg/FFprobe wrappers for inspecting media, fixing orientation, rendering slides with TTS audio, and concatenating clips.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::{Result, VideoCurationError};

pub const DEFAULT_TARGET_LUFS: f64 = -16.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum RotationFix {
    #[default]
    None,
    /// Rotate 90 degrees clockwise (`transpose=1`).
    Cw90,
    /// Rotate 90 degrees counter-clockwise (`transpose=2`).
    Ccw90,
    /// Rotate 180 degrees (`hflip,vflip`).
    Rotate180,
}

impl RotationFix {
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "none" | "0" => Ok(Self::None),
            "cw90" | "90" | "cw" => Ok(Self::Cw90),
            "ccw90" | "-90" | "270" | "ccw" => Ok(Self::Ccw90),
            "180" | "rot180" => Ok(Self::Rotate180),
            other => Err(VideoCurationError::InvalidInput(format!(
                "Unknown rotation fix {other:?} (expected none|cw90|ccw90|180)"
            ))),
        }
    }

    pub fn ffmpeg_filter(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Cw90 => Some("transpose=1"),
            Self::Ccw90 => Some("transpose=2"),
            Self::Rotate180 => Some("hflip,vflip"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConcatClipSpec {
    pub path: PathBuf,
    pub rotation: RotationFix,
}

impl ConcatClipSpec {
    /// Parse `"path"` or `"path::rot"` / `"path:rot"` (using last `:` if suffix is a known rotation keyword).
    pub fn parse(spec: &str) -> Result<Self> {
        if let Some((left, right)) = spec.rsplit_once(':') {
            if let Ok(rot) = RotationFix::parse(right) {
                if !left.is_empty() && !Path::new(spec).exists() {
                    return Ok(Self {
                        path: PathBuf::from(left),
                        rotation: rot,
                    });
                }
            }
        }
        Ok(Self {
            path: PathBuf::from(spec),
            rotation: RotationFix::None,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaInfo {
    pub duration_secs: f64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u32>,
}

pub fn probe_media(path: &Path) -> Result<MediaInfo> {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_format",
            "-show_streams",
            "-of",
            "json",
        ])
        .arg(path)
        .output()?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(VideoCurationError::ExternalTool(format!(
            "ffprobe failed on {}: {err}",
            path.display()
        )));
    }
    let val: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    let duration_secs = val
        .pointer("/format/duration")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);
    let mut width = None;
    let mut height = None;
    let mut sample_rate = None;
    let mut channels = None;
    if let Some(streams) = val.get("streams").and_then(|v| v.as_array()) {
        for s in streams {
            match s.get("codec_type").and_then(|v| v.as_str()) {
                Some("video") if width.is_none() => {
                    width = s.get("width").and_then(|v| v.as_u64()).map(|n| n as u32);
                    height = s.get("height").and_then(|v| v.as_u64()).map(|n| n as u32);
                }
                Some("audio") if sample_rate.is_none() => {
                    sample_rate = s
                        .get("sample_rate")
                        .and_then(|v| v.as_str())
                        .and_then(|x| x.parse::<u32>().ok());
                    channels = s.get("channels").and_then(|v| v.as_u64()).map(|n| n as u32);
                }
                _ => {}
            }
        }
    }
    Ok(MediaInfo {
        duration_secs,
        width,
        height,
        sample_rate,
        channels,
    })
}

pub fn build_loudnorm_filter_from_json(
    json_text: &str,
    target_lufs: f64,
    duration_secs: Option<f64>,
) -> Result<Option<String>> {
    let val: serde_json::Value = serde_json::from_str(json_text)?;
    let get_str = |k: &str| -> Result<String> {
        val.get(k)
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| VideoCurationError::ExternalTool(format!("Missing loudnorm field {k:?}")))
    };
    let input_i = get_str("input_i")?;
    let Ok(in_i) = input_i.parse::<f64>() else {
        return Ok(None);
    };
    if !in_i.is_finite() || in_i <= -65.0 {
        return Ok(None);
    }
    let input_tp = get_str("input_tp")?;
    let input_lra = get_str("input_lra")?;
    let input_thresh = get_str("input_thresh")?;
    let target_offset = get_str("target_offset")?;
    let out_i = val
        .get("output_i")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<f64>().ok());
    let off_val = target_offset.parse::<f64>().ok();

    // FFmpeg's EBU R128 loudnorm uses a 3s integration window and can emit severely broken
    // offsets (e.g. output_i = -51 LUFS, offset = +36 dB) on clips shorter than ~3.1s.
    // Fall back to direct gain + soft limiter (-1.5 dBFS ceiling) for short or anomalous clips.
    let short_clip = duration_secs.map(|d| d < 3.1).unwrap_or(false);
    let anomalous = out_i
        .map(|o| !o.is_finite() || (o - target_lufs).abs() > 5.0)
        .unwrap_or(false)
        || off_val
            .map(|o| !o.is_finite() || o.abs() > 20.0)
            .unwrap_or(false);

    if short_clip || anomalous {
        let gain_db = (target_lufs - in_i).clamp(-24.0, 24.0);
        return Ok(Some(format!(
            "volume={gain_db:.2}dB,alimiter=limit=0.841:level=false"
        )));
    }

    Ok(Some(format!(
        "loudnorm=I={target_lufs:.1}:TP=-1.5:LRA=11:measured_I={input_i}:measured_TP={input_tp}:measured_LRA={input_lra}:measured_thresh={input_thresh}:offset={target_offset}:linear=true"
    )))
}

pub fn measure_loudnorm(path: &Path, target_lufs: f64) -> Result<Option<String>> {
    let dur = probe_media(path).ok().map(|m| m.duration_secs);
    let probe_filter = format!("loudnorm=I={target_lufs:.1}:TP=-1.5:LRA=11:print_format=json");
    let out = Command::new("ffmpeg")
        .args(["-hide_banner", "-nostats", "-i"])
        .arg(path)
        .args(["-af", &probe_filter, "-vn", "-f", "null", "-"])
        .output()?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(VideoCurationError::ExternalTool(format!(
            "ffmpeg loudnorm probe failed on {}: {err}",
            path.display()
        )));
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let start = stderr.rfind('{').ok_or_else(|| {
        VideoCurationError::ExternalTool(format!(
            "Could not find loudnorm JSON output for {}",
            path.display()
        ))
    })?;
    let end = stderr[start..]
        .find('}')
        .map(|off| start + off + 1)
        .ok_or_else(|| {
            VideoCurationError::ExternalTool(format!(
                "Incomplete loudnorm JSON output for {}",
                path.display()
            ))
        })?;
    build_loudnorm_filter_from_json(&stderr[start..end], target_lufs, dur)
}

pub fn build_concat_filter_complex(
    clips: &[ConcatClipSpec],
    target_w: u32,
    target_h: u32,
    fps: u32,
    audio_filters: Option<&[Option<String>]>,
) -> Result<String> {
    if clips.is_empty() {
        return Err(VideoCurationError::InvalidInput(
            "At least one clip is required for concatenation".into(),
        ));
    }
    let mut chains = Vec::with_capacity(clips.len() * 2 + 1);
    let mut concat_inputs = String::new();
    for (i, clip) in clips.iter().enumerate() {
        let mut v_parts = Vec::new();
        if let Some(rot) = clip.rotation.ffmpeg_filter() {
            v_parts.push(rot.to_string());
        }
        v_parts.push(format!(
            "scale={target_w}:{target_h}:force_original_aspect_ratio=decrease:flags=lanczos"
        ));
        v_parts.push(format!(
            "pad={target_w}:{target_h}:(ow-iw)/2:(oh-ih)/2:black"
        ));
        v_parts.push("setsar=1".to_string());
        v_parts.push(format!("fps={fps}"));
        v_parts.push("setpts=PTS-STARTPTS".to_string());
        chains.push(format!("[{i}:v]{}[v{i}]", v_parts.join(",")));

        let mut a_parts = Vec::new();
        if let Some(af) = audio_filters.and_then(|slice| slice.get(i)).and_then(|opt| opt.as_ref()) {
            a_parts.push(af.clone());
        }
        a_parts.push("aformat=sample_rates=48000:channel_layouts=stereo".to_string());
        a_parts.push("asetpts=PTS-STARTPTS".to_string());
        chains.push(format!("[{i}:a]{}[a{i}]", a_parts.join(",")));
        concat_inputs.push_str(&format!("[v{i}][a{i}]"));
    }
    chains.push(format!(
        "{concat_inputs}concat=n={}:v=1:a=1[v][a]",
        clips.len()
    ));
    Ok(chains.join(";"))
}

pub fn concat_videos(
    clips: &[ConcatClipSpec],
    output: &Path,
    target_w: u32,
    target_h: u32,
    fps: u32,
    crf: u8,
    target_lufs: Option<f64>,
) -> Result<()> {
    let audio_filters: Option<Vec<Option<String>>> = if let Some(lufs) = target_lufs {
        let mut cache: HashMap<PathBuf, Option<String>> = HashMap::new();
        let mut filters = Vec::with_capacity(clips.len());
        for c in clips {
            if let Some(cached) = cache.get(&c.path) {
                filters.push(cached.clone());
            } else {
                let measured = measure_loudnorm(&c.path, lufs)?;
                cache.insert(c.path.clone(), measured.clone());
                filters.push(measured);
            }
        }
        Some(filters)
    } else {
        None
    };
    let filter = build_concat_filter_complex(
        clips,
        target_w,
        target_h,
        fps,
        audio_filters.as_deref(),
    )?;
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-y", "-v", "error"]);
    for c in clips {
        cmd.arg("-i").arg(&c.path);
    }
    cmd.args(["-filter_complex", &filter])
        .args(["-map", "[v]", "-map", "[a]"])
        .args(["-c:v", "libx264", "-preset", "medium"])
        .args(["-crf", &crf.to_string()])
        .args(["-pix_fmt", "yuv420p"])
        .args(["-c:a", "aac", "-b:a", "192k", "-movflags", "+faststart"])
        .arg(output);

    let out = cmd.output()?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(VideoCurationError::ExternalTool(format!(
            "ffmpeg concat failed: {err}"
        )));
    }
    Ok(())
}

pub fn render_slide_clip(
    image_path: &Path,
    audio_path: Option<&Path>,
    duration_secs: f64,
    atempo: Option<f64>,
    delay_ms: u64,
    fps: u32,
    target_lufs: Option<f64>,
    output: &Path,
) -> Result<()> {
    if duration_secs <= 0.0 {
        return Err(VideoCurationError::InvalidInput(
            "Slide duration must be > 0".into(),
        ));
    }
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let dur_str = format!("{duration_secs:.3}");
    let fps_str = fps.to_string();
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-y", "-v", "error", "-loop", "1", "-i"])
        .arg(image_path);

    if let Some(ap) = audio_path {
        let mut af = Vec::new();
        if let Some(lufs) = target_lufs {
            if let Some(ln) = measure_loudnorm(ap, lufs)? {
                af.push(ln);
            }
        }
        if let Some(t) = atempo {
            af.push(format!("atempo={t:.4}"));
        }
        if delay_ms > 0 {
            af.push(format!("adelay={delay_ms}|{delay_ms}"));
        }
        af.push(format!("apad=whole_dur={dur_str}"));
        af.push("aformat=sample_rates=48000:channel_layouts=stereo".to_string());
        let fc = format!("[1:a]{}[a]", af.join(","));
        cmd.arg("-i")
            .arg(ap)
            .args(["-filter_complex", &fc, "-map", "0:v", "-map", "[a]"]);
    } else {
        cmd.args([
            "-f",
            "lavfi",
            "-i",
            "anullsrc=channel_layout=stereo:sample_rate=48000",
            "-map",
            "0:v",
            "-map",
            "1:a",
        ]);
    }

    cmd.args([
        "-t",
        &dur_str,
        "-r",
        &fps_str,
        "-c:v",
        "libx264",
        "-preset",
        "medium",
        "-crf",
        "18",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        "-b:a",
        "192k",
        "-shortest",
    ])
    .arg(output);

    let out = cmd.output()?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(VideoCurationError::ExternalTool(format!(
            "ffmpeg slide render failed: {err}"
        )));
    }
    Ok(())
}

/// Detect whether `input` begins with a `RIFF` container header (e.g. Gemini TTS WAV payload
/// with trailing metadata chunks) rather than raw headerless `s16le` PCM.
pub fn is_riff_container(input: &Path) -> Result<bool> {
    use std::io::Read;
    let mut f = std::fs::File::open(input)?;
    let mut hdr = [0u8; 4];
    let n = f.read(&mut hdr)?;
    Ok(n == 4 && &hdr == b"RIFF")
}

/// Clean a Gemini TTS `.raw` / `.wav` file into scratch-free `24 kHz` mono `pcm_s16le` WAV
/// with head/tail silence trimmed and smooth `fade_ms` fade-in/fade-out.
pub fn clean_tts_audio(
    input: &Path,
    output: &Path,
    fade_ms: u32,
    silence_db: f64,
) -> Result<()> {
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let is_riff = is_riff_container(input)?;
    let fade_s = (fade_ms as f64) / 1000.0;
    let af = format!(
        "silenceremove=start_periods=1:start_threshold={silence_db:.1}dB:detection=peak,\
         areverse,\
         silenceremove=start_periods=1:start_threshold={silence_db:.1}dB:detection=peak,\
         areverse,\
         afade=t=in:st=0:d={fade_s:.4},\
         areverse,\
         afade=t=in:st=0:d={fade_s:.4},\
         areverse"
    );

    let tmp = output.with_extension("clean.tmp.wav");
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-y", "-v", "error"]);
    if !is_riff {
        cmd.args(["-f", "s16le", "-ar", "24000", "-ac", "1"]);
    }
    cmd.arg("-i")
        .arg(input)
        .args(["-af", &af, "-ar", "24000", "-ac", "1", "-c:a", "pcm_s16le"])
        .arg(&tmp);

    let out = cmd.output()?;
    if !out.status.success() {
        let _ = std::fs::remove_file(&tmp);
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(VideoCurationError::ExternalTool(format!(
            "ffmpeg tts-clean failed on {}: {err}",
            input.display()
        )));
    }
    std::fs::rename(&tmp, output)?;
    Ok(())
}

/// Synthesize a gentle, click-free harmonic bell transition chime WAV (`pcm_s16le` mono).
pub fn generate_chime_wav(output: &Path, duration_secs: f64, sample_rate: u32) -> Result<()> {
    if duration_secs <= 0.0 || sample_rate == 0 {
        return Err(VideoCurationError::InvalidInput(
            "duration_secs and sample_rate must be > 0".into(),
        ));
    }
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let n_samples = (sample_rate as f64 * duration_secs).round() as usize;
    let mut pcm = Vec::with_capacity(n_samples * 2);
    let two_pi = std::f64::consts::TAU;

    for i in 0..n_samples {
        let t = (i as f64) / (sample_rate as f64);
        let attack = (t / 0.015).min(1.0) * std::f64::consts::FRAC_PI_2;
        let mut env = attack.sin() * (-t * 14.0).exp();
        if t > duration_secs - 0.03 {
            env *= ((duration_secs - t) / 0.03).max(0.0);
        }
        let sig = 0.65 * (two_pi * 783.99 * t).sin() + 0.35 * (two_pi * 1174.66 * t).sin();
        let sample = (sig * env * 3200.0).clamp(-32767.0, 32767.0).round() as i16;
        pcm.extend_from_slice(&sample.to_le_bytes());
    }

    let data_len = pcm.len() as u32;
    let riff_len = 36u32 + data_len;
    let byte_rate = sample_rate * 2;
    let mut wav = Vec::with_capacity(44 + pcm.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&riff_len.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes()); // block align
    wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(&pcm);

    std::fs::write(output, wav)?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq)]
pub struct RedactRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub start_secs: Option<f64>,
    pub end_secs: Option<f64>,
    pub color: String,
}

impl RedactRect {
    /// Parse `X,Y,W,H[@START..END][:COLOR]` (e.g. `220,18,540,124:0xFFFFFF` or `310,795,460,100@0..1.35`).
    pub fn parse(spec: &str) -> Result<Self> {
        let s = spec.trim();
        let (head_time, color) = match s.rsplit_once(':') {
            Some((left, col)) if !col.is_empty() && !col.contains(',') => (left, col.to_string()),
            _ => (s, "0xFFFFFF".to_string()),
        };
        let (coords_str, start_secs, end_secs) = match head_time.split_once('@') {
            Some((coords, range)) => {
                let (a, b) = range.split_once("..").ok_or_else(|| {
                    VideoCurationError::InvalidInput(format!(
                        "Invalid redact time range {range:?} (expected @START..END)"
                    ))
                })?;
                let st: f64 = a.trim().parse().map_err(|_| {
                    VideoCurationError::InvalidInput(format!("Invalid start time {a:?}"))
                })?;
                let en: f64 = b.trim().parse().map_err(|_| {
                    VideoCurationError::InvalidInput(format!("Invalid end time {b:?}"))
                })?;
                (coords, Some(st), Some(en))
            }
            None => (head_time, None, None),
        };
        let nums: Vec<u32> = coords_str
            .split(',')
            .map(|p| {
                p.trim().parse::<u32>().map_err(|_| {
                    VideoCurationError::InvalidInput(format!(
                        "Invalid redact coordinate {p:?} in {spec:?}"
                    ))
                })
            })
            .collect::<Result<Vec<_>>>()?;
        if nums.len() != 4 {
            return Err(VideoCurationError::InvalidInput(format!(
                "Redact spec {spec:?} must have 4 coordinates X,Y,W,H"
            )));
        }
        Ok(Self {
            x: nums[0],
            y: nums[1],
            w: nums[2],
            h: nums[3],
            start_secs,
            end_secs,
            color,
        })
    }

    pub fn ffmpeg_drawbox(&self) -> String {
        let mut s = format!(
            "drawbox=x={}:y={}:w={}:h={}:color={}@1.0:t=fill",
            self.x, self.y, self.w, self.h, self.color
        );
        if let (Some(a), Some(b)) = (self.start_secs, self.end_secs) {
            s.push_str(&format!(":enable='between(t,{a:.3},{b:.3})'"));
        }
        s
    }
}

pub fn build_redact_overlay_filter(
    start_secs: Option<f64>,
    duration_secs: Option<f64>,
    crop: Option<&str>,
    redacts: &[RedactRect],
    has_panel: bool,
    overlay_w: u32,
    overlay_h: u32,
    overlay_x: u32,
    overlay_y: u32,
    fps: u32,
) -> String {
    let mut parts = Vec::new();
    match (start_secs, duration_secs) {
        (Some(s), Some(d)) => parts.push(format!("trim={s:.3}:{:.3},setpts=PTS-STARTPTS", s + d)),
        (None, Some(d)) => parts.push(format!("trim=0:{d:.3},setpts=PTS-STARTPTS")),
        (Some(s), None) => parts.push(format!("trim=start={s:.3},setpts=PTS-STARTPTS")),
        (None, None) => parts.push("setpts=PTS-STARTPTS".to_string()),
    }
    if let Some(c) = crop {
        parts.push(format!("crop={c}"));
    }
    for r in redacts {
        parts.push(r.ffmpeg_drawbox());
    }
    parts.push(format!("scale={overlay_w}:{overlay_h}:flags=lanczos"));
    parts.push(format!("fps={fps}"));
    parts.push("format=yuv420p".to_string());
    if has_panel {
        format!(
            "[0:v]{}[ph];[1:v][ph]overlay={overlay_x}:{overlay_y}:shortest=1[v]",
            parts.join(",")
        )
    } else {
        format!("[0:v]{}[v]", parts.join(","))
    }
}

#[allow(clippy::too_many_arguments)]
pub fn render_redacted_overlay(
    input: &Path,
    output: &Path,
    start_secs: Option<f64>,
    duration_secs: Option<f64>,
    crop: Option<&str>,
    redacts: &[RedactRect],
    panel_image: Option<&Path>,
    overlay_w: u32,
    overlay_h: u32,
    overlay_x: u32,
    overlay_y: u32,
    fps: u32,
    crf: u8,
) -> Result<()> {
    let info = probe_media(input)?;
    let dur = duration_secs.unwrap_or_else(|| {
        (info.duration_secs - start_secs.unwrap_or(0.0)).max(0.1)
    });
    let dur_str = format!("{dur:.3}");
    let fc = build_redact_overlay_filter(
        start_secs,
        duration_secs,
        crop,
        redacts,
        panel_image.is_some(),
        overlay_w,
        overlay_h,
        overlay_x,
        overlay_y,
        fps,
    );
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-y", "-v", "error", "-i"]).arg(input);
    let audio_idx = if let Some(panel) = panel_image {
        cmd.args(["-loop", "1", "-t", &dur_str, "-i"]).arg(panel);
        2usize
    } else {
        1usize
    };
    cmd.args(["-f", "lavfi", "-t", &dur_str, "-i", "anullsrc=channel_layout=stereo:sample_rate=48000"])
        .args(["-filter_complex", &fc])
        .args(["-map", "[v]", "-map", &format!("{audio_idx}:a")])
        .args(["-c:v", "libx264", "-preset", "medium", "-crf", &crf.to_string(), "-pix_fmt", "yuv420p"])
        .args(["-c:a", "aac", "-ar", "48000", "-ac", "2", "-b:a", "192k", "-shortest"])
        .arg(output);

    let out = cmd.output()?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(VideoCurationError::ExternalTool(format!(
            "ffmpeg redact-overlay failed: {err}"
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdbScrollStep {
    pub x1: u32,
    pub y1: u32,
    pub x2: u32,
    pub y2: u32,
    pub swipe_ms: u32,
    pub pause_ms: u64,
}

impl AdbScrollStep {
    /// Parse `X1,Y1,X2,Y2,SWIPE_MS,PAUSE_MS` (e.g. `540,1750,540,750,700,3000`).
    pub fn parse(spec: &str) -> Result<Self> {
        let parts: Vec<u64> = spec
            .split(',')
            .map(|p| {
                p.trim().parse::<u64>().map_err(|_| {
                    VideoCurationError::InvalidInput(format!(
                        "Invalid scroll step value {p:?} in {spec:?}"
                    ))
                })
            })
            .collect::<Result<Vec<_>>>()?;
        if parts.len() != 6 {
            return Err(VideoCurationError::InvalidInput(format!(
                "Scroll step {spec:?} must have 6 comma-separated integers: x1,y1,x2,y2,swipe_ms,pause_ms"
            )));
        }
        Ok(Self {
            x1: parts[0] as u32,
            y1: parts[1] as u32,
            x2: parts[2] as u32,
            y2: parts[3] as u32,
            swipe_ms: parts[4] as u32,
            pause_ms: parts[5],
        })
    }
}

/// Record an unlocked Android screen via `adb shell screenrecord` with optional smooth scroll steps,
/// refusing to record if keyguard/lockscreen is active, then pull to `output` and clean up remote temp.
pub fn adb_record_screen(
    output: &Path,
    initial_pause_ms: u64,
    scrolls: &[AdbScrollStep],
    time_limit_secs: u32,
    bit_rate: u32,
    stay_awake: bool,
) -> Result<()> {
    let devs = Command::new("adb").arg("devices").output()?;
    let devs_txt = String::from_utf8_lossy(&devs.stdout);
    if !devs_txt.lines().skip(1).any(|l| l.trim_end().ends_with("\tdevice")) {
        return Err(VideoCurationError::ExternalTool(
            "No authorized Android device in `adb devices`".into(),
        ));
    }

    let win = Command::new("adb")
        .args(["shell", "dumpsys window policy"])
        .output()?;
    let win_txt = String::from_utf8_lossy(&win.stdout);
    if win_txt.contains("showing=true") || win_txt.contains("mDreamingLockscreen=true") {
        return Err(VideoCurationError::InvalidInput(
            "Phone screen appears locked; unlock the device before recording".into(),
        ));
    }

    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    if stay_awake {
        let _ = Command::new("adb").args(["shell", "svc power stayon usb"]).status();
    }

    let remote = "/sdcard/Download/vc_phone_record.mp4";
    let _ = Command::new("adb").args(["shell", "rm", "-f", remote]).status();
    let rec_cmd = format!(
        "nohup screenrecord --bit-rate {bit_rate} --time-limit {time_limit_secs} '{remote}' >/dev/null 2>&1 &"
    );
    let st = Command::new("adb").args(["shell", &rec_cmd]).status()?;
    if !st.success() {
        if stay_awake {
            let _ = Command::new("adb").args(["shell", "svc power stayon false"]).status();
        }
        return Err(VideoCurationError::ExternalTool(
            "Failed to start adb shell screenrecord".into(),
        ));
    }

    if initial_pause_ms > 0 {
        std::thread::sleep(std::time::Duration::from_millis(initial_pause_ms));
    }
    for s in scrolls {
        let _ = Command::new("adb")
            .args([
                "shell",
                "input",
                "swipe",
                &s.x1.to_string(),
                &s.y1.to_string(),
                &s.x2.to_string(),
                &s.y2.to_string(),
                &s.swipe_ms.to_string(),
            ])
            .status();
        if s.pause_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(s.pause_ms));
        }
    }

    let _ = Command::new("adb")
        .args(["shell", "pkill -INT screenrecord || true"])
        .status();
    std::thread::sleep(std::time::Duration::from_secs(2));

    let pull = Command::new("adb")
        .arg("pull")
        .arg(remote)
        .arg(output)
        .output()?;
    let _ = Command::new("adb").args(["shell", "rm", "-f", remote]).status();
    if stay_awake {
        let _ = Command::new("adb").args(["shell", "svc power stayon false"]).status();
    }
    if !pull.status.success() {
        let err = String::from_utf8_lossy(&pull.stderr);
        return Err(VideoCurationError::ExternalTool(format!(
            "adb pull failed: {err}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rotation_and_clip_parse() {
        assert_eq!(RotationFix::parse("ccw90").unwrap(), RotationFix::Ccw90);
        assert_eq!(RotationFix::Ccw90.ffmpeg_filter(), Some("transpose=2"));
        let spec = ConcatClipSpec::parse("/tmp/a.mp4:ccw90").unwrap();
        assert_eq!(spec.path, PathBuf::from("/tmp/a.mp4"));
        assert_eq!(spec.rotation, RotationFix::Ccw90);
    }

    #[test]
    fn test_build_concat_filter_complex() {
        let clips = vec![
            ConcatClipSpec {
                path: PathBuf::from("a.mp4"),
                rotation: RotationFix::None,
            },
            ConcatClipSpec {
                path: PathBuf::from("b.mp4"),
                rotation: RotationFix::Ccw90,
            },
        ];
        let fc = build_concat_filter_complex(&clips, 1280, 720, 30, None).unwrap();
        assert!(fc.contains("[1:v]transpose=2,scale=1280:720"));
        assert!(fc.contains("[v0][a0][v1][a1]concat=n=2:v=1:a=1[v][a]"));
    }

    #[test]
    fn test_loudnorm_json_parse() {
        let j = r#"{"input_i":"-28.50","input_tp":"-2.10","input_lra":"4.30","input_thresh":"-39.00","output_i":"-16.10","target_offset":"0.50"}"#;
        let flt = build_loudnorm_filter_from_json(j, -16.0, Some(5.0)).unwrap().unwrap();
        assert!(flt.contains("loudnorm=I=-16.0:TP=-1.5:LRA=11:measured_I=-28.50"));
        assert!(flt.contains("linear=true"));

        // Short clip (<3.1s) or anomalous loudnorm pass-1 output falls back to gain+limiter
        let anomalous = r#"{"input_i":"-17.06","input_tp":"-1.32","input_lra":"0.00","input_thresh":"-27.06","output_i":"-51.94","target_offset":"35.94"}"#;
        let fb = build_loudnorm_filter_from_json(anomalous, -16.0, Some(2.33)).unwrap().unwrap();
        assert!(fb.contains("volume=1.06dB,alimiter=limit=0.841"));

        let silent = r#"{"input_i":"-inf","input_tp":"-inf","input_lra":"0.00","input_thresh":"-inf","target_offset":"0.00"}"#;
        assert!(build_loudnorm_filter_from_json(silent, -16.0, Some(5.0)).unwrap().is_none());
    }

    #[test]
    fn test_generate_chime_wav_and_riff_detection() {
        let dir = std::env::temp_dir();
        let chime = dir.join("vc_test_chime.wav");
        generate_chime_wav(&chime, 0.28, 24000).unwrap();
        assert!(is_riff_container(&chime).unwrap());
        let bytes = std::fs::read(&chime).unwrap();
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        let n_samples = (24000f64 * 0.28).round() as usize;
        assert_eq!(bytes.len(), 44 + n_samples * 2);
        // Head and tail samples near zero (click-free)
        let first = i16::from_le_bytes([bytes[44], bytes[45]]);
        let last = i16::from_le_bytes([bytes[bytes.len() - 2], bytes[bytes.len() - 1]]);
        assert_eq!(first, 0);
        assert!(last.abs() < 20);
        let _ = std::fs::remove_file(&chime);
    }

    #[test]
    fn test_redact_rect_and_overlay_filter() {
        let r1 = RedactRect::parse("220,18,540,124:0xFFFFFF").unwrap();
        assert_eq!(
            r1.ffmpeg_drawbox(),
            "drawbox=x=220:y=18:w=540:h=124:color=0xFFFFFF@1.0:t=fill"
        );
        let r2 = RedactRect::parse("310,795,460,100@0..1.35").unwrap();
        assert_eq!(
            r2.ffmpeg_drawbox(),
            "drawbox=x=310:y=795:w=460:h=100:color=0xFFFFFF@1.0:t=fill:enable='between(t,0.000,1.350)'"
        );
        let fc = build_redact_overlay_filter(
            None,
            Some(8.0),
            Some("1080:2050:0:200"),
            &[r1, r2],
            true,
            338,
            640,
            90,
            40,
            30,
        );
        assert!(fc.contains("crop=1080:2050:0:200"));
        assert!(fc.contains("[1:v][ph]overlay=90:40:shortest=1[v]"));

        let st = AdbScrollStep::parse("540,1750,540,750,700,3000").unwrap();
        assert_eq!(st.swipe_ms, 700);
        assert_eq!(st.pause_ms, 3000);
    }
}
