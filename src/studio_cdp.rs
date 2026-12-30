//! Pure-Rust Chrome DevTools Protocol (CDP) automation for post-upload YouTube Studio
//! configuration (comment moderation -> Hold all, end-screen import with aspect-ratio
//! mismatch fallback to Playlist + Subscribe) via `chrome-agent` (`127.0.0.1:9222`).

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::error::{Result, VideoCurationError};

pub const DEFAULT_CDP_URL: &str = "http://127.0.0.1:9222";

pub const IMPORT_MISMATCH_ERRORS: &[&str] = &[
    "End screen cannot be imported because of mismatching video aspect ratio",
    "mismatching video aspect ratio",
    "End screen cannot be imported",
];

#[derive(Debug, Clone)]
pub struct StudioSetupOptions {
    pub video_id: String,
    pub import_from: String,
    pub playlist_names: Vec<String>,
    pub replace_existing: bool,
    pub keep_headed: bool,
    pub cdp_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StudioSetupResult {
    pub video_id: String,
    pub comment_moderation: String,
    pub endscreen_status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CdpTarget {
    id: String,
    #[serde(rename = "type", default)]
    target_type: String,
    #[serde(default)]
    url: String,
    #[serde(rename = "webSocketDebuggerUrl", default)]
    web_socket_debugger_url: String,
}

fn cdp_http() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| VideoCurationError::ExternalTool(format!("HTTP client build failed: {e}")))
}

pub async fn cdp_is_listening(cdp_url: &str) -> bool {
    let base = cdp_url.trim_end_matches('/');
    let Ok(client) = cdp_http() else {
        return false;
    };
    client
        .get(format!("{base}/json/version"))
        .send()
        .await
        .is_ok_and(|r| r.status().is_success())
}

/// Ensure `chrome-agent` is listening at `cdp_url` (enforcing headless unless `keep_headed`).
pub async fn ensure_chrome_agent(cdp_url: &str, keep_headed: bool) -> Result<()> {
    let is_local = cdp_url.contains("127.0.0.1") || cdp_url.contains("localhost");
    if is_local && !keep_headed {
        if let Some(home) = std::env::var_os("HOME") {
            let launcher = Path::new(&home).join(".local/bin/chrome-agent");
            if launcher.is_file() {
                let st = Command::new(&launcher)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()?;
                if !st.success() {
                    return Err(VideoCurationError::ExternalTool(format!(
                        "{} exited with {:?}",
                        launcher.display(),
                        st.code()
                    )));
                }
            }
        }
    }
    for _ in 0..20 {
        if cdp_is_listening(cdp_url).await {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Err(VideoCurationError::ExternalTool(format!(
        "CDP not reachable at {cdp_url}"
    )))
}

async fn open_target(cdp_url: &str, url: &str) -> Result<CdpTarget> {
    let base = cdp_url.trim_end_matches('/');
    let enc = utf8_percent_encode(url, NON_ALPHANUMERIC).to_string();
    let endpoint = format!("{base}/json/new?{enc}");
    let client = cdp_http()?;
    let resp = client
        .put(&endpoint)
        .send()
        .await
        .map_err(|e| VideoCurationError::ExternalTool(format!("CDP /json/new failed: {e}")))?;
    let resp = if resp.status().as_u16() == 405 {
        client
            .get(&endpoint)
            .send()
            .await
            .map_err(|e| VideoCurationError::ExternalTool(format!("CDP /json/new GET failed: {e}")))?
    } else {
        resp
    };
    if !resp.status().is_success() {
        let st = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(VideoCurationError::ExternalTool(format!(
            "CDP /json/new failed ({st}): {body}"
        )));
    }
    resp.json::<CdpTarget>()
        .await
        .map_err(|e| VideoCurationError::ExternalTool(format!("CDP target JSON parse failed: {e}")))
}

async fn close_target(cdp_url: &str, id: &str) {
    let base = cdp_url.trim_end_matches('/');
    if let Ok(client) = cdp_http() {
        let _ = client.get(format!("{base}/json/close/{id}")).send().await;
    }
}

struct CdpSession {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    next_id: u64,
}

impl CdpSession {
    async fn connect(ws_url: &str) -> Result<Self> {
        let (ws, _) = tokio::time::timeout(
            Duration::from_secs(15),
            tokio_tungstenite::connect_async(ws_url),
        )
        .await
        .map_err(|_| VideoCurationError::ExternalTool(format!("CDP WS timeout: {ws_url}")))?
        .map_err(|e| VideoCurationError::ExternalTool(format!("CDP WS connect failed: {e}")))?;
        Ok(Self { ws, next_id: 1 })
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let payload = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        self.ws
            .send(WsMessage::Text(payload.to_string().into()))
            .await
            .map_err(|e| VideoCurationError::ExternalTool(format!("CDP WS send error: {e}")))?;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while tokio::time::Instant::now() < deadline {
            let frame = tokio::time::timeout(Duration::from_secs(30), self.ws.next())
                .await
                .map_err(|_| VideoCurationError::ExternalTool(format!("CDP {method} timed out")))?;
            let Some(msg_res) = frame else {
                return Err(VideoCurationError::ExternalTool(
                    "CDP WebSocket closed".into(),
                ));
            };
            let msg = msg_res
                .map_err(|e| VideoCurationError::ExternalTool(format!("CDP WS recv error: {e}")))?;
            if let WsMessage::Text(txt) = msg {
                let Ok(v) = serde_json::from_str::<Value>(&txt) else {
                    continue;
                };
                if v.get("id").and_then(|x| x.as_u64()) != Some(id) {
                    continue;
                }
                if let Some(err) = v.get("error") {
                    return Err(VideoCurationError::ExternalTool(format!(
                        "CDP {method} error: {err}"
                    )));
                }
                return Ok(v.get("result").cloned().unwrap_or(Value::Null));
            }
        }
        Err(VideoCurationError::ExternalTool(format!(
            "CDP {method} response timeout"
        )))
    }

    async fn eval_js(&mut self, expression: &str) -> Result<Value> {
        let wrapped = format!("{JS_DEEP_HELPERS}\n{expression}");
        let res = self
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": wrapped,
                    "returnByValue": true,
                    "awaitPromise": true,
                    "userGesture": true,
                }),
            )
            .await?;
        if let Some(exc) = res.get("exceptionDetails") {
            return Err(VideoCurationError::ExternalTool(format!(
                "JS exception: {exc}"
            )));
        }
        Ok(res.pointer("/result/value").cloned().unwrap_or(Value::Null))
    }

    async fn navigate_and_wait(&mut self, url: &str) -> Result<()> {
        self.call("Page.enable", json!({})).await?;
        self.call(
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width": 1360,
                "height": 900,
                "deviceScaleFactor": 1,
                "mobile": false
            }),
        )
        .await?;
        self.call("Page.navigate", json!({ "url": url })).await?;
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            let ready = self
                .eval_js("document.readyState === 'complete' || document.readyState === 'interactive'")
                .await
                .unwrap_or(Value::Bool(false));
            if ready.as_bool() == Some(true) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        tokio::time::sleep(Duration::from_secs(4)).await;
        Ok(())
    }

    async fn press_enter(&mut self) -> Result<()> {
        self.call(
            "Input.dispatchKeyEvent",
            json!({"type": "keyDown", "key": "Enter", "code": "Enter", "windowsVirtualKeyCode": 13}),
        )
        .await?;
        self.call(
            "Input.dispatchKeyEvent",
            json!({"type": "keyUp", "key": "Enter", "code": "Enter", "windowsVirtualKeyCode": 13}),
        )
        .await?;
        Ok(())
    }

    async fn press_escape(&mut self) -> Result<()> {
        self.call(
            "Input.dispatchKeyEvent",
            json!({"type": "keyDown", "key": "Escape", "code": "Escape", "windowsVirtualKeyCode": 27}),
        )
        .await?;
        self.call(
            "Input.dispatchKeyEvent",
            json!({"type": "keyUp", "key": "Escape", "code": "Escape", "windowsVirtualKeyCode": 27}),
        )
        .await?;
        Ok(())
    }

    async fn insert_text(&mut self, text: &str) -> Result<()> {
        self.call("Input.insertText", json!({ "text": text })).await?;
        Ok(())
    }
}

const JS_DEEP_HELPERS: &str = r#"
function deepAll(selector, root = document) {
  const out = [];
  const visit = (node) => {
    if (!node) return;
    if (node.querySelectorAll) {
      for (const el of node.querySelectorAll(selector)) out.push(el);
    }
    const walker = document.createTreeWalker(node, NodeFilter.SHOW_ELEMENT);
    let cur = walker.nextNode();
    while (cur) {
      if (cur.shadowRoot) visit(cur.shadowRoot);
      cur = walker.nextNode();
    }
  };
  visit(root);
  return [...new Set(out)];
}
function isVisible(el) {
  if (!el) return false;
  const st = getComputedStyle(el);
  if (st.display === 'none' || st.visibility === 'hidden' || st.opacity === '0') return false;
  const r = el.getBoundingClientRect();
  return r.width > 0 && r.height > 0;
}
function visibleAll(selector, root = document) {
  return deepAll(selector, root).filter(isVisible);
}
function normText(el) {
  return ((el.innerText || el.textContent || '') + '').replace(/\s+/g, ' ').trim();
}
function findVisibleByText(text, exact = false, root = document) {
  const target = text.trim();
  const interactive = visibleAll('ytcp-button, button, tp-yt-paper-item, ytcp-entity-card, tp-yt-paper-radio-button, a, [role="button"], [role="menuitem"], [role="option"], ytcp-text-menu tp-yt-paper-item', root)
    .filter(el => {
      const t = normText(el);
      return exact ? t === target : t.includes(target);
    });
  if (interactive.length > 0) {
    // Prefer smallest bounding box (innermost interactive element)
    interactive.sort((a, b) => {
      const ra = a.getBoundingClientRect();
      const rb = b.getBoundingClientRect();
      return (ra.width * ra.height) - (rb.width * rb.height);
    });
    return interactive;
  }
  const fallback = visibleAll('div, span', root).filter(el => {
    const t = normText(el);
    return exact ? t === target : t.includes(target);
  });
  fallback.sort((a, b) => {
    const ra = a.getBoundingClientRect();
    const rb = b.getBoundingClientRect();
    return (ra.width * ra.height) - (rb.width * rb.height);
  });
  return fallback;
}
"#;

pub fn contains_import_mismatch_error(text: &str) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    for msg in IMPORT_MISMATCH_ERRORS {
        if lower.contains(&msg.to_ascii_lowercase()) {
            return Some(msg);
        }
    }
    None
}

async fn ensure_hold_all_comments(sess: &mut CdpSession, video_id: &str) -> Result<String> {
    let edit_url = format!("https://studio.youtube.com/video/{video_id}/edit");
    sess.navigate_and_wait(&edit_url).await?;

    // Click "Show more" if visible
    let _ = sess
        .eval_js(
            r#"(() => {
              const sm = findVisibleByText('Show more', true)[0];
              if (sm) { sm.scrollIntoView({block:'center'}); sm.click(); return true; }
              return false;
            })()"#,
        )
        .await?;
    tokio::time::sleep(Duration::from_millis(1500)).await;

    // Scroll "Comments and ratings" into view & inspect Moderation dropdown
    let mod_state = sess
        .eval_js(
            r#"(() => {
              const hdr = findVisibleByText('Comments and ratings', false)[0];
              if (hdr) hdr.scrollIntoView({block:'center'});
              const dd = visibleAll('ytcp-dropdown-trigger').find(e => normText(e).includes('Moderation'));
              if (!dd) return 'missing';
              dd.scrollIntoView({block:'center'});
              if (normText(dd).includes('Hold all')) return 'already';
              dd.click();
              return 'opened';
            })()"#,
        )
        .await?
        .as_str()
        .unwrap_or("missing")
        .to_string();

    if mod_state == "already" {
        return Ok("already Hold all".into());
    }
    if mod_state == "missing" {
        return Ok("WARN: Moderation dropdown not found".into());
    }

    tokio::time::sleep(Duration::from_millis(800)).await;
    let selected = sess
        .eval_js(
            r#"(() => {
              const opt = visibleAll('tp-yt-paper-item').find(e => normText(e).includes('Hold all'));
              if (!opt) return false;
              opt.click();
              return true;
            })()"#,
        )
        .await?
        .as_bool()
        .unwrap_or(false);
    if !selected {
        return Ok("WARN: Hold all option not found".into());
    }

    tokio::time::sleep(Duration::from_millis(800)).await;
    let saved = sess
        .eval_js(
            r#"(() => {
              const sv = visibleAll('#save')[0];
              if (sv && sv.getAttribute('aria-disabled') !== 'true') { sv.click(); return true; }
              return false;
            })()"#,
        )
        .await?
        .as_bool()
        .unwrap_or(false);
    if saved {
        tokio::time::sleep(Duration::from_millis(2500)).await;
        Ok("updated to Hold all".into())
    } else {
        Ok("selected Hold all (Save disabled)".into())
    }
}

async fn close_picker_dialog(sess: &mut CdpSession) -> Result<()> {
    let clicked = sess
        .eval_js(
            r#"(() => {
              const dlgs = visibleAll('tp-yt-paper-dialog');
              const dlg = dlgs[dlgs.length - 1];
              if (!dlg) return false;
              const btn = visibleAll('#close-button, [aria-label="Close"], button', dlg)
                .find(e => e.id === 'close-button' || e.getAttribute('aria-label') === 'Close' || normText(e) === 'Close');
              if (btn) { btn.click(); return true; }
              return false;
            })()"#,
        )
        .await?
        .as_bool()
        .unwrap_or(false);
    if !clicked {
        sess.press_escape().await?;
    }
    tokio::time::sleep(Duration::from_millis(1500)).await;
    Ok(())
}

async fn clear_existing_elements(sess: &mut CdpSession) -> Result<()> {
    for _ in 0..6 {
        let deleted = sess
            .eval_js(
                r#"(() => {
                  const del = visibleAll('ytcp-icon-button#delete, ytcp-icon-button[icon="icons:delete"], [aria-label="Delete element"], [aria-label*="Delete"]')[0];
                  if (!del) return false;
                  del.click();
                  return true;
                })()"#,
            )
            .await?
            .as_bool()
            .unwrap_or(false);
        if !deleted {
            break;
        }
        tokio::time::sleep(Duration::from_millis(800)).await;
    }
    Ok(())
}

async fn add_fallback_elements(sess: &mut CdpSession, playlist_names: &[String]) -> Result<()> {
    let non_empty: Vec<&str> = playlist_names
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if !non_empty.is_empty() {
        for playlist_name in &non_empty {
            let opened_pl = sess
                .eval_js(
                    r#"(() => {
                      const elBtn = findVisibleByText('Element', false)[0];
                      if (!elBtn) return false;
                      elBtn.click();
                      return true;
                    })()"#,
                )
                .await?
                .as_bool()
                .unwrap_or(false);
            if opened_pl {
                tokio::time::sleep(Duration::from_millis(800)).await;
                let _ = sess
                    .eval_js(
                        r#"(() => {
                          const opt = findVisibleByText('Playlist', true)[0];
                          if (opt) opt.click();
                        })()"#,
                    )
                    .await?;
                tokio::time::sleep(Duration::from_millis(2000)).await;
                let pl_lit = serde_json::to_string(playlist_name)?;
                let picked = sess
                    .eval_js(&format!(
                        r#"(() => {{
                          const dlgs = visibleAll('tp-yt-paper-dialog');
                          const dlg = dlgs[dlgs.length - 1] || document;
                          const item = findVisibleByText({pl_lit}, false, dlg)[0];
                          if (item) {{ item.click(); return true; }}
                          return false;
                        }})()"#
                    ))
                    .await?
                    .as_bool()
                    .unwrap_or(false);
                if !picked {
                    close_picker_dialog(sess).await?;
                } else {
                    tokio::time::sleep(Duration::from_millis(1500)).await;
                }
            }
        }
    } else {
        let opened_vid = sess
            .eval_js(
                r#"(() => {
                  const elBtn = findVisibleByText('Element', false)[0];
                  if (!elBtn) return false;
                  elBtn.click();
                  return true;
                })()"#,
            )
            .await?
            .as_bool()
            .unwrap_or(false);
        if opened_vid {
            tokio::time::sleep(Duration::from_millis(800)).await;
            let _ = sess
                .eval_js(
                    r#"(() => {
                      const opt = findVisibleByText('Video', true)[0];
                      if (opt) opt.click();
                    })()"#,
                )
                .await?;
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let _ = sess
                .eval_js(
                    r#"(() => {
                      const best = findVisibleByText('Best for viewer', true)[0];
                      if (best) best.click();
                    })()"#,
                )
                .await?;
            tokio::time::sleep(Duration::from_millis(1000)).await;
        }
    }

    // Add Subscribe element alongside Playlist/Video
    let opened_sub = sess
        .eval_js(
            r#"(() => {
              const elBtn = findVisibleByText('Element', false)[0];
              if (!elBtn) return false;
              elBtn.click();
              return true;
            })()"#,
        )
        .await?
        .as_bool()
        .unwrap_or(false);
    if opened_sub {
        tokio::time::sleep(Duration::from_millis(800)).await;
        let _ = sess
            .eval_js(
                r#"(() => {
                  const sub = findVisibleByText('Subscribe', true)[0];
                  if (sub && sub.getAttribute('aria-disabled') !== 'true') sub.click();
                })()"#,
            )
            .await?;
        tokio::time::sleep(Duration::from_millis(1200)).await;
    }
    Ok(())
}

async fn configure_endscreen(
    sess: &mut CdpSession,
    video_id: &str,
    import_from: &str,
    playlist_names: &[String],
    replace_existing: bool,
) -> Result<String> {
    let edit_url = format!("https://studio.youtube.com/video/{video_id}/edit");
    sess.navigate_and_wait(&edit_url).await?;

    // Wait up to 120s for SD processing (#endscreen-editor-link enabled)
    for _ in 0..24 {
        let ready = sess
            .eval_js(
                r#"(() => {
                  const es = visibleAll('#endscreen-editor-link')[0];
                  return !!es && !es.hasAttribute('disabled') && es.getAttribute('aria-disabled') !== 'true';
                })()"#,
            )
            .await?
            .as_bool()
            .unwrap_or(false);
        if ready {
            break;
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }

    let clicked_es = sess
        .eval_js(
            r#"(() => {
              const es = visibleAll('#endscreen-editor-link')[0];
              if (!es) return false;
              es.scrollIntoView({block:'center'});
              es.click();
              return true;
            })()"#,
        )
        .await?
        .as_bool()
        .unwrap_or(false);
    if !clicked_es {
        return Err(VideoCurationError::NotFound(
            "#endscreen-editor-link not found in Studio".into(),
        ));
    }
    tokio::time::sleep(Duration::from_secs(3)).await;

    let mut has_import = sess
        .eval_js("findVisibleByText('Import from video', false).length > 0")
        .await?
        .as_bool()
        .unwrap_or(false);

    if !has_import {
        if !replace_existing {
            return Ok("already has elements (left intact)".into());
        }
        clear_existing_elements(sess).await?;
        has_import = sess
            .eval_js("findVisibleByText('Import from video', false).length > 0")
            .await?
            .as_bool()
            .unwrap_or(false);
    }

    let mut imported = false;
    if has_import && !import_from.trim().is_empty() {
        let _ = sess
            .eval_js(
                r#"(() => {
                  const imp = findVisibleByText('Import from video', false)[0];
                  if (imp) imp.click();
                })()"#,
            )
            .await?;
        tokio::time::sleep(Duration::from_millis(2500)).await;

        if !import_from.is_empty() {
            let focused = sess
                .eval_js(
                    r#"(() => {
                      const dlgs = visibleAll('tp-yt-paper-dialog');
                      const dlg = dlgs[dlgs.length - 1];
                      if (!dlg) return false;
                      const inp = visibleAll('input', dlg)[0];
                      if (!inp) return false;
                      inp.focus();
                      inp.value = '';
                      inp.dispatchEvent(new Event('input', {bubbles:true, composed:true}));
                      return true;
                    })()"#,
                )
                .await?
                .as_bool()
                .unwrap_or(false);
            if focused {
                sess.insert_text(import_from).await?;
                sess.press_enter().await?;
                tokio::time::sleep(Duration::from_millis(2500)).await;
            }
        }

        let mut card_count = sess
            .eval_js(
                r#"(() => {
                  const dlgs = visibleAll('tp-yt-paper-dialog');
                  const dlg = dlgs[dlgs.length - 1];
                  if (!dlg) return 0;
                  return visibleAll('ytcp-entity-card, .video-card, [role="button"]', dlg).filter(e => deepAll('img', e).length > 0).length;
                })()"#,
            )
            .await?
            .as_u64()
            .unwrap_or(0);

        if card_count == 0 && !import_from.is_empty() {
            let _ = sess
                .eval_js(
                    r#"(() => {
                      const dlgs = visibleAll('tp-yt-paper-dialog');
                      const dlg = dlgs[dlgs.length - 1];
                      if (!dlg) return;
                      const inp = visibleAll('input', dlg)[0];
                      if (inp) {
                        inp.focus();
                        inp.value = '';
                        inp.dispatchEvent(new Event('input', {bubbles:true, composed:true}));
                      }
                    })()"#,
                )
                .await?;
            sess.press_enter().await?;
            tokio::time::sleep(Duration::from_millis(2000)).await;
            card_count = sess
                .eval_js(
                    r#"(() => {
                      const dlgs = visibleAll('tp-yt-paper-dialog');
                      const dlg = dlgs[dlgs.length - 1];
                      if (!dlg) return 0;
                      return visibleAll('ytcp-entity-card, .video-card, [role="button"]', dlg).filter(e => deepAll('img', e).length > 0).length;
                    })()"#,
                )
                .await?
                .as_u64()
                .unwrap_or(0);
        }

        for idx in 0..card_count.min(3) {
            let _ = sess
                .eval_js(&format!(
                    r#"(() => {{
                      const dlgs = visibleAll('tp-yt-paper-dialog');
                      const dlg = dlgs[dlgs.length - 1];
                      if (!dlg) return false;
                      const cards = visibleAll('ytcp-entity-card, .video-card, [role="button"]', dlg).filter(e => deepAll('img', e).length > 0);
                      if (cards[{idx}]) {{ cards[{idx}].click(); return true; }}
                      return false;
                    }})()"#
                ))
                .await?;
            tokio::time::sleep(Duration::from_millis(2500)).await;

            let state = sess
                .eval_js(
                    r#"(() => {
                      const dlgs = visibleAll('tp-yt-paper-dialog');
                      const dlg = dlgs[dlgs.length - 1];
                      const txt = ((dlg ? normText(dlg) : '') + ' ' + normText(document.body));
                      return { dlgOpen: !!dlg, text: txt };
                    })()"#,
                )
                .await?;
            let text = state.get("text").and_then(|v| v.as_str()).unwrap_or("");
            if let Some(msg) = contains_import_mismatch_error(text) {
                eprintln!("End-screen import rejected for candidate #{}: {msg}", idx + 1);
                continue;
            }
            if state.get("dlgOpen").and_then(|v| v.as_bool()) == Some(false) {
                imported = true;
                break;
            }
        }

        if !imported {
            eprintln!("All import candidates rejected/failed; closing picker and building fallback elements.");
            close_picker_dialog(sess).await?;
        }
    }

    if !imported {
        add_fallback_elements(sess, playlist_names).await?;
    }

    let saved = sess
        .eval_js(
            r#"(() => {
              const btns = visibleAll('ytve-endscreen-editor-dialog #save-button, #save-button');
              for (const b of btns) {
                if (b.getAttribute('aria-disabled') !== 'true' && !b.hasAttribute('disabled')) {
                  b.click();
                  return true;
                }
              }
              return false;
            })()"#,
        )
        .await?
        .as_bool()
        .unwrap_or(false);

    if saved {
        tokio::time::sleep(Duration::from_secs(3)).await;
        let non_empty: Vec<&str> = playlist_names
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        Ok(if imported {
            "imported & saved".into()
        } else if !non_empty.is_empty() {
            format!("fallback Playlist({}) + Subscribe saved", non_empty.join(", "))
        } else {
            "fallback Video + Subscribe saved".into()
        })
    } else {
        Ok("unchanged (Save button disabled)".into())
    }
}

pub async fn configure_youtube_studio(opts: &StudioSetupOptions) -> Result<StudioSetupResult> {
    ensure_chrome_agent(&opts.cdp_url, opts.keep_headed).await?;
    let target = open_target(&opts.cdp_url, "about:blank").await?;
    let mut sess = match CdpSession::connect(&target.web_socket_debugger_url).await {
        Ok(s) => s,
        Err(e) => {
            close_target(&opts.cdp_url, &target.id).await;
            return Err(e);
        }
    };

    let res = async {
        let comment_moderation = ensure_hold_all_comments(&mut sess, &opts.video_id).await?;
        let endscreen_status = configure_endscreen(
            &mut sess,
            &opts.video_id,
            &opts.import_from,
            &opts.playlist_names,
            opts.replace_existing,
        )
        .await?;
        Ok(StudioSetupResult {
            video_id: opts.video_id.clone(),
            comment_moderation,
            endscreen_status,
        })
    }
    .await;

    close_target(&opts.cdp_url, &target.id).await;
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_contains_import_mismatch_error() {
        assert_eq!(
            contains_import_mismatch_error(
                "Choose specific video End screen cannot be imported because of mismatching video aspect ratio"
            ),
            Some("End screen cannot be imported because of mismatching video aspect ratio")
        );
        assert_eq!(
            contains_import_mismatch_error("Mismatching Video Aspect Ratio detected"),
            Some("mismatching video aspect ratio")
        );
        assert_eq!(contains_import_mismatch_error("Choose specific video"), None);
    }
}
