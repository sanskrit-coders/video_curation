//! Upgrade or re-sync archived `@vishvasv` videos on Internet Archive (`vishvasa-videos`)
//! from legacy 144p copies to legible 720p-class compact MP4s tracked via `yt-map.tsv`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use regex::Regex;

use crate::error::{Result, VideoCurationError};
use crate::ffmpeg_ops::probe_media;

pub const DEFAULT_YT_MAP_REL: &str =
    "gitland/vishvAsa/vishvAsa.github.io/content/conversations/YT/private/yt-map.tsv";
pub const DEFAULT_COOKIES_REL: &str =
    "gitland/sanskrit-coders/audio_curation/audio_curation/scraping/.yt_cookies.local";
pub const DEFAULT_ARCHIVE_ITEM: &str = "vishvasa-videos";
pub const TARGET_720P_SOURCE: &str = "yt-dlp-720p+ia-vishvasa-videos";
pub const FORMAT_SEL_READABLE: &str = "bv+ba[language_preference>=10]/bv+ba/b";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YtMapRow {
    pub yt_id: String,
    pub yt_url: String,
    pub archive_urls: String,
    pub archive_file: String,
    pub site_path: String,
    pub title: String,
    pub map_source: String,
    pub pending: String,
}

impl YtMapRow {
    pub fn from_tsv_line(line: &str) -> Result<Self> {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 7 {
            return Err(VideoCurationError::InvalidInput(format!(
                "Expected >= 7 TSV columns, got {}: {line:?}",
                cols.len()
            )));
        }
        Ok(Self {
            yt_id: cols[0].trim().to_string(),
            yt_url: cols[1].trim().to_string(),
            archive_urls: cols[2].trim().to_string(),
            archive_file: cols[3].trim().to_string(),
            site_path: cols[4].trim().to_string(),
            title: cols[5].trim().to_string(),
            map_source: cols[6].trim().to_string(),
            pending: cols.get(7).map(|s| s.trim().to_string()).unwrap_or_default(),
        })
    }

    pub fn to_tsv_line(&self) -> String {
        [
            self.yt_id.as_str(),
            self.yt_url.as_str(),
            self.archive_urls.as_str(),
            self.archive_file.as_str(),
            self.site_path.as_str(),
            self.title.as_str(),
            self.map_source.as_str(),
            self.pending.as_str(),
        ]
        .join("\t")
    }

    pub fn archive_dir(&self) -> &str {
        self.archive_file
            .split('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("no-playlist")
    }

    pub fn archive_date(&self) -> &str {
        let base = self.archive_file.rsplit('/').next().unwrap_or("");
        if base.len() >= 11 && base.as_bytes()[10] == b'_' {
            &base[..10]
        } else {
            ""
        }
    }

    pub fn needs_upgrade(&self, target_source: &str) -> bool {
        if self.yt_id.is_empty() || self.archive_file.is_empty() {
            return false;
        }
        self.map_source != target_source && !self.map_source.contains("local-master")
    }
}

pub fn load_yt_map(path: &Path) -> Result<(String, Vec<YtMapRow>)> {
    let raw = fs::read_to_string(path)?;
    let mut lines = raw.lines();
    let header = lines
        .next()
        .ok_or_else(|| VideoCurationError::InvalidInput("Empty yt-map.tsv".into()))?
        .to_string();
    let mut rows = Vec::new();
    for line in lines {
        if line.trim().is_empty() {
            continue;
        }
        rows.push(YtMapRow::from_tsv_line(line)?);
    }
    Ok((header, rows))
}

pub fn save_yt_map_atomic(path: &Path, header: &str, rows: &[YtMapRow]) -> Result<()> {
    let mut out = String::with_capacity(rows.len() * 180);
    out.push_str(header);
    out.push('\n');
    for row in rows {
        out.push_str(&row.to_tsv_line());
        out.push('\n');
    }
    let tmp = path.with_extension("tsv.tmp");
    fs::write(&tmp, out)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

pub fn default_yt_map_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(DEFAULT_YT_MAP_REL)
}

pub fn default_cookies_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(DEFAULT_COOKIES_REL)
}

pub struct UpgradeOptions {
    pub map_path: PathBuf,
    pub item: String,
    pub dir_filter: Option<String>,
    pub target_res: u32,
    pub cookies: Option<PathBuf>,
    pub stage_dir: PathBuf,
    pub limit: usize,
    pub sleep_requests: u32,
    pub sync_map: bool,
    pub dry_run: bool,
}

#[derive(Debug, Default)]
pub struct UpgradeSummary {
    pub candidates: usize,
    pub upgraded: usize,
    pub failed: usize,
}

pub fn run_archive_upgrade(opts: &UpgradeOptions) -> Result<UpgradeSummary> {
    let (header, mut rows) = load_yt_map(&opts.map_path)?;
    let dir_re = match &opts.dir_filter {
        Some(pat) if !pat.trim().is_empty() => Some(Regex::new(pat).map_err(|e| {
            VideoCurationError::InvalidInput(format!("Invalid --dir-filter regex {pat:?}: {e}"))
        })?),
        _ => None,
    };
    let target_source = format!("yt-dlp-{}p+ia-{}", opts.target_res, opts.item);

    let mut indices: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| r.needs_upgrade(&target_source))
        .filter(|(_, r)| {
            dir_re
                .as_ref()
                .map(|re| re.is_match(r.archive_dir()))
                .unwrap_or(true)
        })
        .map(|(i, _)| i)
        .collect();

    indices.sort_by(|&a, &b| {
        rows[b]
            .archive_date()
            .cmp(rows[a].archive_date())
            .then_with(|| rows[a].yt_id.cmp(&rows[b].yt_id))
    });

    let selected: Vec<usize> = if opts.limit > 0 {
        indices.into_iter().take(opts.limit).collect()
    } else {
        indices
    };

    let mut summary = UpgradeSummary {
        candidates: selected.len(),
        ..Default::default()
    };

    if opts.dry_run {
        for &idx in &selected {
            let r = &rows[idx];
            println!(
                "[DRY-RUN] {} -> {} ({}p, {})",
                r.yt_id, r.archive_file, opts.target_res, r.title
            );
        }
        return Ok(summary);
    }

    fs::create_dir_all(&opts.stage_dir)?;
    let sort_spec = format!("res:{},+tbr", opts.target_res);
    let active_cookies = opts.cookies.as_ref().filter(|p| p.exists());

    for (pos, &idx) in selected.iter().enumerate() {
        let yt_id = rows[idx].yt_id.clone();
        let archive_file = rows[idx].archive_file.clone();
        let title = rows[idx].title.clone();
        let out_tmpl = opts.stage_dir.join(format!("{yt_id}.%(ext)s"));
        let local_mp4 = opts.stage_dir.join(format!("{yt_id}.mp4"));
        let url = format!("https://www.youtube.com/watch?v={yt_id}");

        let mut cmd = Command::new("yt-dlp");
        cmd.args([
            "--remote-components",
            "ejs:github",
            "-f",
            FORMAT_SEL_READABLE,
            "-S",
            &sort_spec,
            "--merge-output-format",
            "mp4",
            "--no-warnings",
            "--no-playlist",
            "--sleep-requests",
            &opts.sleep_requests.to_string(),
            "--retries",
            "3",
            "--fragment-retries",
            "3",
            "-o",
            &out_tmpl.to_string_lossy(),
        ]);
        if let Some(ck) = active_cookies {
            cmd.arg("--cookies").arg(ck);
        }
        cmd.arg(&url);

        let dl = cmd.output()?;
        if !dl.status.success() || !local_mp4.exists() {
            let err_tail = String::from_utf8_lossy(&dl.stderr);
            let msg = err_tail.lines().last().unwrap_or("unknown error");
            eprintln!(
                "[{}/{}] FAIL download {yt_id} ({archive_file}): {msg}",
                pos + 1,
                selected.len(),
            );
            summary.failed += 1;
            if err_tail.contains("not a bot") || err_tail.contains("rate-limited") {
                eprintln!("Stopping pass early on YouTube bot-wall / rate-limit.");
                break;
            }
            continue;
        }

        let probe = match probe_media(&local_mp4) {
            Ok(info) if info.width.unwrap_or(0) > 0 && info.channels.unwrap_or(0) > 0 => info,
            Ok(info) => {
                eprintln!(
                    "[{}/{}] FAIL probe {yt_id}: incomplete streams {:?}",
                    pos + 1,
                    selected.len(),
                    info
                );
                let _ = fs::remove_file(&local_mp4);
                summary.failed += 1;
                continue;
            }
            Err(e) => {
                eprintln!("[{}/{}] FAIL probe {yt_id}: {e}", pos + 1, selected.len());
                let _ = fs::remove_file(&local_mp4);
                summary.failed += 1;
                continue;
            }
        };

        let size_mb = fs::metadata(&local_mp4).map(|m| m.len()).unwrap_or(0) as f64 / 1e6;
        let remote_arg = format!("--remote-name={archive_file}");
        let up = Command::new("ia")
            .args(["upload", &opts.item])
            .arg(&local_mp4)
            .args([&remote_arg, "--no-derive"])
            .output()?;
        let _ = fs::remove_file(&local_mp4);
        if !up.status.success() {
            let err_tail = String::from_utf8_lossy(&up.stderr);
            eprintln!(
                "[{}/{}] FAIL ia upload {yt_id}: {}",
                pos + 1,
                selected.len(),
                err_tail.lines().last().unwrap_or("unknown error")
            );
            summary.failed += 1;
            if err_tail.contains("bucket_tasks_queued") || err_tail.contains("global_limit") {
                eprintln!("Stopping pass early on Archive.org task-queue rate limit.");
                break;
            }
            continue;
        }

        rows[idx].map_source = target_source.clone();
        save_yt_map_atomic(&opts.map_path, &header, &rows)?;
        summary.upgraded += 1;
        println!(
            "[{}/{}] OK {yt_id} ({}x{}, {size_mb:.2} MB) -> {archive_file} | {title}",
            pos + 1,
            selected.len(),
            probe.width.unwrap_or(0),
            probe.height.unwrap_or(0),
        );
    }

    if opts.sync_map && summary.upgraded > 0 {
        let up = Command::new("ia")
            .args(["upload", &opts.item])
            .arg(&opts.map_path)
            .arg("--remote-name=yt-map.tsv")
            .output()?;
        if !up.status.success() {
            return Err(VideoCurationError::ExternalTool(format!(
                "ia upload yt-map.tsv failed: {}",
                String::from_utf8_lossy(&up.stderr)
            )));
        }
        println!("Synced updated yt-map.tsv to {}", opts.item);
    }

    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_tsv_row_and_filter() {
        let line = "ODAX0RNLjRo\thttps://www.youtube.com/watch?v=ODAX0RNLjRo\thttps://archive.org/details/vishvasa-videos\ttantrAmsha-parichayaH/2026-11-08_ODAX0RNLjRo.mp4\t\tllm suggestion acceptance with regex\tyt-dlp-worst144+ia-vishvasa-videos\tadd";
        let row = YtMapRow::from_tsv_line(line).unwrap();
        assert_eq!(row.yt_id, "ODAX0RNLjRo");
        assert_eq!(row.archive_dir(), "tantrAmsha-parichayaH");
        assert_eq!(row.archive_date(), "2026-11-08");
        assert!(row.needs_upgrade(TARGET_720P_SOURCE));
        assert_eq!(row.to_tsv_line(), line);

        let mut upgraded = row.clone();
        upgraded.map_source = TARGET_720P_SOURCE.to_string();
        assert!(!upgraded.needs_upgrade(TARGET_720P_SOURCE));

        let mut manual = row;
        manual.map_source = "manual-local-master".to_string();
        assert!(!manual.needs_upgrade(TARGET_720P_SOURCE));
    }
}
