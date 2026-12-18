use std::path::{Path, PathBuf};

use google_youtube3::hyper_rustls::{self, HttpsConnector};
use google_youtube3::hyper_util::client::legacy::connect::HttpConnector;
use google_youtube3::yup_oauth2::authenticator::Authenticator;
use google_youtube3::yup_oauth2::authorized_user::AuthorizedUserSecret;
use google_youtube3::yup_oauth2::{
    self, AuthorizedUserAuthenticator, InstalledFlowAuthenticator,
    InstalledFlowReturnMethod, ServiceAccountAuthenticator,
};
use google_youtube3::YouTube;

use crate::error::{Result, VideoCurationError};

pub const DEFAULT_SCOPE_FORCE_SSL: &str = "https://www.googleapis.com/auth/youtube.force-ssl";
pub const DEFAULT_SCOPE_YOUTUBE: &str = "https://www.googleapis.com/auth/youtube";

pub const DEFAULT_CLIENT_SECRET_REL: &str =
    "gitland/vvasuki-git/sysconf/kunchikA/google/proofing/ocr_app_oauth.json";
pub const DEFAULT_TOKEN_REL: &str =
    "gitland/vvasuki-git/sysconf/kunchikA/google/proofing/youtube_tokens.json";

pub type HttpsClientConnector = HttpsConnector<HttpConnector>;
pub type YouTubeHub = YouTube<HttpsClientConnector>;

pub fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(path)
}

pub fn default_client_secret_path() -> PathBuf {
    if let Ok(val) = std::env::var("YOUTUBE_OAUTH_CLIENT") {
        if !val.trim().is_empty() {
            return expand_tilde(val.trim());
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(DEFAULT_CLIENT_SECRET_REL)
}

pub fn default_token_path(client_secret: Option<&Path>) -> PathBuf {
    if let Ok(val) = std::env::var("YOUTUBE_TOKEN_PATH") {
        if !val.trim().is_empty() {
            return expand_tilde(val.trim());
        }
    }
    if let Some(cs) = client_secret {
        if let Some(parent) = cs.parent() {
            return parent.join("youtube_tokens.json");
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(DEFAULT_TOKEN_REL)
}

#[allow(deprecated)]
pub fn ensure_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

pub fn build_https_connector() -> Result<HttpsClientConnector> {
    ensure_crypto_provider();
    hyper_rustls::HttpsConnectorBuilder::new()
        .with_native_roots()
        .map_err(|e| VideoCurationError::Auth(format!("TLS native roots error: {e}")))?
        .https_or_http()
        .enable_http1()
        .enable_http2()
        .build()
        .pipe(Ok)
}

trait Pipe: Sized {
    fn pipe<U>(self, f: impl FnOnce(Self) -> U) -> U {
        f(self)
    }
}
impl<T> Pipe for T {}

fn is_authorized_user_json(path: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return false;
    };
    val.is_object()
        && val.get("refresh_token").is_some()
        && val.get("client_id").is_some()
        && val.get("client_secret").is_some()
}

pub async fn build_authenticator(
    service_account_file: Option<&Path>,
    token_file_path: Option<&Path>,
    client_secret_file: Option<&Path>,
) -> Result<Authenticator<HttpsClientConnector>> {
    ensure_crypto_provider();

    if let Some(sa_path) = service_account_file {
        if sa_path.exists() {
            let key = yup_oauth2::read_service_account_key(sa_path)
                .await
                .map_err(|e| VideoCurationError::Auth(format!("Failed reading service account key {}: {e}", sa_path.display())))?;
            return ServiceAccountAuthenticator::builder(key)
                .build()
                .await
                .map_err(|e| VideoCurationError::Auth(format!("Service account auth build failed: {e}")));
        }
    }

    let resolved_token = token_file_path
        .map(PathBuf::from)
        .unwrap_or_else(|| default_token_path(client_secret_file));

    if resolved_token.exists() && is_authorized_user_json(&resolved_token) {
        let raw = std::fs::read_to_string(&resolved_token)?;
        let mut val: serde_json::Value = serde_json::from_str(&raw)?;
        if let Some(obj) = val.as_object_mut() {
            obj.entry("type".to_string())
                .or_insert_with(|| serde_json::Value::String("authorized_user".to_string()));
        }
        let secret: AuthorizedUserSecret = serde_json::from_value(val)?;
        return AuthorizedUserAuthenticator::builder(secret)
            .build()
            .await
            .map_err(|e| VideoCurationError::Auth(format!("AuthorizedUser auth failed: {e}")));
    }

    let resolved_secret = client_secret_file
        .map(PathBuf::from)
        .unwrap_or_else(default_client_secret_path);

    if !resolved_secret.exists() {
        return Err(VideoCurationError::Auth(format!(
            "OAuth client secret file not found: {}",
            resolved_secret.display()
        )));
    }

    if let Some(parent) = resolved_token.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let app_secret = yup_oauth2::read_application_secret(&resolved_secret)
        .await
        .map_err(|e| {
            VideoCurationError::Auth(format!(
                "Failed reading OAuth client secret {}: {e}",
                resolved_secret.display()
            ))
        })?;

    InstalledFlowAuthenticator::builder(app_secret, InstalledFlowReturnMethod::HTTPRedirect)
        .persist_tokens_to_disk(&resolved_token)
        .build()
        .await
        .map_err(|e| VideoCurationError::Auth(format!("InstalledFlow auth build failed: {e}")))
}

pub async fn build_youtube_hub(
    service_account_file: Option<&Path>,
    token_file_path: Option<&Path>,
    client_secret_file: Option<&Path>,
) -> Result<(YouTubeHub, Authenticator<HttpsClientConnector>)> {
    let connector = build_https_connector()?;
    let client = google_youtube3::hyper_util::client::legacy::Client::builder(
        google_youtube3::hyper_util::rt::TokioExecutor::new(),
    )
    .build(connector);

    let auth = build_authenticator(service_account_file, token_file_path, client_secret_file).await?;
    let hub = YouTube::new(client, auth.clone());
    Ok((hub, auth))
}
