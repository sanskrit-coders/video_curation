//! FFmpeg/FFprobe wrappers for inspecting media, fixing orientation, rendering slides with TTS audio, and concatenating clips.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::{Result, VideoCurationError};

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

pub fn build_concat_filter_complex(
    clips: &[ConcatClipSpec],
    target_w: u32,
    target_h: u32,
    fps: u32,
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
        chains.push(format!(
            "[{i}:a]aformat=sample_rates=48000:channel_layouts=stereo,asetpts=PTS-STARTPTS[a{i}]"
        ));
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
) -> Result<()> {
    let filter = build_concat_filter_complex(clips, target_w, target_h, fps)?;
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
        let fc = build_concat_filter_complex(&clips, 1280, 720, 30).unwrap();
        assert!(fc.contains("[1:v]transpose=2,scale=1280:720"));
        assert!(fc.contains("[v0][a0][v1][a1]concat=n=2:v=1:a=1[v][a]"));
    }
}
