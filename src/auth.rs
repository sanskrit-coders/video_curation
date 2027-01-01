use std::path::{Path, PathBuf};

use google_youtube3::hyper_rustls::{self, HttpsConnector};
use google_youtube3::hyper_util::client::legacy::connect::HttpConnector;
use google_youtube3::yup_oauth2::authenticator::Authenticator;
use google_youtube3::yup_oauth2::authenticator_delegate::InstalledFlowDelegate;
use google_youtube3::yup_oauth2::authorized_user::AuthorizedUserSecret;
use google_youtube3::yup_oauth2::{
    self, AuthorizedUserAuthenticator, InstalledFlowAuthenticator,
    InstalledFlowReturnMethod, ServiceAccountAuthenticator,
};
use google_youtube3::YouTube;

use crate::error::{Result, VideoCurationError};

pub const DEFAULT_SCOPE_FORCE_SSL: &str = "https://www.googleapis.com/auth/youtube.force-ssl";
pub const DEFAULT_SCOPE_YOUTUBE: &str = "https://www.googleapis.com/auth/youtube";
pub const PERSONAL_SCOPES: &[&str] = &[
    "https://www.googleapis.com/auth/drive",
    "https://www.googleapis.com/auth/gmail.readonly",
    "https://www.googleapis.com/auth/gmail.send",
    "https://www.googleapis.com/auth/gmail.modify",
    "https://www.googleapis.com/auth/youtube.force-ssl",
    "https://www.googleapis.com/auth/calendar",
    "https://www.googleapis.com/auth/contacts.readonly",
    "https://www.googleapis.com/auth/webmasters",
    "https://www.googleapis.com/auth/siteverification",
];

pub const DEFAULT_CLIENT_SECRET_REL: &str =
    "gitland/vvasuki-git/sysconf/kunchikA/google/proofing/ocr_app_oauth.json";
pub const DEFAULT_TOKEN_REL: &str =
    "gitland/vvasuki-git/sysconf/kunchikA/google/proofing/youtube_tokens.json";
pub const DEFAULT_PERSONAL_TOKEN_REL: &str =
    "gitland/vvasuki-git/sysconf/kunchikA/google/proofing/personal_tokens.json";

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

struct NonInteractiveFlowDelegate;

impl InstalledFlowDelegate for NonInteractiveFlowDelegate {
    fn present_user_url<'a>(
        &'a self,
        _url: &'a str,
        _need_code: bool,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = std::result::Result<String, String>> + Send + 'a>> {
        Box::pin(async {
            Err("Interactive OAuth consent required; run `video_curation auth` interactively.".to_string())
        })
    }
}

pub fn is_authorized_user_json(path: &Path) -> bool {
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

fn try_authorized_user_secret(path: &Path, required_scope: Option<&str>) -> Option<AuthorizedUserSecret> {
    if !path.exists() || !is_authorized_user_json(path) {
        return None;
    }
    let raw = std::fs::read_to_string(path).ok()?;
    let mut val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    if let (Some(req), Some(arr)) = (required_scope, val.get("scopes").and_then(|s| s.as_array())) {
        let has_req = arr.iter().any(|item| item.as_str() == Some(req));
        if !has_req {
            return None;
        }
    }
    if let Some(obj) = val.as_object_mut() {
        obj.entry("type".to_string())
            .or_insert_with(|| serde_json::Value::String("authorized_user".to_string()));
    }
    serde_json::from_value(val).ok()
}

pub fn is_yup_oauth2_cache(path: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(serde_json::Value::Array(entries)) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return false;
    };
    entries.iter().any(|entry| {
        entry
            .get("token")
            .and_then(|t| t.as_object())
            .is_some_and(|tok| {
                tok.get("refresh_token")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.trim().is_empty())
                    || tok
                        .get("access_token")
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| !s.trim().is_empty())
            })
    })
}

fn personal_token_candidates(resolved_token: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(v) = std::env::var("GOOGLE_PERSONAL_TOKEN_PATH") {
        let t = v.trim();
        if !t.is_empty() {
            out.push(expand_tilde(t));
        }
    }
    if let Some(parent) = resolved_token.parent() {
        out.push(parent.join("personal_tokens.json"));
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    out.push(PathBuf::from(home).join(DEFAULT_PERSONAL_TOKEN_REL));
    out
}

pub async fn build_authenticator(
    service_account_file: Option<&Path>,
    token_file_path: Option<&Path>,
    client_secret_file: Option<&Path>,
) -> Result<Authenticator<HttpsClientConnector>> {
    build_authenticator_with_mode(service_account_file, token_file_path, client_secret_file, false).await
}

pub async fn build_authenticator_with_mode(
    service_account_file: Option<&Path>,
    token_file_path: Option<&Path>,
    client_secret_file: Option<&Path>,
    interactive: bool,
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

    if let Some(secret) = try_authorized_user_secret(&resolved_token, Some(DEFAULT_SCOPE_FORCE_SSL)) {
        return AuthorizedUserAuthenticator::builder(secret)
            .build()
            .await
            .map_err(|e| VideoCurationError::Auth(format!("AuthorizedUser auth failed: {e}")));
    }

    for cand in personal_token_candidates(&resolved_token) {
        if cand != resolved_token {
            if let Some(secret) = try_authorized_user_secret(&cand, Some(DEFAULT_SCOPE_FORCE_SSL)) {
                return AuthorizedUserAuthenticator::builder(secret)
                    .build()
                    .await
                    .map_err(|e| VideoCurationError::Auth(format!("AuthorizedUser auth failed: {e}")));
            }
        }
    }

    if !interactive && !is_yup_oauth2_cache(&resolved_token) {
        return Err(VideoCurationError::Auth(format!(
            "Valid YouTube OAuth token not found at {}. Run `video_curation auth` interactively.",
            resolved_token.display()
        )));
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

    let mut builder = InstalledFlowAuthenticator::builder(app_secret, InstalledFlowReturnMethod::HTTPRedirect)
        .persist_tokens_to_disk(&resolved_token);
    if !interactive {
        builder = builder.flow_delegate(Box::new(NonInteractiveFlowDelegate));
    }
    builder
        .build()
        .await
        .map_err(|e| VideoCurationError::Auth(format!("InstalledFlow auth build failed: {e}")))
}

pub async fn consent_to_authorized_user(
    client_secret_file: &Path,
    out_paths: &[&Path],
    scopes: &[&str],
) -> Result<()> {
    ensure_crypto_provider();
    let app_secret = yup_oauth2::read_application_secret(client_secret_file)
        .await
        .map_err(|e| {
            VideoCurationError::Auth(format!(
                "Failed reading OAuth client secret {}: {e}",
                client_secret_file.display()
            ))
        })?;
    let tmp_cache = std::env::temp_dir().join(format!("vc_oauth_{}.json", std::process::id()));
    let _ = std::fs::remove_file(&tmp_cache);

    let auth = InstalledFlowAuthenticator::builder(app_secret.clone(), InstalledFlowReturnMethod::HTTPRedirect)
        .persist_tokens_to_disk(&tmp_cache)
        .build()
        .await
        .map_err(|e| VideoCurationError::Auth(format!("InstalledFlow auth build failed: {e}")))?;

    let _tok = auth
        .token(scopes)
        .await
        .map_err(|e| VideoCurationError::Auth(format!("OAuth consent failed: {e}")))?;

    let raw = std::fs::read_to_string(&tmp_cache)?;
    let _ = std::fs::remove_file(&tmp_cache);
    let entries: serde_json::Value = serde_json::from_str(&raw)?;
    let refresh_token = entries
        .as_array()
        .and_then(|arr| {
            arr.iter().find_map(|e| {
                e.get("token")
                    .and_then(|t| t.get("refresh_token"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            })
        })
        .ok_or_else(|| {
            VideoCurationError::Auth(
                "Google OAuth response did not include refresh_token (revoke prior app access or ensure access_type=offline).".into(),
            )
        })?;

    let out_json = serde_json::json!({
        "type": "authorized_user",
        "client_id": app_secret.client_id,
        "client_secret": app_secret.client_secret,
        "token_uri": app_secret.token_uri,
        "refresh_token": refresh_token,
        "scopes": scopes,
    });
    let serialized = serde_json::to_string_pretty(&out_json)?;
    for p in out_paths {
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(p, &serialized)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600));
        }
    }
    Ok(())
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
