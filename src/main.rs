use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use video_curation::archive_sync::{
    default_cookies_path, default_yt_map_path, run_archive_upgrade, UpgradeOptions,
    DEFAULT_ARCHIVE_ITEM,
};
use video_curation::auth::{
    consent_to_authorized_user, default_client_secret_path, default_token_path,
    DEFAULT_PERSONAL_TOKEN_REL, DEFAULT_SCOPE_FORCE_SSL, PERSONAL_SCOPES,
};
use video_curation::ffmpeg_ops::{
    adb_record_screen, clean_tts_audio, concat_videos, generate_chime_wav, probe_media,
    render_redacted_overlay, render_slide_clip, AdbScrollStep, ConcatClipSpec, RedactRect,
    DEFAULT_TARGET_LUFS,
};
use video_curation::projects::rgveda::RgvedaRepo;
use video_curation::srt::{merge_chunk_cues, parse_srt, write_srt, SubtitleChunk};
use video_curation::studio_cdp::{configure_youtube_studio, StudioSetupOptions, DEFAULT_CDP_URL};
use video_curation::tts_deck::{
    audit_audio_pronunciation, build_deck, synthesize_gemini_tts, AudioAuditOptions, TtsGenOptions,
    DEFAULT_AUDIT_MODEL, DEFAULT_TTS_LANG, DEFAULT_TTS_MODEL, DEFAULT_TTS_VOICE,
};
use video_curation::youtube_client::{prepend_agent_attribution, Channel, YtVideo};

#[derive(Parser)]
#[command(name = "video_curation", about = "YouTube Data API v3 & local video repo CLI")]
struct Cli {
    #[arg(long, global = true, help = "Path to OAuth client secrets JSON")]
    client_secret: Option<PathBuf>,

    #[arg(long, global = true, help = "Path to OAuth token JSON")]
    token_file: Option<PathBuf>,

    #[arg(long, global = true, help = "Path to service account JSON")]
    service_account: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run interactive OAuth 2.0 consent (writes self-contained authorized_user JSON)
    Auth {
        /// Consent all personal Google API scopes into personal_tokens.json + youtube_tokens.json
        #[arg(long)]
        all_personal: bool,
    },
    /// Print authenticated channel info
    Whoami {
        #[arg(long)]
        json: bool,
    },
    /// Inspect, moderate, and reply to YouTube comments
    Comments {
        #[command(subcommand)]
        action: CommentsCmd,
    },
    /// List or upload videos
    Videos {
        #[command(subcommand)]
        action: VideosCmd,
    },
    /// List or manage playlists
    Playlists {
        #[command(subcommand)]
        action: PlaylistsCmd,
    },
    /// Upload captions/subtitles for a video
    Captions {
        #[command(subcommand)]
        action: CaptionsCmd,
    },
    /// Rgveda Kerala style curation project
    Rgveda {
        #[arg(long, default_value = "/home/vvasuki/Videos/Rgveda/")]
        repo_path: PathBuf,
        #[arg(long, default_value_t = 10)]
        mandala: u32,
        #[arg(long)]
        dry_run: bool,
        #[command(subcommand)]
        action: RgvedaCmd,
    },
    /// Probe media file duration, dimensions, and audio streams
    Probe {
        file: PathBuf,
    },
    /// Render a static image slide (with optional TTS audio) into an MP4 clip
    SlideClip {
        #[arg(long)]
        image: PathBuf,
        #[arg(long)]
        audio: Option<PathBuf>,
        #[arg(long)]
        duration: f64,
        #[arg(long)]
        atempo: Option<f64>,
        #[arg(long, default_value_t = 0)]
        delay_ms: u64,
        #[arg(long, default_value_t = 30)]
        fps: u32,
        #[arg(long, default_value_t = DEFAULT_TARGET_LUFS)]
        target_lufs: f64,
        #[arg(long)]
        no_loudnorm: bool,
        #[arg(long)]
        output: PathBuf,
    },
    /// Normalize orientation/resolution and concatenate clips via FFmpeg
    Concat {
        #[arg(long, required = true, help = "Clip spec as PATH or PATH:rot (none|cw90|ccw90|180)")]
        clip: Vec<String>,
        #[arg(long, default_value_t = 1280)]
        width: u32,
        #[arg(long, default_value_t = 720)]
        height: u32,
        #[arg(long, default_value_t = 30)]
        fps: u32,
        #[arg(long, default_value_t = 20)]
        crf: u8,
        #[arg(long, default_value_t = DEFAULT_TARGET_LUFS)]
        target_lufs: f64,
        #[arg(long)]
        no_loudnorm: bool,
        #[arg(long)]
        output: PathBuf,
    },
    /// SRT subtitle utilities (merge chunk JSONs, validate SRT)
    Srt {
        #[command(subcommand)]
        action: SrtCmd,
    },
    /// Decode Gemini TTS raw/RIFF audio to clean 24kHz mono WAV with fades & silence trim
    TtsClean {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long, default_value_t = 15)]
        fade_ms: u32,
        #[arg(long, default_value_t = -42.0)]
        silence_db: f64,
    },
    /// Synthesize a soft harmonic transition chime WAV (click-free 24kHz mono PCM)
    ChimeWav {
        #[arg(long)]
        output: PathBuf,
        #[arg(long, default_value_t = 0.28)]
        duration: f64,
        #[arg(long, default_value_t = 24000)]
        sample_rate: u32,
    },
    /// Generate a cleaned 24kHz WAV voiceover via Gemini TTS (with key rotation & optional chime)
    TtsGen {
        #[arg(long, conflicts_with = "text_file")]
        text: Option<String>,
        #[arg(long)]
        text_file: Option<PathBuf>,
        #[arg(long)]
        output: PathBuf,
        #[arg(long, default_value = DEFAULT_TTS_MODEL)]
        model: String,
        #[arg(long, default_value = DEFAULT_TTS_LANG)]
        language_code: String,
        #[arg(long, default_value = DEFAULT_TTS_VOICE)]
        voice: String,
        #[arg(long)]
        with_chime: bool,
        #[arg(long)]
        chime_wav: Option<PathBuf>,
        #[arg(long, default_value_t = 30)]
        lead_ms: u32,
        #[arg(long, default_value_t = 60)]
        gap_ms: u32,
        #[arg(long, default_value_t = 15)]
        fade_ms: u32,
        #[arg(long, default_value_t = -42.0)]
        silence_db: f64,
        #[arg(long)]
        verify_accent: bool,
        #[arg(long)]
        tokens_file: Option<PathBuf>,
    },
    /// Transcribe & audit Indic/Sanskrit pronunciation in an audio or video file via Gemini
    AudioAudit {
        #[arg(long)]
        input: PathBuf,
        #[arg(long, default_value = DEFAULT_AUDIT_MODEL)]
        model: String,
        #[arg(long, default_value = "Listen carefully to this voiceover audio. Transcribe what is spoken and flag ANY mispronounced, garbled, cut-off, or awkward words (especially Sanskrit/Tamil/Indic terms). Output concise bullet points.")]
        prompt: String,
        #[arg(long)]
        tokens_file: Option<PathBuf>,
    },
    /// Build a complete slide+TTS/video-clip MP4 and validated SRT from a JSON deck manifest
    DeckBuild {
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long)]
        work_dir: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        srt: Option<PathBuf>,
        #[arg(long)]
        tokens_file: Option<PathBuf>,
        #[arg(long)]
        force_tts: bool,
    },
    /// Record an unlocked Android phone screen via ADB with optional scroll steps
    PhoneRecord {
        #[arg(long)]
        output: PathBuf,
        #[arg(long, default_value_t = 2000)]
        initial_pause_ms: u64,
        #[arg(long, help = "Scroll step as x1,y1,x2,y2,swipe_ms,pause_ms")]
        scroll: Vec<String>,
        #[arg(long, default_value_t = 30)]
        time_limit: u32,
        #[arg(long, default_value_t = 8000000)]
        bit_rate: u32,
        #[arg(long)]
        stay_awake: bool,
    },
    /// Crop/redact a phone recording with timed boxes and composite onto an optional 1280x720 panel
    RedactOverlay {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        start: Option<f64>,
        #[arg(long)]
        duration: Option<f64>,
        #[arg(long)]
        crop: Option<String>,
        #[arg(long, help = "Redaction rect as X,Y,W,H[@START..END][:COLOR]")]
        redact: Vec<String>,
        #[arg(long)]
        panel_image: Option<PathBuf>,
        #[arg(long, default_value_t = 338)]
        overlay_w: u32,
        #[arg(long, default_value_t = 640)]
        overlay_h: u32,
        #[arg(long, default_value_t = 90)]
        overlay_x: u32,
        #[arg(long, default_value_t = 40)]
        overlay_y: u32,
        #[arg(long, default_value_t = 30)]
        fps: u32,
        #[arg(long, default_value_t = 18)]
        crf: u8,
        #[arg(long)]
        output: PathBuf,
    },
    /// Upgrade legacy 144p archive.org videos in yt-map.tsv to legible 720p-class MP4s
    ArchiveUpgrade {
        #[arg(long)]
        map_path: Option<PathBuf>,
        #[arg(long, default_value = DEFAULT_ARCHIVE_ITEM)]
        item: String,
        #[arg(long, help = "Regex matching playlist dir prefix in archive_file")]
        dir_filter: Option<String>,
        #[arg(long, default_value_t = 720)]
        target_res: u32,
        #[arg(long)]
        cookies: Option<PathBuf>,
        #[arg(long, default_value = "/tmp/opencode/yt_upgrade_stage")]
        stage_dir: PathBuf,
        #[arg(long, default_value_t = 0)]
        limit: usize,
        #[arg(long, default_value_t = 1)]
        sleep_requests: u32,
        #[arg(long)]
        sync_map: bool,
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum SrtCmd {
    /// Merge per-chunk subtitle JSON files into a single formatted SRT
    MergeChunks {
        #[arg(long, required = true)]
        chunk: Vec<PathBuf>,
        #[arg(long, default_value_t = 88)]
        max_chars: usize,
        #[arg(long, default_value_t = 7.0)]
        max_dur: f64,
        #[arg(long, default_value_t = 44)]
        max_line: usize,
        #[arg(long)]
        output: PathBuf,
    },
    /// Validate an SRT file and print cue count
    Validate {
        file: PathBuf,
    },
}

#[derive(Subcommand)]
enum CommentsCmd {
    /// List comment threads (use --moderation-status heldForReview for awaiting approval)
    List {
        #[arg(long, help = "Filter: heldForReview | published | likelySpam")]
        moderation_status: Option<String>,
        #[arg(long, help = "Filter by video ID")]
        video_id: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        json: bool,
        #[arg(long, help = "Emit Markdown report (prints nothing if 0 comments)")]
        markdown: bool,
    },
    /// Set moderation status of comment(s)
    Moderate {
        #[arg(long = "id", required = true)]
        ids: Vec<String>,
        #[arg(long, help = "published | rejected | heldForReview")]
        status: String,
        #[arg(long)]
        ban_author: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Reply to a top-level comment
    Reply {
        #[arg(long)]
        parent_id: String,
        #[arg(long, conflicts_with = "body_file")]
        body: Option<String>,
        #[arg(long)]
        body_file: Option<PathBuf>,
        #[arg(long)]
        llm_name: Option<String>,
        #[arg(long)]
        prompt: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum VideosCmd {
    /// List uploaded videos on the channel
    List {
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// Fetch snippet/status metadata of a video by ID (JSON)
    Get {
        #[arg(long)]
        video_id: String,
    },
    /// Update title/description/tags or schedule/privacy of an existing video
    Update {
        #[arg(long)]
        video_id: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long, conflicts_with = "description_file")]
        description: Option<String>,
        #[arg(long)]
        description_file: Option<PathBuf>,
        #[arg(long, value_delimiter = ',')]
        tags: Option<Vec<String>>,
        #[arg(long)]
        privacy: Option<String>,
        #[arg(long, conflicts_with = "publish_in_hours", help = "RFC3339 timestamp to schedule publish (forces privacy=private)")]
        publish_at: Option<String>,
        #[arg(long, help = "Schedule publish N hours from now (forces privacy=private)")]
        publish_in_hours: Option<i64>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Upload an MP4 file to YouTube
    Upload {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        title: String,
        #[arg(long, conflicts_with = "description_file")]
        description: Option<String>,
        #[arg(long)]
        description_file: Option<PathBuf>,
        #[arg(long, value_delimiter = ',')]
        tags: Vec<String>,
        #[arg(long, default_value = "1")]
        category_id: String,
        #[arg(long, default_value = "public")]
        privacy: String,
        #[arg(long)]
        default_audio_language: Option<String>,
        #[arg(long)]
        default_language: Option<String>,
        #[arg(long, conflicts_with = "publish_in_hours", help = "RFC3339 timestamp to schedule publish (forces privacy=private)")]
        publish_at: Option<String>,
        #[arg(long, help = "Schedule publish N hours from now (forces privacy=private)")]
        publish_in_hours: Option<i64>,
        #[arg(long)]
        made_for_kids: Option<bool>,
        #[arg(long, help = "Optionally add uploaded video to this playlist ID")]
        playlist_id: Option<String>,
        #[arg(long, help = "Optionally upload this SRT/caption file after upload")]
        caption_file: Option<PathBuf>,
        #[arg(long, default_value = "en")]
        caption_lang: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// Post-upload YouTube Studio setup via headless chrome-agent CDP (Hold all comments + end screen)
    StudioSetup {
        #[arg(long)]
        video_id: String,
        #[arg(long, default_value = "3D5bz6DAuXo")]
        import_from: String,
        #[arg(long = "playlist-name", help = "Repeatable fallback playlist title(s) (e.g. 'tenkalai vaDakalai') added alongside Subscribe")]
        playlist_name: Vec<String>,
        #[arg(long)]
        replace_existing: bool,
        #[arg(long)]
        keep_headed: bool,
        #[arg(long, default_value = DEFAULT_CDP_URL)]
        cdp_url: String,
    },
}

#[derive(Subcommand)]
enum PlaylistsCmd {
    /// List playlists on the channel
    List {
        #[arg(long)]
        json: bool,
    },
    /// Add a video to a playlist
    AddVideo {
        #[arg(long)]
        playlist_id: String,
        #[arg(long)]
        video_id: String,
        #[arg(long)]
        position: Option<usize>,
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum CaptionsCmd {
    /// Upload an SRT/caption track to a video
    Upload {
        #[arg(long)]
        video_id: String,
        #[arg(long)]
        file: PathBuf,
        #[arg(long, default_value = "en")]
        language: String,
        #[arg(long, default_value = "")]
        name: String,
        #[arg(long)]
        draft: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Update/replace an existing caption track by caption ID
    Update {
        #[arg(long)]
        caption_id: String,
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        draft: Option<bool>,
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum RgvedaCmd {
    UploadMandala,
    SetMandalaPlaylist,
    UpdateMetadata,
    UpdatePrivacy,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let client_secret = cli.client_secret.unwrap_or_else(default_client_secret_path);
    let token_file = cli
        .token_file
        .unwrap_or_else(|| default_token_path(Some(&client_secret)));
    let sa = cli.service_account.as_deref();

    match cli.command {
        Commands::Auth { all_personal } => {
            println!("Client secret: {}", client_secret.display());
            println!("Token output:  {}", token_file.display());
            let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
            let personal_path = token_file
                .parent()
                .map(|p| p.join("personal_tokens.json"))
                .unwrap_or_else(|| PathBuf::from(&home).join(DEFAULT_PERSONAL_TOKEN_REL));
            if all_personal {
                println!("Scopes:        {} personal scopes -> {}", PERSONAL_SCOPES.len(), personal_path.display());
                consent_to_authorized_user(
                    &client_secret,
                    &[personal_path.as_path(), token_file.as_path()],
                    PERSONAL_SCOPES,
                )
                .await?;
            } else {
                println!("Scope:         {DEFAULT_SCOPE_FORCE_SSL}");
                consent_to_authorized_user(
                    &client_secret,
                    &[token_file.as_path()],
                    &[DEFAULT_SCOPE_FORCE_SSL],
                )
                .await?;
            }
            let ch = Channel::connect(sa, Some(&token_file), Some(&client_secret)).await?;
            println!(
                "Authorized channel: {} ({}) [id={}]",
                ch.info.title,
                ch.info.custom_url.as_deref().unwrap_or(""),
                ch.info.id
            );
        }
        Commands::Whoami { json } => {
            let ch = Channel::connect(sa, Some(&token_file), Some(&client_secret)).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&ch.info)?);
            } else {
                println!(
                    "{} ({}) | id={} | subscribers={:?} | videos={:?}",
                    ch.info.title,
                    ch.info.custom_url.as_deref().unwrap_or(""),
                    ch.info.id,
                    ch.info.subscriber_count,
                    ch.info.video_count
                );
            }
        }
        Commands::Comments { action } => {
            let ch = Channel::connect(sa, Some(&token_file), Some(&client_secret)).await?;
            match action {
                CommentsCmd::List {
                    moderation_status,
                    video_id,
                    limit,
                    json,
                    markdown,
                } => {
                    let items = ch
                        .list_comment_threads(
                            moderation_status.as_deref(),
                            video_id.as_deref(),
                            limit,
                        )
                        .await?;
                    if json {
                        println!("{}", serde_json::to_string_pretty(&items)?);
                    } else if markdown {
                        if !items.is_empty() {
                            println!(
                                "## {} YouTube comment(s) ({})\n",
                                items.len(),
                                moderation_status.as_deref().unwrap_or("all")
                            );
                            for (idx, c) in items.iter().enumerate() {
                                let vid = c.video_id.as_deref().unwrap_or("");
                                let vtitle = c.video_title.as_deref().unwrap_or(vid);
                                let author = c.author_display_name.as_deref().unwrap_or("?");
                                let pub_at = c.published_at.as_deref().unwrap_or("?");
                                println!("### {}. {} ({})", idx + 1, author, pub_at);
                                if !vid.is_empty() {
                                    println!("- **Video:** [{vtitle}](https://www.youtube.com/watch?v={vid})");
                                }
                                println!("- **Comment ID:** `{}`", c.comment_id);
                                if let Some(status) = &c.moderation_status {
                                    println!("- **Status:** `{status}`");
                                }
                                println!();
                                for line in c.text_original.lines() {
                                    println!("> {line}");
                                }
                                println!();
                                println!(
                                    "Approve/reject: `video_curation comments moderate --id {} --status published|rejected`",
                                    c.comment_id
                                );
                                println!();
                            }
                        }
                    } else if items.is_empty() {
                        println!("No comment threads found.");
                    } else {
                        for (idx, c) in items.iter().enumerate() {
                            println!(
                                "[{}] id={} | status={} | author={} | video={} ({})",
                                idx + 1,
                                c.comment_id,
                                c.moderation_status.as_deref().unwrap_or("?"),
                                c.author_display_name.as_deref().unwrap_or("?"),
                                c.video_title.as_deref().unwrap_or("?"),
                                c.video_id.as_deref().unwrap_or("?"),
                            );
                            println!("    published={}", c.published_at.as_deref().unwrap_or("?"));
                            println!("    text={}", c.text_original);
                        }
                    }
                }
                CommentsCmd::Moderate {
                    ids,
                    status,
                    ban_author,
                    dry_run,
                } => {
                    if dry_run {
                        println!(
                            "[DRY-RUN] Would set moderation_status={status} (ban_author={ban_author}) on ids={ids:?}"
                        );
                    } else {
                        ch.set_comment_moderation_status(&ids, &status, ban_author)
                            .await?;
                        println!("Updated moderation_status={status} for {} comment(s).", ids.len());
                    }
                }
                CommentsCmd::Reply {
                    parent_id,
                    body,
                    body_file,
                    llm_name,
                    prompt,
                    dry_run,
                } => {
                    let raw = match (body, body_file) {
                        (Some(b), _) => b,
                        (None, Some(path)) => std::fs::read_to_string(&path)
                            .with_context(|| format!("Reading {}", path.display()))?,
                        (None, None) => anyhow::bail!("Provide either --body or --body-file"),
                    };
                    let text = if llm_name.is_some() || prompt.is_some() {
                        prepend_agent_attribution(
                            &raw,
                            llm_name.as_deref().unwrap_or(""),
                            prompt.as_deref().unwrap_or(""),
                        )?
                    } else {
                        raw
                    };
                    if dry_run {
                        println!("[DRY-RUN] Would reply to parent_id={parent_id}:\n---\n{text}\n---");
                    } else {
                        let inserted = ch.reply_to_comment(&parent_id, &text).await?;
                        println!("Posted reply id={}", inserted.id.as_deref().unwrap_or("?"));
                    }
                }
            }
        }
        Commands::Videos {
            action:
                VideosCmd::StudioSetup {
                    video_id,
                    import_from,
                    playlist_name,
                    replace_existing,
                    keep_headed,
                    cdp_url,
                },
        } => {
            let res = configure_youtube_studio(&StudioSetupOptions {
                video_id,
                import_from,
                playlist_names: playlist_name,
                replace_existing,
                keep_headed,
                cdp_url,
            })
            .await?;
            println!("{}", serde_json::to_string_pretty(&res)?);
        }
        Commands::Videos { action } => {
            let mut ch = Channel::connect(sa, Some(&token_file), Some(&client_secret)).await?;
            match action {
                VideosCmd::List { limit, json } => {
                    ch.set_uploaded_videos().await?;
                    let vids: Vec<_> = ch.uploaded_vids.into_iter().take(limit).collect();
                    if json {
                        println!("{}", serde_json::to_string_pretty(&vids)?);
                    } else {
                        for v in vids {
                            println!(
                                "{} | {} | status={} | privacy={}",
                                v.id.as_deref().unwrap_or("?"),
                                v.title.as_deref().unwrap_or("?"),
                                v.upload_status,
                                v.privacy
                            );
                        }
                    }
                }
                VideosCmd::Get { video_id } => {
                    let vid = YtVideo::from_id(&ch.hub, &video_id).await?;
                    println!("{}", serde_json::to_string_pretty(&vid)?);
                }
                VideosCmd::Update {
                    video_id,
                    title,
                    description,
                    description_file,
                    tags,
                    privacy,
                    publish_at,
                    publish_in_hours,
                    dry_run,
                } => {
                    let mut vid = YtVideo::from_id(&ch.hub, &video_id).await?;
                    let has_snippet_change =
                        title.is_some() || description.is_some() || description_file.is_some() || tags.is_some();
                    if let Some(t) = title {
                        vid.title = Some(t);
                    }
                    match (description, description_file) {
                        (Some(d), _) => vid.description = Some(d),
                        (None, Some(path)) => {
                            vid.description = Some(
                                std::fs::read_to_string(&path)
                                    .with_context(|| format!("Reading {}", path.display()))?,
                            );
                        }
                        (None, None) => {}
                    }
                    if let Some(t) = tags {
                        vid.tags = if t.is_empty() { None } else { Some(t) };
                    }
                    let resolved_publish_at = match (publish_at, publish_in_hours) {
                        (Some(ts), _) => Some(ts),
                        (None, Some(hrs)) => {
                            let dt = chrono::Utc::now() + chrono::Duration::hours(hrs);
                            Some(dt.to_rfc3339())
                        }
                        (None, None) => None,
                    };
                    let has_status_change = privacy.is_some() || resolved_publish_at.is_some();
                    vid.apply_status_update(privacy, resolved_publish_at);
                    if dry_run {
                        println!("[DRY-RUN] Would update {video_id} -> {}", serde_json::to_string_pretty(&vid)?);
                    } else {
                        if has_snippet_change || !has_status_change {
                            let updated = vid.sync_metadata_to_youtube(&ch.hub).await?;
                            println!(
                                "Updated video snippet id={} title={:?}",
                                updated.id.as_deref().unwrap_or(&video_id),
                                updated.snippet.and_then(|s| s.title)
                            );
                        }
                        if has_status_change {
                            let updated = vid.set_youtube_privacy(&ch.hub).await?;
                            println!(
                                "Updated video status id={} privacy={:?} publish_at={:?}",
                                updated.id.as_deref().unwrap_or(&video_id),
                                updated.status.as_ref().and_then(|s| s.privacy_status.clone()),
                                updated.status.as_ref().and_then(|s| s.publish_at)
                            );
                        }
                    }
                }
                VideosCmd::Upload {
                    file,
                    title,
                    description,
                    description_file,
                    tags,
                    category_id,
                    privacy,
                    default_audio_language,
                    default_language,
                    publish_at,
                    publish_in_hours,
                    made_for_kids,
                    playlist_id,
                    caption_file,
                    caption_lang,
                    dry_run,
                } => {
                    let desc = match (description, description_file) {
                        (Some(d), _) => Some(d),
                        (None, Some(path)) => Some(
                            std::fs::read_to_string(&path)
                                .with_context(|| format!("Reading {}", path.display()))?,
                        ),
                        (None, None) => None,
                    };
                    let resolved_publish_at = match (publish_at, publish_in_hours) {
                        (Some(ts), _) => Some(ts),
                        (None, Some(hrs)) => {
                            let dt = chrono::Utc::now() + chrono::Duration::hours(hrs);
                            Some(dt.to_rfc3339())
                        }
                        (None, None) => None,
                    };
                    let effective_privacy = if resolved_publish_at.is_some() {
                        "private".to_string()
                    } else {
                        privacy
                    };
                    let mut vid = YtVideo {
                        title: Some(title),
                        description: desc,
                        tags: if tags.is_empty() { None } else { Some(tags) },
                        category_id,
                        privacy: effective_privacy,
                        default_audio_language,
                        default_language,
                        publish_at: resolved_publish_at,
                        made_for_kids,
                        ..Default::default()
                    };
                    if dry_run {
                        println!("[DRY-RUN] Would upload {} as {:?}", file.display(), vid);
                        if let Some(pid) = &playlist_id {
                            println!("[DRY-RUN] Would add to playlist {pid}");
                        }
                        if let Some(cf) = &caption_file {
                            println!("[DRY-RUN] Would upload caption {} (lang={caption_lang})", cf.display());
                        }
                    } else {
                        let id = vid.initialize_upload(&ch.hub, &file).await?;
                        println!("Uploaded video id={id}");
                        if let Some(pid) = &playlist_id {
                            let item = ch.add_video_to_playlist(pid, &id, None).await?;
                            println!("Added to playlist {pid} (item_id={:?})", item.item_id);
                        }
                        if let Some(cf) = &caption_file {
                            let cid = ch.upload_caption(&id, &caption_lang, "", cf, false).await?;
                            println!("Uploaded caption id={cid} (lang={caption_lang})");
                        }
                    }
                }
                VideosCmd::StudioSetup { .. } => unreachable!(),
            }
        }
        Commands::Playlists { action } => {
            let mut ch = Channel::connect(sa, Some(&token_file), Some(&client_secret)).await?;
            match action {
                PlaylistsCmd::List { json } => {
                    ch.set_playlists().await?;
                    if json {
                        println!("{}", serde_json::to_string_pretty(&ch.playlists)?);
                    } else {
                        for pl in ch.playlists {
                            println!(
                                "{} | {} | items={}",
                                pl.id.as_deref().unwrap_or("?"),
                                pl.title,
                                pl.items.len()
                            );
                        }
                    }
                }
                PlaylistsCmd::AddVideo {
                    playlist_id,
                    video_id,
                    position,
                    dry_run,
                } => {
                    if dry_run {
                        println!("[DRY-RUN] Would add video {video_id} to playlist {playlist_id} (position={position:?})");
                    } else {
                        let item = ch.add_video_to_playlist(&playlist_id, &video_id, position).await?;
                        println!("Added video {video_id} to playlist {playlist_id} (item_id={:?})", item.item_id);
                    }
                }
            }
        }
        Commands::Captions { action } => {
            let ch = Channel::connect(sa, Some(&token_file), Some(&client_secret)).await?;
            match action {
                CaptionsCmd::Upload {
                    video_id,
                    file,
                    language,
                    name,
                    draft,
                    dry_run,
                } => {
                    if dry_run {
                        println!("[DRY-RUN] Would upload caption {} (lang={language}, draft={draft}) to video {video_id}", file.display());
                    } else {
                        let cid = ch.upload_caption(&video_id, &language, &name, &file, draft).await?;
                        println!("Uploaded caption id={cid}");
                    }
                }
                CaptionsCmd::Update {
                    caption_id,
                    file,
                    draft,
                    dry_run,
                } => {
                    if dry_run {
                        println!("[DRY-RUN] Would update caption {caption_id} from {} (draft={draft:?})", file.display());
                    } else {
                        let cid = ch.update_caption(&caption_id, &file, draft).await?;
                        println!("Updated caption id={cid}");
                    }
                }
            }
        }
        Commands::Rgveda {
            repo_path,
            mandala,
            dry_run,
            action,
        } => {
            let mut ch = Channel::connect(sa, Some(&token_file), Some(&client_secret)).await?;
            ch.set_uploaded_videos().await?;
            ch.set_playlists().await?;
            let repo = RgvedaRepo::new(&[repo_path]);
            match action {
                RgvedaCmd::UploadMandala => {
                    let missing = repo.upload_mandala_videos(mandala, &ch, dry_run).await?;
                    println!("Missing/processed videos: {missing:?}");
                }
                RgvedaCmd::SetMandalaPlaylist => {
                    if dry_run {
                        println!("[DRY-RUN] Would update mandala {mandala} playlist.");
                    } else {
                        repo.set_mandala_videos_in_playlist(mandala, &ch).await?;
                        println!("Updated mandala {mandala} playlist.");
                    }
                }
                RgvedaCmd::UpdateMetadata => {
                    if dry_run {
                        println!("[DRY-RUN] Would update Rgveda metadata.");
                    } else {
                        let n = repo.update_video_metadatas(&ch).await?;
                        println!("Updated metadata on {n} video(s).");
                    }
                }
                RgvedaCmd::UpdatePrivacy => {
                    if dry_run {
                        println!("[DRY-RUN] Would update Rgveda privacy.");
                    } else {
                        let n = repo.update_video_privacy(&ch).await?;
                        println!("Updated privacy on {n} video(s).");
                    }
                }
            }
        }
        Commands::Probe { file } => {
            let info = probe_media(&file)?;
            println!("{}", serde_json::to_string_pretty(&info)?);
        }
        Commands::SlideClip {
            image,
            audio,
            duration,
            atempo,
            delay_ms,
            fps,
            target_lufs,
            no_loudnorm,
            output,
        } => {
            render_slide_clip(
                &image,
                audio.as_deref(),
                duration,
                atempo,
                delay_ms,
                fps,
                if no_loudnorm { None } else { Some(target_lufs) },
                &output,
            )?;
            println!("Rendered slide clip: {}", output.display());
        }
        Commands::Concat {
            clip,
            width,
            height,
            fps,
            crf,
            target_lufs,
            no_loudnorm,
            output,
        } => {
            let specs: Vec<ConcatClipSpec> = clip
                .iter()
                .map(|s| ConcatClipSpec::parse(s))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            concat_videos(
                &specs,
                &output,
                width,
                height,
                fps,
                crf,
                if no_loudnorm { None } else { Some(target_lufs) },
            )?;
            println!("Concatenated {} clip(s) -> {}", specs.len(), output.display());
        }
        Commands::Srt { action } => match action {
            SrtCmd::MergeChunks {
                chunk,
                max_chars,
                max_dur,
                max_line,
                output,
            } => {
                let mut chunks = Vec::with_capacity(chunk.len());
                for p in &chunk {
                    let raw = std::fs::read_to_string(p)
                        .with_context(|| format!("Reading {}", p.display()))?;
                    let ch: SubtitleChunk = serde_json::from_str(&raw)
                        .with_context(|| format!("Parsing JSON {}", p.display()))?;
                    chunks.push(ch);
                }
                let cues = merge_chunk_cues(&chunks, max_chars, max_dur, max_line);
                write_srt(&output, &cues)?;
                println!("Wrote {} SRT cue(s) -> {}", cues.len(), output.display());
            }
            SrtCmd::Validate { file } => {
                let raw = std::fs::read_to_string(&file)
                    .with_context(|| format!("Reading {}", file.display()))?;
                let cues = parse_srt(&raw)?;
                let short_cues = cues.iter().filter(|c| (c.end_secs - c.start_secs) < 1.2).count();
                let long_cues = cues.iter().filter(|c| c.text.replace('\n', " ").chars().count() > 90).count();
                println!(
                    "Valid SRT: {} cue(s) in {} (short<1.2s={}, long>90ch={})",
                    cues.len(),
                    file.display(),
                    short_cues,
                    long_cues
                );
            }
        },
        Commands::TtsClean {
            input,
            output,
            fade_ms,
            silence_db,
        } => {
            clean_tts_audio(&input, &output, fade_ms, silence_db)?;
            println!("Cleaned TTS WAV -> {}", output.display());
        }
        Commands::ChimeWav {
            output,
            duration,
            sample_rate,
        } => {
            generate_chime_wav(&output, duration, sample_rate)?;
            println!("Generated chime WAV -> {}", output.display());
        }
        Commands::TtsGen {
            text,
            text_file,
            output,
            model,
            language_code,
            voice,
            with_chime,
            chime_wav,
            lead_ms,
            gap_ms,
            fade_ms,
            silence_db,
            verify_accent,
            tokens_file,
        } => {
            let content = match (text, text_file) {
                (Some(t), _) => t,
                (None, Some(p)) => std::fs::read_to_string(&p)
                    .with_context(|| format!("Reading {}", p.display()))?,
                (None, None) => anyhow::bail!("Provide either --text or --text-file"),
            };
            let key_used = synthesize_gemini_tts(&TtsGenOptions {
                text: content,
                output: output.clone(),
                model,
                language_code,
                voice_name: voice,
                with_chime,
                chime_wav,
                lead_ms,
                gap_ms,
                fade_ms,
                silence_db,
                verify_accent,
                tokens_path: tokens_file,
                ..Default::default()
            })
            .await?;
            println!("Generated TTS WAV via {key_used} -> {}", output.display());
        }
        Commands::AudioAudit {
            input,
            model,
            prompt,
            tokens_file,
        } => {
            let (report, key_used) = audit_audio_pronunciation(&AudioAuditOptions {
                input,
                model,
                prompt,
                tokens_path: tokens_file,
            })
            .await?;
            println!("Audio audit via {key_used}:\n{report}");
        }
        Commands::DeckBuild {
            manifest,
            work_dir,
            output,
            srt,
            tokens_file,
            force_tts,
        } => {
            let summary = build_deck(
                &manifest,
                &work_dir,
                &output,
                srt.as_deref(),
                tokens_file.as_deref(),
                force_tts,
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&summary)?);
        }
        Commands::PhoneRecord {
            output,
            initial_pause_ms,
            scroll,
            time_limit,
            bit_rate,
            stay_awake,
        } => {
            let steps: Vec<AdbScrollStep> = scroll
                .iter()
                .map(|s| AdbScrollStep::parse(s))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            adb_record_screen(&output, initial_pause_ms, &steps, time_limit, bit_rate, stay_awake)?;
            println!("Recorded phone screen -> {}", output.display());
        }
        Commands::RedactOverlay {
            input,
            start,
            duration,
            crop,
            redact,
            panel_image,
            overlay_w,
            overlay_h,
            overlay_x,
            overlay_y,
            fps,
            crf,
            output,
        } => {
            let rects: Vec<RedactRect> = redact
                .iter()
                .map(|s| RedactRect::parse(s))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            render_redacted_overlay(
                &input,
                &output,
                start,
                duration,
                crop.as_deref(),
                &rects,
                panel_image.as_deref(),
                overlay_w,
                overlay_h,
                overlay_x,
                overlay_y,
                fps,
                crf,
            )?;
            println!("Rendered redacted overlay -> {}", output.display());
        }
        Commands::ArchiveUpgrade {
            map_path,
            item,
            dir_filter,
            target_res,
            cookies,
            stage_dir,
            limit,
            sleep_requests,
            sync_map,
            dry_run,
        } => {
            let summary = run_archive_upgrade(&UpgradeOptions {
                map_path: map_path.unwrap_or_else(default_yt_map_path),
                item,
                dir_filter,
                target_res,
                cookies: Some(cookies.unwrap_or_else(default_cookies_path)),
                stage_dir,
                limit,
                sleep_requests,
                sync_map,
                dry_run,
            })?;
            println!(
                "Archive upgrade summary: candidates={}, upgraded={}, failed={}",
                summary.candidates, summary.upgraded, summary.failed
            );
        }
    }

    Ok(())
}
