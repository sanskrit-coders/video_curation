use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use regex::Regex;

use crate::error::Result;
use crate::video_repo::VideoRepo;
use crate::youtube_client::{Channel, Playlist, YtVideo};

pub const DESCRIPTION: &str = "This was produced by an IGNCA project (http://vedicheritage.gov.in/), funded by the Indian taxpayer. This has been reproduced here for convenience (see our playlists - https://www.youtube.com/channel/UCvxkCVxx8TYFK3UVlBfa9Yw/playlists ). Also see https://archive.org/details/shAkhala-rig-veda-kerala .";

pub fn video_tags() -> Vec<String> {
    vec![
        "RIGSSK".to_string(),
        "Veda".to_string(),
        "वेदाः".to_string(),
    ]
}

pub fn get_video_title(mandala_sukta_id: &str) -> String {
    format!("{mandala_sukta_id} Rigveda Shakala Samhita Kerala Style ऋग्वेद-शकल-संहिता-केरल-शैल्या")
}

pub fn get_playlist_title(mandala_id: &str) -> String {
    format!("{mandala_id} Rigveda Shakala Samhita Kerala Style ऋग्वेद-शकल-संहिता-केरल-शैल्या")
}

pub struct RgvedaRepo {
    pub repo: VideoRepo,
}

impl RgvedaRepo {
    pub fn new(repo_paths: &[PathBuf]) -> Self {
        Self {
            repo: VideoRepo::new(repo_paths, None),
        }
    }

    pub fn get_mandala_videos_map(&self, mandala_id: u32) -> BTreeMap<String, PathBuf> {
        let prefix = format!("RIGSS {mandala_id:02}");
        self.repo
            .title_to_path
            .iter()
            .filter(|(k, _)| k.contains(&prefix))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    pub async fn upload_mandala_videos(
        &self,
        mandala_id: u32,
        yt_channel: &Channel,
        dry_run: bool,
    ) -> Result<Vec<String>> {
        let prefix = format!("RIGSS {mandala_id:02}");
        let re = Regex::new(r"(RIGSS .. ...)").unwrap();
        let yt_ids: BTreeSet<String> = yt_channel
            .uploaded_vids
            .iter()
            .filter_map(|v| v.title.as_deref())
            .filter(|t| t.contains(&prefix))
            .filter_map(|t| re.find(t).map(|m| m.as_str().to_string()))
            .collect();

        let local_map = self.get_mandala_videos_map(mandala_id);
        let mut missing = Vec::new();
        for (title, path) in &local_map {
            if !yt_ids.contains(title) {
                missing.push(title.clone());
                if !dry_run {
                    let mut vid = YtVideo {
                        title: Some(title.clone()),
                        description: Some(DESCRIPTION.to_string()),
                        tags: Some(video_tags()),
                        privacy: "public".to_string(),
                        ..Default::default()
                    };
                    vid.initialize_upload(&yt_channel.hub, path).await?;
                }
            }
        }
        Ok(missing)
    }

    pub async fn update_video_metadatas(&self, yt_channel: &Channel) -> Result<usize> {
        let mut count = 0;
        for vid in &yt_channel.uploaded_vids {
            if let Some(title) = &vid.title {
                if title.contains("RIGSS ") {
                    let mut updated = vid.clone();
                    let key: String = title.chars().take("RIGSS 10 048".len()).collect();
                    updated.title = Some(get_video_title(&key));
                    updated.description = Some(DESCRIPTION.to_string());
                    updated.tags = Some(video_tags());
                    updated.category_id = "27".to_string();
                    updated.sync_metadata_to_youtube(&yt_channel.hub).await?;
                    count += 1;
                }
            }
        }
        Ok(count)
    }

    pub async fn update_video_privacy(&self, yt_channel: &Channel) -> Result<usize> {
        let mut count = 0;
        for vid in &yt_channel.uploaded_vids {
            if vid.title.as_deref().is_some_and(|t| t.contains("RIGSS ")) {
                let mut updated = vid.clone();
                updated.privacy = "public".to_string();
                updated.set_youtube_privacy(&yt_channel.hub).await?;
                count += 1;
            }
        }
        Ok(count)
    }

    pub async fn set_mandala_videos_in_playlist(
        &self,
        mandala_id: u32,
        yt_channel: &Channel,
    ) -> Result<()> {
        let prefix = format!("RIGSS {mandala_id:02}");
        let mut yt_mandala_videos: Vec<&YtVideo> = yt_channel
            .uploaded_vids
            .iter()
            .filter(|v| v.title.as_deref().is_some_and(|t| t.contains(&prefix)))
            .collect();
        yt_mandala_videos.sort_by(|a, b| a.title.cmp(&b.title));

        let mut playlist = match yt_channel
            .playlists
            .iter()
            .find(|p| p.title.contains(&prefix))
            .cloned()
        {
            Some(pl) => pl,
            None => {
                let mut pl = Playlist::new(
                    None,
                    get_playlist_title(&prefix),
                    Some(DESCRIPTION.to_string()),
                    video_tags(),
                    "public".to_string(),
                );
                pl.add_to_youtube(&yt_channel.hub).await?;
                pl
            }
        };

        let video_ids: Vec<String> = yt_mandala_videos
            .iter()
            .filter_map(|v| v.id.clone())
            .collect();
        playlist.set_videos(&yt_channel.hub, &video_ids).await?;
        Ok(())
    }
}
