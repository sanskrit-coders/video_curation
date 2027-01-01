use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use google_youtube3::api::{
    Caption, CaptionSnippet, Comment, CommentSnippet, CommentThread, Playlist as ApiPlaylist,
    PlaylistItem as ApiPlaylistItem, PlaylistItemSnippet, PlaylistSnippet, PlaylistStatus,
    ResourceId, Video as ApiVideo, VideoSnippet, VideoStatus,
};
use serde::{Deserialize, Serialize};

use crate::auth::{build_youtube_hub, YouTubeHub, DEFAULT_SCOPE_FORCE_SSL};
use crate::error::{Result, VideoCurationError};

pub const OK_UPLOAD_STATUS: &[&str] = &["uploaded", "processed"];

const DISALLOWED_HARNESS_NAMES: &[&str] = &[
    "antigravity",
    "opencode",
    "copilot",
    "kilo",
    "muse",
    "vibe",
    "junie",
    "intellij air",
    "claude code",
];

pub fn format_agent_attribution(llm_name: &str, prompt: &str) -> Result<String> {
    let clean_llm = llm_name.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean_llm.is_empty() {
        return Err(VideoCurationError::InvalidInput(
            "llm_name must be a non-empty LLM model name (e.g. 'Gemini 4 Hydrogen').".to_string(),
        ));
    }
    let lowered = clean_llm.to_lowercase();
    if DISALLOWED_HARNESS_NAMES.contains(&lowered.as_str()) {
        return Err(VideoCurationError::InvalidInput(format!(
            "{clean_llm:?} is a harness/client name, not the underlying LLM model name."
        )));
    }
    let clean_prompt = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    Ok(format!(
        "Sent by {clean_llm} on behest of vishvAsa's prompt - {{{clean_prompt}}}"
    ))
}

pub fn prepend_agent_attribution(body: &str, llm_name: &str, prompt: &str) -> Result<String> {
    let header = format_agent_attribution(llm_name, prompt)?;
    let stripped = body.trim_start_matches(['\r', '\n']);
    if stripped.starts_with(&header) {
        return Ok(body.to_string());
    }
    Ok(format!("{header}\n\n{stripped}"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YtVideo {
    pub id: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub tags: Option<Vec<String>>,
    pub category_id: String,
    pub privacy: String,
    pub upload_status: String,
    #[serde(default)]
    pub default_audio_language: Option<String>,
    #[serde(default)]
    pub default_language: Option<String>,
    #[serde(default)]
    pub publish_at: Option<String>,
    #[serde(default)]
    pub made_for_kids: Option<bool>,
}

impl Default for YtVideo {
    fn default() -> Self {
        Self {
            id: None,
            title: None,
            description: None,
            tags: None,
            category_id: "1".to_string(),
            privacy: "public".to_string(),
            upload_status: "uploaded".to_string(),
            default_audio_language: None,
            default_language: None,
            publish_at: None,
            made_for_kids: None,
        }
    }
}

impl YtVideo {
    pub fn from_api(video: &ApiVideo) -> Self {
        let snippet = video.snippet.as_ref();
        let status = video.status.as_ref();
        Self {
            id: video.id.clone(),
            title: snippet.and_then(|s| s.title.clone()),
            description: snippet.and_then(|s| s.description.clone()),
            tags: snippet.and_then(|s| s.tags.clone()),
            category_id: snippet
                .and_then(|s| s.category_id.clone())
                .unwrap_or_else(|| "1".to_string()),
            privacy: status
                .and_then(|s| s.privacy_status.clone())
                .unwrap_or_else(|| "public".to_string()),
            upload_status: status
                .and_then(|s| s.upload_status.clone())
                .unwrap_or_else(|| "uploaded".to_string()),
            default_audio_language: snippet.and_then(|s| s.default_audio_language.clone()),
            default_language: snippet.and_then(|s| s.default_language.clone()),
            publish_at: status
                .and_then(|s| s.publish_at)
                .map(|dt| dt.to_rfc3339()),
            made_for_kids: status.and_then(|s| s.self_declared_made_for_kids),
        }
    }

    pub async fn from_id(hub: &YouTubeHub, id: &str) -> Result<Self> {
        let mut video = Self {
            id: Some(id.to_string()),
            ..Default::default()
        };
        video.sync_from_youtube(hub, "snippet,status").await?;
        Ok(video)
    }

    pub async fn sync_from_youtube(&mut self, hub: &YouTubeHub, part: &str) -> Result<()> {
        let id = self
            .id
            .as_deref()
            .ok_or_else(|| VideoCurationError::InvalidInput("YtVideo has no id".into()))?;
        let parts: Vec<String> = part.split(',').map(|s| s.trim().to_string()).collect();
        let (_, resp) = hub
            .videos()
            .list(&parts)
            .add_id(id)
            .add_scope(DEFAULT_SCOPE_FORCE_SSL)
            .doit()
            .await?;
        let items = resp.items.unwrap_or_default();
        let first = items
            .first()
            .ok_or_else(|| VideoCurationError::NotFound(format!("Video {id} not found")))?;
        *self = Self::from_api(first);
        Ok(())
    }

    pub async fn initialize_upload(&mut self, hub: &YouTubeHub, filepath: &Path) -> Result<String> {
        let parsed_publish_at = match self.publish_at.as_deref() {
            Some(ts) => Some(
                chrono::DateTime::parse_from_rfc3339(ts)
                    .map_err(|e| {
                        VideoCurationError::InvalidInput(format!(
                            "Invalid publish_at RFC3339 timestamp {ts:?}: {e}"
                        ))
                    })?
                    .with_timezone(&chrono::Utc),
            ),
            None => None,
        };
        let privacy_status = if parsed_publish_at.is_some() {
            "private".to_string()
        } else {
            self.privacy.clone()
        };
        let req = ApiVideo {
            snippet: Some(VideoSnippet {
                title: self.title.clone(),
                description: self.description.clone(),
                tags: self.tags.clone(),
                category_id: Some(self.category_id.clone()),
                default_audio_language: self.default_audio_language.clone(),
                default_language: self.default_language.clone(),
                ..Default::default()
            }),
            status: Some(VideoStatus {
                privacy_status: Some(privacy_status),
                publish_at: parsed_publish_at,
                self_declared_made_for_kids: self.made_for_kids,
                ..Default::default()
            }),
            ..Default::default()
        };

        let mime_type: mime::Mime = "video/mp4"
            .parse()
            .map_err(|e| VideoCurationError::InvalidInput(format!("Invalid mime: {e}")))?;

        let max_retries = 10u32;
        for attempt in 0..=max_retries {
            let file = std::fs::File::open(filepath)?;
            match hub
                .videos()
                .insert(req.clone())
                .add_scope(DEFAULT_SCOPE_FORCE_SSL)
                .upload_resumable(file, mime_type.clone())
                .await
            {
                Ok((_, uploaded)) => {
                    let vid = uploaded.id.ok_or_else(|| {
                        VideoCurationError::InvalidInput(
                            "Upload response missing video id".to_string(),
                        )
                    })?;
                    self.id = Some(vid.clone());
                    return Ok(vid);
                }
                Err(e) if attempt < max_retries => {
                    let max_sleep = 2f64.powi(attempt as i32 + 1);
                    let jitter = rand::random::<f64>() * max_sleep;
                    eprintln!("Upload attempt {attempt} failed ({e}); retrying in {jitter:.2}s...");
                    tokio::time::sleep(Duration::from_secs_f64(jitter)).await;
                }
                Err(e) => return Err(e.into()),
            }
        }
        unreachable!()
    }

    pub async fn sync_metadata_to_youtube(&self, hub: &YouTubeHub) -> Result<ApiVideo> {
        let id = self
            .id
            .as_deref()
            .ok_or_else(|| VideoCurationError::InvalidInput("YtVideo has no id".into()))?;
        let req = ApiVideo {
            id: Some(id.to_string()),
            snippet: Some(VideoSnippet {
                title: self.title.clone(),
                description: self.description.clone(),
                tags: self.tags.clone(),
                category_id: Some(self.category_id.clone()),
                default_language: self.default_language.clone(),
                default_audio_language: self.default_audio_language.clone(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (_, updated) = hub
            .videos()
            .update(req)
            .add_scope(DEFAULT_SCOPE_FORCE_SSL)
            .doit()
            .await?;
        Ok(updated)
    }

    pub async fn set_youtube_privacy(&self, hub: &YouTubeHub) -> Result<ApiVideo> {
        let id = self
            .id
            .as_deref()
            .ok_or_else(|| VideoCurationError::InvalidInput("YtVideo has no id".into()))?;
        let parsed_publish_at = self
            .publish_at
            .as_deref()
            .map(chrono::DateTime::parse_from_rfc3339)
            .transpose()
            .map_err(|e| VideoCurationError::InvalidInput(format!("Invalid publish_at RFC3339: {e}")))?
            .map(|dt| dt.with_timezone(&chrono::Utc));
        let privacy_status = if parsed_publish_at.is_some() {
            "private".to_string()
        } else {
            self.privacy.clone()
        };
        let req = ApiVideo {
            id: Some(id.to_string()),
            status: Some(VideoStatus {
                privacy_status: Some(privacy_status),
                publish_at: parsed_publish_at,
                self_declared_made_for_kids: self.made_for_kids,
                ..Default::default()
            }),
            ..Default::default()
        };
        let (_, updated) = hub
            .videos()
            .update(req)
            .add_scope(DEFAULT_SCOPE_FORCE_SSL)
            .doit()
            .await?;
        Ok(updated)
    }

    pub fn apply_status_update(&mut self, privacy: Option<String>, publish_at: Option<String>) {
        if let Some(ts) = publish_at {
            self.publish_at = Some(ts);
            self.privacy = "private".to_string();
        } else if let Some(p) = privacy {
            self.publish_at = None;
            self.privacy = p;
        }
    }

    pub async fn delete(&self, hub: &YouTubeHub) -> Result<()> {
        let id = self
            .id
            .as_deref()
            .ok_or_else(|| VideoCurationError::InvalidInput("YtVideo has no id".into()))?;
        hub.videos()
            .delete(id)
            .add_scope(DEFAULT_SCOPE_FORCE_SSL)
            .doit()
            .await?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistItem {
    pub item_id: Option<String>,
    pub video_id: String,
    pub playlist_id: String,
    pub title: Option<String>,
    pub position: i64,
}

impl PlaylistItem {
    pub fn from_api(item: &ApiPlaylistItem) -> Option<Self> {
        let snippet = item.snippet.as_ref()?;
        let video_id = snippet
            .resource_id
            .as_ref()
            .and_then(|r| r.video_id.clone())?;
        let playlist_id = snippet.playlist_id.clone().unwrap_or_default();
        Some(Self {
            item_id: item.id.clone(),
            video_id,
            playlist_id,
            title: snippet.title.clone(),
            position: snippet.position.unwrap_or(0) as i64,
        })
    }

    pub fn to_api(&self) -> ApiPlaylistItem {
        ApiPlaylistItem {
            id: self.item_id.clone(),
            snippet: Some(PlaylistItemSnippet {
                playlist_id: Some(self.playlist_id.clone()),
                position: Some(self.position as u32),
                resource_id: Some(ResourceId {
                    kind: Some("youtube#video".to_string()),
                    video_id: Some(self.video_id.clone()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Playlist {
    pub id: Option<String>,
    pub title: String,
    pub description: Option<String>,
    pub tags: Vec<String>,
    pub privacy: String,
    pub items: Vec<PlaylistItem>,
}

impl Playlist {
    pub fn new(
        id: Option<String>,
        title: String,
        description: Option<String>,
        tags: Vec<String>,
        privacy: String,
    ) -> Self {
        Self {
            id,
            title,
            description,
            tags,
            privacy,
            items: Vec::new(),
        }
    }

    pub fn from_api(pl: &ApiPlaylist) -> Self {
        let snippet = pl.snippet.as_ref();
        let status = pl.status.as_ref();
        Self {
            id: pl.id.clone(),
            title: snippet.and_then(|s| s.title.clone()).unwrap_or_default(),
            description: snippet.and_then(|s| s.description.clone()),
            tags: snippet.and_then(|s| s.tags.clone()).unwrap_or_default(),
            privacy: status
                .and_then(|s| s.privacy_status.clone())
                .unwrap_or_else(|| "public".to_string()),
            items: Vec::new(),
        }
    }

    pub async fn sync_items_from_youtube(&mut self, hub: &YouTubeHub) -> Result<()> {
        let playlist_id = self
            .id
            .as_deref()
            .ok_or_else(|| VideoCurationError::InvalidInput("Playlist has no id".into()))?;
        let parts = vec!["snippet".to_string()];
        let mut collected = Vec::new();
        let mut page_token: Option<String> = None;

        loop {
            let mut call = hub
                .playlist_items()
                .list(&parts)
                .playlist_id(playlist_id)
                .max_results(50)
                .add_scope(DEFAULT_SCOPE_FORCE_SSL);
            if let Some(tok) = page_token.as_deref() {
                call = call.page_token(tok);
            }
            let (_, resp) = call.doit().await?;
            for item in resp.items.unwrap_or_default() {
                if let Some(pi) = PlaylistItem::from_api(&item) {
                    collected.push(pi);
                }
            }
            page_token = resp.next_page_token;
            if page_token.is_none() {
                break;
            }
        }
        collected.sort_by_key(|i| i.position);
        self.items = collected;
        Ok(())
    }

    pub async fn add_video_yt(
        &mut self,
        hub: &YouTubeHub,
        video_id: &str,
        position: usize,
    ) -> Result<PlaylistItem> {
        let playlist_id = self
            .id
            .as_deref()
            .ok_or_else(|| VideoCurationError::InvalidInput("Playlist has no id".into()))?
            .to_string();
        let req = ApiPlaylistItem {
            snippet: Some(PlaylistItemSnippet {
                playlist_id: Some(playlist_id),
                position: Some(position as u32),
                resource_id: Some(ResourceId {
                    kind: Some("youtube#video".to_string()),
                    video_id: Some(video_id.to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (_, inserted) = hub
            .playlist_items()
            .insert(req)
            .add_scope(DEFAULT_SCOPE_FORCE_SSL)
            .doit()
            .await?;
        let mut item = PlaylistItem::from_api(&inserted).ok_or_else(|| {
            VideoCurationError::InvalidInput("Inserted playlistItem missing fields".into())
        })?;
        item.position = position as i64;
        let idx = position.min(self.items.len());
        self.items.insert(idx, item.clone());
        Ok(item)
    }

    pub async fn add_videos(&mut self, hub: &YouTubeHub, video_ids: &[String]) -> Result<()> {
        for (pos, vid) in video_ids.iter().enumerate() {
            self.add_video_yt(hub, vid, pos).await?;
        }
        Ok(())
    }

    pub async fn delete_item_at(&mut self, hub: &YouTubeHub, index: usize) -> Result<()> {
        let item_id = self.items[index]
            .item_id
            .clone()
            .ok_or_else(|| VideoCurationError::InvalidInput("PlaylistItem has no item_id".into()))?;
        hub.playlist_items()
            .delete(&item_id)
            .add_scope(DEFAULT_SCOPE_FORCE_SSL)
            .doit()
            .await?;
        self.items.remove(index);
        for (idx, item) in self.items.iter_mut().enumerate().skip(index) {
            item.position = idx as i64;
        }
        Ok(())
    }

    pub async fn clear_items(&mut self, hub: &YouTubeHub) -> Result<()> {
        while !self.items.is_empty() {
            self.delete_item_at(hub, 0).await?;
        }
        Ok(())
    }

    pub async fn set_videos(&mut self, hub: &YouTubeHub, video_ids: &[String]) -> Result<()> {
        let wanted: BTreeSet<String> = video_ids.iter().cloned().collect();
        if self.get_video_ids() != wanted {
            self.clear_items(hub).await?;
            self.add_videos(hub, video_ids).await?;
        }
        Ok(())
    }

    pub async fn deduplicate(&mut self, hub: &YouTubeHub) -> Result<()> {
        let mut seen = BTreeSet::new();
        let mut i = 0;
        while i < self.items.len() {
            if !seen.insert(self.items[i].video_id.clone()) {
                self.delete_item_at(hub, i).await?;
            } else {
                i += 1;
            }
        }
        Ok(())
    }

    pub async fn add_to_youtube(&mut self, hub: &YouTubeHub) -> Result<String> {
        let req = ApiPlaylist {
            snippet: Some(PlaylistSnippet {
                title: Some(self.title.clone()),
                description: self.description.clone(),
                tags: if self.tags.is_empty() {
                    None
                } else {
                    Some(self.tags.clone())
                },
                ..Default::default()
            }),
            status: Some(PlaylistStatus {
                privacy_status: Some(self.privacy.clone()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (_, created) = hub
            .playlists()
            .insert(req)
            .add_scope(DEFAULT_SCOPE_FORCE_SSL)
            .doit()
            .await?;
        let id = created
            .id
            .ok_or_else(|| VideoCurationError::InvalidInput("Created playlist missing id".into()))?;
        self.id = Some(id.clone());
        Ok(id)
    }

    pub async fn sync_metadata_to_youtube(&self, hub: &YouTubeHub) -> Result<ApiPlaylist> {
        let id = self
            .id
            .as_deref()
            .ok_or_else(|| VideoCurationError::InvalidInput("Playlist has no id".into()))?;
        let req = ApiPlaylist {
            id: Some(id.to_string()),
            snippet: Some(PlaylistSnippet {
                title: Some(self.title.clone()),
                description: self.description.clone(),
                tags: if self.tags.is_empty() {
                    None
                } else {
                    Some(self.tags.clone())
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        let (_, updated) = hub
            .playlists()
            .update(req)
            .add_scope(DEFAULT_SCOPE_FORCE_SSL)
            .doit()
            .await?;
        Ok(updated)
    }

    pub fn get_video_ids(&self) -> BTreeSet<String> {
        self.items.iter().map(|i| i.video_id.clone()).collect()
    }

    pub async fn get_videos(&self, hub: &YouTubeHub, part: &str) -> Result<Vec<YtVideo>> {
        let ids: Vec<String> = self.get_video_ids().into_iter().collect();
        let parts: Vec<String> = part.split(',').map(|s| s.trim().to_string()).collect();
        let mut out = Vec::new();
        for chunk in ids.chunks(50) {
            let mut call = hub
                .videos()
                .list(&parts)
                .add_scope(DEFAULT_SCOPE_FORCE_SSL);
            for id in chunk {
                call = call.add_id(id);
            }
            let (_, resp) = call.doit().await?;
            for v in resp.items.unwrap_or_default() {
                out.push(YtVideo::from_api(&v));
            }
        }
        Ok(out)
    }

    pub async fn get_uploaded(&self, hub: &YouTubeHub) -> Result<Vec<YtVideo>> {
        let videos = self.get_videos(hub, "snippet,status").await?;
        Ok(videos
            .into_iter()
            .filter(|v| OK_UPLOAD_STATUS.contains(&v.upload_status.as_str()))
            .collect())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelInfo {
    pub id: String,
    pub title: String,
    pub custom_url: Option<String>,
    pub uploads_playlist_id: Option<String>,
    pub subscriber_count: Option<u64>,
    pub video_count: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommentSummary {
    pub thread_id: String,
    pub comment_id: String,
    pub video_id: Option<String>,
    pub video_title: Option<String>,
    pub author_display_name: Option<String>,
    pub author_channel_url: Option<String>,
    pub text_original: String,
    pub published_at: Option<String>,
    pub updated_at: Option<String>,
    pub moderation_status: Option<String>,
    pub total_reply_count: Option<u32>,
}

pub struct Channel {
    pub hub: YouTubeHub,
    pub info: ChannelInfo,
    pub uploads_playlist: Option<Playlist>,
    pub uploaded_vids: Vec<YtVideo>,
    pub playlists: Vec<Playlist>,
}

impl Channel {
    pub async fn connect(
        service_account_file: Option<&Path>,
        token_file_path: Option<&Path>,
        client_secret_file: Option<&Path>,
    ) -> Result<Self> {
        let (mut hub, _auth) =
            build_youtube_hub(service_account_file, token_file_path, client_secret_file).await?;
        let parts = vec![
            "id".to_string(),
            "snippet".to_string(),
            "contentDetails".to_string(),
            "statistics".to_string(),
        ];
        let resp = match hub
            .channels()
            .list(&parts)
            .mine(true)
            .add_scope(DEFAULT_SCOPE_FORCE_SSL)
            .doit()
            .await
        {
            Ok((_, r)) => r,
            Err(first_err) => {
                let ext_fallback = client_secret_file
                    .filter(|p| p.file_name().and_then(|n| n.to_str()) == Some("ocr_app_oauth.json"))
                    .and_then(|p| p.parent().map(|dir| dir.join("ocr_app_oauth_external.json")))
                    .filter(|p| p.exists());
                if let Some(ext_cs) = ext_fallback {
                    let (ext_hub, _) = build_youtube_hub(
                        service_account_file,
                        token_file_path,
                        Some(ext_cs.as_path()),
                    )
                    .await?;
                    match ext_hub
                        .channels()
                        .list(&parts)
                        .mine(true)
                        .add_scope(DEFAULT_SCOPE_FORCE_SSL)
                        .doit()
                        .await
                    {
                        Ok((_, r)) => {
                            eprintln!(
                                "Note: youtube_tokens.json matched legacy ocr_app_oauth_external.json; run `video_curation auth --all-personal` to migrate to Personal-mode ocr_app_oauth.json."
                            );
                            hub = ext_hub;
                            r
                        }
                        Err(_) => return Err(first_err.into()),
                    }
                } else {
                    return Err(first_err.into());
                }
            }
        };
        let items = resp.items.unwrap_or_default();
        let ch = items
            .first()
            .ok_or_else(|| VideoCurationError::NotFound("No YouTube channel for account".into()))?;
        let id = ch.id.clone().unwrap_or_default();
        let snippet = ch.snippet.as_ref();
        let stats = ch.statistics.as_ref();
        let uploads_id = ch
            .content_details
            .as_ref()
            .and_then(|cd| cd.related_playlists.as_ref())
            .and_then(|rp| rp.uploads.clone());
        let info = ChannelInfo {
            id,
            title: snippet.and_then(|s| s.title.clone()).unwrap_or_default(),
            custom_url: snippet.and_then(|s| s.custom_url.clone()),
            uploads_playlist_id: uploads_id.clone(),
            subscriber_count: stats.and_then(|s| s.subscriber_count),
            video_count: stats.and_then(|s| s.video_count),
        };
        let uploads_playlist = match uploads_id {
            Some(pid) => {
                let mut pl = Playlist::new(
                    Some(pid),
                    "Uploads".to_string(),
                    None,
                    Vec::new(),
                    "public".to_string(),
                );
                pl.sync_items_from_youtube(&hub).await?;
                Some(pl)
            }
            None => None,
        };
        Ok(Self {
            hub,
            info,
            uploads_playlist,
            uploaded_vids: Vec::new(),
            playlists: Vec::new(),
        })
    }

    pub async fn set_uploaded_videos(&mut self) -> Result<()> {
        if let Some(pl) = &self.uploads_playlist {
            self.uploaded_vids = pl.get_uploaded(&self.hub).await?;
        }
        Ok(())
    }

    pub async fn set_playlists(&mut self) -> Result<()> {
        let parts = vec!["snippet".to_string(), "status".to_string()];
        let mut out = Vec::new();
        let mut page_token: Option<String> = None;
        loop {
            let mut call = self
                .hub
                .playlists()
                .list(&parts)
                .mine(true)
                .max_results(50)
                .add_scope(DEFAULT_SCOPE_FORCE_SSL);
            if let Some(tok) = page_token.as_deref() {
                call = call.page_token(tok);
            }
            let (_, resp) = call.doit().await?;
            for pl in resp.items.unwrap_or_default() {
                let mut p = Playlist::from_api(&pl);
                if p.id.is_some() {
                    p.sync_items_from_youtube(&self.hub).await?;
                }
                out.push(p);
            }
            page_token = resp.next_page_token;
            if page_token.is_none() {
                break;
            }
        }
        self.playlists = out;
        Ok(())
    }

    pub async fn delete_rejected_videos(&mut self, dry_run: bool) -> Result<Vec<String>> {
        let mut deleted = Vec::new();
        if let Some(pl) = &self.uploads_playlist {
            let videos = pl.get_videos(&self.hub, "snippet,status").await?;
            for v in videos {
                if v.upload_status == "rejected" {
                    if let Some(id) = &v.id {
                        deleted.push(id.clone());
                        if !dry_run {
                            v.delete(&self.hub).await?;
                        }
                    }
                }
            }
        }
        if !dry_run {
            self.set_uploaded_videos().await?;
        }
        Ok(deleted)
    }

    pub async fn list_comment_threads(
        &self,
        moderation_status: Option<&str>,
        video_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<CommentSummary>> {
        let parts = vec!["snippet".to_string(), "replies".to_string()];
        let mut summaries = Vec::new();
        let mut page_token: Option<String> = None;

        loop {
            let remaining = limit.saturating_sub(summaries.len());
            if remaining == 0 {
                break;
            }
            let batch = remaining.min(100) as u32;
            let mut call = self
                .hub
                .comment_threads()
                .list(&parts)
                .max_results(batch)
                .add_scope(DEFAULT_SCOPE_FORCE_SSL);
            if let Some(vid) = video_id {
                call = call.video_id(vid);
            } else {
                call = call.all_threads_related_to_channel_id(&self.info.id);
            }
            if let Some(ms) = moderation_status {
                call = call.moderation_status(ms);
            }
            if let Some(tok) = page_token.as_deref() {
                call = call.page_token(tok);
            }
            let (_, resp) = call.doit().await?;
            for thread in resp.items.unwrap_or_default() {
                if let Some(sum) = summarize_comment_thread(&thread) {
                    summaries.push(sum);
                }
            }
            page_token = resp.next_page_token;
            if page_token.is_none() || summaries.len() >= limit {
                break;
            }
        }

        // Enrich with video titles in batches of 50.
        let video_ids: BTreeSet<String> = summaries
            .iter()
            .filter_map(|s| s.video_id.clone())
            .collect();
        if !video_ids.is_empty() {
            let title_map = self.fetch_video_titles(&video_ids).await.unwrap_or_default();
            for sum in &mut summaries {
                if let Some(vid) = &sum.video_id {
                    sum.video_title = title_map.get(vid).cloned();
                }
            }
        }

        Ok(summaries)
    }

    async fn fetch_video_titles(&self, ids: &BTreeSet<String>) -> Result<BTreeMap<String, String>> {
        let id_vec: Vec<String> = ids.iter().cloned().collect();
        let parts = vec!["snippet".to_string()];
        let mut map = BTreeMap::new();
        for chunk in id_vec.chunks(50) {
            let mut call = self
                .hub
                .videos()
                .list(&parts)
                .add_scope(DEFAULT_SCOPE_FORCE_SSL);
            for id in chunk {
                call = call.add_id(id);
            }
            let (_, resp) = call.doit().await?;
            for v in resp.items.unwrap_or_default() {
                if let (Some(id), Some(title)) = (v.id, v.snippet.and_then(|s| s.title)) {
                    map.insert(id, title);
                }
            }
        }
        Ok(map)
    }

    pub async fn set_comment_moderation_status(
        &self,
        comment_ids: &[String],
        moderation_status: &str,
        ban_author: bool,
    ) -> Result<()> {
        if !matches!(
            moderation_status,
            "published" | "rejected" | "heldForReview"
        ) {
            return Err(VideoCurationError::InvalidInput(format!(
                "Invalid moderation status {moderation_status:?}; expected published|rejected|heldForReview"
            )));
        }
        if ban_author && moderation_status != "rejected" {
            return Err(VideoCurationError::InvalidInput(
                "--ban-author is only valid with --status rejected".into(),
            ));
        }
        let ids_vec = comment_ids.to_vec();
        let mut call = self
            .hub
            .comments()
            .set_moderation_status(&ids_vec, moderation_status)
            .add_scope(DEFAULT_SCOPE_FORCE_SSL);
        if ban_author {
            call = call.ban_author(true);
        }
        call.doit().await?;
        Ok(())
    }

    pub async fn reply_to_comment(&self, parent_id: &str, text: &str) -> Result<Comment> {
        let req = Comment {
            snippet: Some(CommentSnippet {
                parent_id: Some(parent_id.to_string()),
                text_original: Some(text.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (_, inserted) = self
            .hub
            .comments()
            .insert(req)
            .add_scope(DEFAULT_SCOPE_FORCE_SSL)
            .doit()
            .await?;
        Ok(inserted)
    }

    pub async fn add_video_to_playlist(
        &self,
        playlist_id: &str,
        video_id: &str,
        position: Option<usize>,
    ) -> Result<PlaylistItem> {
        let req = ApiPlaylistItem {
            snippet: Some(PlaylistItemSnippet {
                playlist_id: Some(playlist_id.to_string()),
                position: position.map(|p| p as u32),
                resource_id: Some(ResourceId {
                    kind: Some("youtube#video".to_string()),
                    video_id: Some(video_id.to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (_, inserted) = self
            .hub
            .playlist_items()
            .insert(req)
            .add_scope(DEFAULT_SCOPE_FORCE_SSL)
            .doit()
            .await?;
        PlaylistItem::from_api(&inserted).ok_or_else(|| {
            VideoCurationError::InvalidInput("Inserted playlistItem missing fields".into())
        })
    }

    pub async fn upload_caption(
        &self,
        video_id: &str,
        language: &str,
        name: &str,
        filepath: &Path,
        is_draft: bool,
    ) -> Result<String> {
        let req = Caption {
            snippet: Some(CaptionSnippet {
                video_id: Some(video_id.to_string()),
                language: Some(language.to_string()),
                name: Some(name.to_string()),
                is_draft: Some(is_draft),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mime_type: mime::Mime = "application/octet-stream"
            .parse()
            .map_err(|e| VideoCurationError::InvalidInput(format!("Invalid mime: {e}")))?;
        let file = std::fs::File::open(filepath)?;
        let (_, uploaded) = self
            .hub
            .captions()
            .insert(req)
            .sync(false)
            .add_scope(DEFAULT_SCOPE_FORCE_SSL)
            .upload(file, mime_type)
            .await?;
        uploaded
            .id
            .ok_or_else(|| VideoCurationError::InvalidInput("Caption upload missing id".into()))
    }

    pub async fn update_caption(
        &self,
        caption_id: &str,
        filepath: &Path,
        is_draft: Option<bool>,
    ) -> Result<String> {
        let req = Caption {
            id: Some(caption_id.to_string()),
            snippet: is_draft.map(|d| CaptionSnippet {
                is_draft: Some(d),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mime_type: mime::Mime = "application/octet-stream"
            .parse()
            .map_err(|e| VideoCurationError::InvalidInput(format!("Invalid mime: {e}")))?;
        let file = std::fs::File::open(filepath)?;
        let (_, updated) = self
            .hub
            .captions()
            .update(req)
            .sync(false)
            .add_scope(DEFAULT_SCOPE_FORCE_SSL)
            .upload(file, mime_type)
            .await?;
        Ok(updated.id.unwrap_or_else(|| caption_id.to_string()))
    }
}

fn summarize_comment_thread(thread: &CommentThread) -> Option<CommentSummary> {
    let ts = thread.snippet.as_ref()?;
    let top = ts.top_level_comment.as_ref()?;
    let cs = top.snippet.as_ref()?;
    Some(CommentSummary {
        thread_id: thread.id.clone().unwrap_or_default(),
        comment_id: top.id.clone().unwrap_or_default(),
        video_id: ts.video_id.clone().or_else(|| cs.video_id.clone()),
        video_title: None,
        author_display_name: cs.author_display_name.clone(),
        author_channel_url: cs.author_channel_url.clone(),
        text_original: cs
            .text_original
            .clone()
            .or_else(|| cs.text_display.clone())
            .unwrap_or_default(),
        published_at: cs.published_at.map(|d| d.to_rfc3339()),
        updated_at: cs.updated_at.map(|d| d.to_rfc3339()),
        moderation_status: cs.moderation_status.clone(),
        total_reply_count: ts.total_reply_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_attribution_valid_and_rejects_harness() {
        let out = prepend_agent_attribution("Namaste", "Gemini 4 Hydrogen", "check comments").unwrap();
        assert_eq!(
            out,
            "Sent by Gemini 4 Hydrogen on behest of vishvAsa's prompt - {check comments}\n\nNamaste"
        );
        assert!(format_agent_attribution("Antigravity", "x").is_err());
        assert!(format_agent_attribution("OpenCode", "x").is_err());
    }

    #[test]
    fn test_apply_status_update_clears_publish_at_on_explicit_privacy() {
        let mut vid = YtVideo {
            id: Some("U00tCrRcXTc".into()),
            privacy: "private".into(),
            publish_at: Some("2026-12-25T14:55:27+00:00".into()),
            ..Default::default()
        };

        vid.apply_status_update(Some("public".into()), None);
        assert_eq!(vid.privacy, "public");
        assert_eq!(vid.publish_at, None);

        vid.apply_status_update(Some("public".into()), Some("2026-12-26T00:00:00Z".into()));
        assert_eq!(vid.privacy, "private");
        assert_eq!(vid.publish_at.as_deref(), Some("2026-12-26T00:00:00Z"));
    }
}
