use thiserror::Error;

#[derive(Debug, Error)]
pub enum VideoCurationError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("YouTube API error: {0}")]
    YouTubeApi(#[from] google_youtube3::Error),

    #[error("Authentication error: {0}")]
    Auth(String),

    #[error("Invalid input: {0}")]
    InvalidInput(String),

    #[error("Not found: {0}")]
    NotFound(String),

    #[error("External tool error: {0}")]
    ExternalTool(String),
}

pub type Result<T> = std::result::Result<T, VideoCurationError>;
