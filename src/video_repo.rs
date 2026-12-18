use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// A local repository of `.mp4` video files across one or more directories.
#[derive(Debug, Clone)]
pub struct VideoRepo {
    pub repo_paths: Vec<PathBuf>,
    pub base_mp4_file_paths: Vec<PathBuf>,
    pub title_to_path: BTreeMap<String, PathBuf>,
    pub archive_item: Option<String>,
}

impl VideoRepo {
    pub fn new<P: AsRef<Path>>(repo_paths: &[P], archive_item: Option<String>) -> Self {
        let paths: Vec<PathBuf> = repo_paths.iter().map(|p| p.as_ref().to_path_buf()).collect();
        let mut base_mp4_file_paths = Vec::new();
        for dir in &paths {
            let mut entries: Vec<PathBuf> = match std::fs::read_dir(dir) {
                Ok(rd) => rd
                    .filter_map(|e| e.ok().map(|x| x.path()))
                    .filter(|p| {
                        p.is_file()
                            && p.extension()
                                .and_then(|ext| ext.to_str())
                                .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4"))
                    })
                    .collect(),
                Err(_) => Vec::new(),
            };
            entries.sort();
            base_mp4_file_paths.extend(entries);
        }

        let mut title_to_path = BTreeMap::new();
        for filepath in &base_mp4_file_paths {
            let title = Self::get_title_from_path(filepath);
            title_to_path.insert(title, filepath.clone());
        }

        Self {
            repo_paths: paths,
            base_mp4_file_paths,
            title_to_path,
            archive_item,
        }
    }

    pub fn get_title_from_path(filepath: &Path) -> String {
        let stem = filepath
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        stem.replace('_', " ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn test_video_repo_scans_and_maps_titles() {
        let uniq = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let tmp = std::env::temp_dir().join(format!("video_repo_test_{uniq}"));
        std::fs::create_dir_all(&tmp).unwrap();
        File::create(tmp.join("RIGSS_01_001.mp4")).unwrap();
        File::create(tmp.join("RIGSS_01_002.MP4")).unwrap();
        File::create(tmp.join("notes.txt")).unwrap();

        let repo = VideoRepo::new(&[&tmp], None);
        assert_eq!(repo.base_mp4_file_paths.len(), 2);
        assert!(repo.title_to_path.contains_key("RIGSS 01 001"));
        assert!(repo.title_to_path.contains_key("RIGSS 01 002"));

        std::fs::remove_dir_all(&tmp).unwrap();
    }
}
