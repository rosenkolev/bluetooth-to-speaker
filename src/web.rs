//! Web UI and JSON API.

use crate::app::{App, BtCmd};
use crate::config::{safe_alsa_device, safe_alsa_mixer, Config};
use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use std::sync::Arc;

const INDEX: &str = include_str!("../web/index.html");

pub async fn run(app: Arc<App>) {
    let port = app.cfg().http_port;
    let router = Router::new()
        .route("/", get(|| async { ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], INDEX) }))
        .route("/api/state", get(state))
        .route("/api/outputs", get(outputs))
        .route("/api/outputs/enable", post(enable_output))
        .route("/api/outputs/volume", post(output_volume))
        .route("/api/outputs/restore", post(restore_volumes))
        .route("/api/config", get(get_config).put(put_config))
        .route("/api/pair", post(pair))
        .route("/api/pair/cancel", post(pair_cancel))
        .route("/api/volume", post(volume))
        .route("/api/media/{action}", post(media))
        .route("/api/devices/{addr}/{action}", post(device))
        .route("/api/checks", post(run_checks))
        .route("/api/bluetooth-name", post(bluetooth_name))
        .route("/api/links", get(links).put(put_links))
        .layer(axum::middleware::from_fn(web_ui_only))
        .layer(axum::middleware::from_fn(password_check))
        .with_state(app.clone());
    let router = if app.cfg().dlna.enabled { router.merge(crate::dlna::router(app.clone())) } else { router };
    let listener = match tokio::net::TcpListener::bind(("0.0.0.0", port)).await {
        Ok(l) => l,
        Err(e) => {
            log::error!("web UI cannot bind port {port}: {e}");
            return;
        }
    };
    log::info!("web UI on http://0.0.0.0:{port}");
    let service = router.into_make_service_with_connect_info::<std::net::SocketAddr>();
    if let Err(e) = axum::serve(listener, service).await {
        log::error!("web server: {e}");
    }
}

/// Web UI password: `WEB_PASSWORD`, else the Home Assistant app option `web_password`.
/// Empty: none.
pub fn password() -> &'static str {
    static PASSWORD: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    PASSWORD.get_or_init(|| {
        let env = std::env::var("WEB_PASSWORD").ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        env.or_else(|| {
            let dir = std::env::var("DATA_DIR").unwrap_or_else(|_| "/data".into());
            let text = std::fs::read_to_string(std::path::Path::new(&dir).join("options.json")).ok()?;
            let options: serde_json::Value = serde_json::from_str(&text).ok()?;
            options.get("web_password")?.as_str().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
        })
        .unwrap_or_default()
    })
}

/// Home Assistant's ingress proxy on the Supervisor network: its users are logged in already.
const INGRESS_PROXY: std::net::IpAddr = std::net::IpAddr::V4(std::net::Ipv4Addr::new(172, 30, 32, 2));

/// With a password, every API call needs it (`Authorization: Bearer`), except through Home
/// Assistant ingress. Ingress is known by the proxy's address, never by a header.
async fn password_check(req: Request, next: Next) -> Response {
    let wanted = password();
    if wanted.is_empty() || !req.uri().path().starts_with("/api/") {
        return next.run(req).await;
    }
    let peer = req.extensions().get::<ConnectInfo<std::net::SocketAddr>>().map(|c| c.0.ip());
    let ingress = std::env::var("SUPERVISOR_TOKEN").is_ok() && peer == Some(INGRESS_PROXY);
    // The web UI sends it percent-encoded: header values carry only ASCII.
    let given =
        req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "));
    if ingress || given.is_some_and(|g| same(percent_decode(g).trim(), wanted)) {
        return next.run(req).await;
    }
    (StatusCode::UNAUTHORIZED, "password required").into_response()
}

/// `%XX` escapes, as `encodeURIComponent` writes them.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |j: usize| bytes.get(j).and_then(|b| (*b as char).to_digit(16));
        match (bytes[i], hex(i + 1), hex(i + 2)) {
            (b'%', Some(h), Some(l)) => {
                out.push((h * 16 + l) as u8);
                i += 3;
            }
            (b, _, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Compare secrets in time that does not depend on where they differ.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Header the web UI sends with every API call.
const UI_HEADER: &str = "x-web-ui";

/// The API serves the web UI only; Home Assistant and scripts use MQTT. Two checks, both
/// on every call (reads too):
/// - The `X-Web-UI` header. A browser sends a custom header to another site only after a
///   CORS preflight, which this server never answers.
/// - Same origin only. Browsers mark each call with `Sec-Fetch-Site`; anything but
///   `same-origin` (another site, or a sibling host of the same site) is refused. Older
///   browsers without it are checked by `Origin`, which must be this host. Requests through
///   Home Assistant ingress come from the Home Assistant page and are allowed.
///
/// So a page on the internet cannot open pairing or remove phones through the browser of
/// someone at home (cross-site request forgery), nor read the state.
async fn web_ui_only(req: Request, next: Next) -> Response {
    if !req.uri().path().starts_with("/api/") {
        return next.run(req).await;
    }
    if let Err(reason) = from_web_ui(req.headers()) {
        return (StatusCode::FORBIDDEN, reason).into_response();
    }
    next.run(req).await
}

fn from_web_ui(h: &HeaderMap) -> Result<(), &'static str> {
    let text = |name: &str| h.get(name).and_then(|v| v.to_str().ok());
    if text(UI_HEADER) != Some("1") {
        return Err("this API serves the web UI only; use MQTT");
    }
    let ingress = text("x-ingress-path").is_some();
    let same = match text("sec-fetch-site") {
        Some(site) => site == "same-origin",
        None => match (text("origin"), text("host")) {
            (Some(origin), Some(host)) => ingress || origin.split("://").nth(1) == Some(host),
            _ => true, // same-origin GET: browsers send no Origin
        },
    };
    if same {
        Ok(())
    } else {
        Err("only the web UI of this app may call this API")
    }
}

async fn state(State(app): State<Arc<App>>) -> Json<serde_json::Value> {
    Json(app.snapshot())
}

async fn outputs() -> Response {
    // Opens every sound card's mixer: blocking work, kept off the async thread.
    match tokio::task::spawn_blocking(crate::output::list_devices).await {
        Ok(list) => Json(list).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn get_config(State(app): State<Arc<App>>) -> Json<Config> {
    let mut cfg = app.cfg();
    cfg.mqtt.password = if cfg.mqtt.password.is_empty() { String::new() } else { "********".into() };
    Json(cfg)
}

async fn put_config(State(app): State<Arc<App>>, Json(mut new): Json<Config>) -> Response {
    if let Some(o) = new
        .outputs
        .iter()
        .find(|o| !safe_alsa_device(o.device.trim()) || !(o.mixer.trim().is_empty() || safe_alsa_mixer(o.mixer.trim())))
    {
        let msg = format!("output \"{}\": not a plain ALSA device or mixer name", o.device);
        return (StatusCode::BAD_REQUEST, Json(serde_json::json!({ "ok": false, "error": msg }))).into_response();
    }
    new.sanitize();
    let old = app.cfg();
    // Links have their own endpoint; a settings page loaded earlier must not overwrite them.
    new.links = old.links.clone();
    // MQTT comes from the environment or the file, not from the web UI.
    new.mqtt = old.mqtt.clone();
    let restart_needed = new.adapter != old.adapter
        || new.max_bitpool != old.max_bitpool
        || new.http_port != old.http_port
        || new.dlna.enabled != old.dlna.enabled;
    // The name is the adapter's: changed only with /api/bluetooth-name.
    new.name = old.name.clone();
    let volume = new.volume;
    // Output volumes change live (sliders, Home Assistant): a form loaded earlier keeps them.
    let mut outputs = new.outputs.clone();
    for o in &mut outputs {
        if let Some(now) = old.outputs.iter().find(|c| c.device == o.device) {
            o.volume = now.volume;
        }
    }
    let keep_changed = new.keep_hdmi_on != old.keep_hdmi_on;
    new.outputs = old.outputs.clone();
    *app.cfg.write().unwrap() = new;
    app.set_outputs(outputs);
    if keep_changed {
        crate::hdmi::sync(&app);
    }
    app.set_volume(volume, false);
    app.save_config();
    app.notify();
    Json(serde_json::json!({ "ok": true, "restart_needed": restart_needed })).into_response()
}

/// Linked gateways and the rules for them.
async fn links(State(app): State<Arc<App>>) -> Json<serde_json::Value> {
    let gateways: Vec<crate::link::Gateway> = app.gateways.lock().unwrap().values().cloned().collect();
    let gateways: Vec<serde_json::Value> = gateways
        .iter()
        .map(|g| {
            let mut v = serde_json::to_value(g).unwrap_or_default();
            v["plays_on"] = crate::link::plays_on(&app, g).into();
            v
        })
        .collect();
    Json(serde_json::json!({ "links": app.cfg().links, "gateways": gateways }))
}

async fn put_links(State(app): State<Arc<App>>, Json(links): Json<Vec<crate::link::Link>>) -> StatusCode {
    if links.iter().any(|l| !peerlink::valid_node(&l.gateway)) {
        return StatusCode::BAD_REQUEST;
    }
    app.cfg.write().unwrap().links = links;
    app.save_config();
    app.notify();
    // TV volume keys just turned on: the TV shows the speaker's level at once.
    crate::link::report_volume(&app, app.volume());
    StatusCode::NO_CONTENT
}

/// "Check again": run the setup checks now.
#[derive(Deserialize)]
struct NameReq {
    name: String,
}

/// Rename the Bluetooth adapter. BlueZ keeps the name; the speaker and
/// bluetooth-to-hdmi-cec both show it.
async fn bluetooth_name(State(app): State<Arc<App>>, Json(req): Json<NameReq>) -> StatusCode {
    let name: String = req.name.trim().chars().take(248).collect();
    if name.is_empty() {
        return StatusCode::BAD_REQUEST;
    }
    let _ = app.bt_tx.send(BtCmd::Rename(name));
    StatusCode::NO_CONTENT
}

async fn run_checks(State(app): State<Arc<App>>) -> StatusCode {
    app.check_now.notify_one();
    StatusCode::NO_CONTENT
}

async fn pair(State(app): State<Arc<App>>) -> StatusCode {
    let _ = app.bt_tx.send(BtCmd::OpenPairing);
    StatusCode::NO_CONTENT
}

async fn pair_cancel(State(app): State<Arc<App>>) -> StatusCode {
    let _ = app.bt_tx.send(BtCmd::ClosePairing);
    StatusCode::NO_CONTENT
}

#[derive(Deserialize)]
struct VolumeReq {
    volume: u8,
}

async fn volume(State(app): State<Arc<App>>, Json(req): Json<VolumeReq>) -> StatusCode {
    app.set_volume(req.volume.min(100), false); // saved by the saver task
    StatusCode::NO_CONTENT
}

#[derive(Deserialize)]
struct EnableReq {
    device: String,
    enabled: bool,
}

async fn enable_output(State(app): State<Arc<App>>, Json(req): Json<EnableReq>) -> StatusCode {
    app.enable_output(&req.device, req.enabled);
    StatusCode::NO_CONTENT
}

#[derive(Deserialize)]
struct OutputVolumeReq {
    device: String,
    volume: u8,
}

async fn output_volume(State(app): State<Arc<App>>, Json(req): Json<OutputVolumeReq>) -> StatusCode {
    if app.set_output_volume(&req.device, req.volume) {
        app.save_config();
        StatusCode::NO_CONTENT
    } else {
        StatusCode::NOT_FOUND
    }
}

async fn restore_volumes(State(app): State<Arc<App>>) -> StatusCode {
    app.restore_default_volumes();
    app.save_config();
    StatusCode::NO_CONTENT
}

async fn media(State(app): State<Arc<App>>, Path(action): Path<String>) -> StatusCode {
    match action.as_str() {
        "play" | "pause" | "next" | "previous" => {
            let _ = app.bt_tx.send(BtCmd::Media(action));
            StatusCode::NO_CONTENT
        }
        _ => StatusCode::NOT_FOUND,
    }
}

async fn device(State(app): State<Arc<App>>, Path((addr, action)): Path<(String, String)>) -> StatusCode {
    let valid = addr.len() == 17 && addr.chars().all(|c| c.is_ascii_hexdigit() || c == ':');
    if !valid {
        return StatusCode::BAD_REQUEST;
    }
    let cmd = match action.as_str() {
        "connect" => BtCmd::Connect(addr),
        "disconnect" => BtCmd::Disconnect(addr),
        "remove" => BtCmd::Remove(addr),
        // Ask that phone to play (AVRCP); its stream then takes over the speaker.
        "play" => BtCmd::Resume(addr),
        _ => return StatusCode::NOT_FOUND,
    };
    let _ = app.bt_tx.send(cmd);
    StatusCode::NO_CONTENT
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, v.parse().unwrap());
        }
        h
    }

    #[test]
    fn web_ui_only() {
        let ui = ("x-web-ui", "1");
        assert!(from_web_ui(&headers(&[ui, ("sec-fetch-site", "same-origin")])).is_ok());
        assert!(from_web_ui(&headers(&[ui, ("origin", "http://box:8780"), ("host", "box:8780")])).is_ok());
        assert!(from_web_ui(&headers(&[
            ui,
            ("origin", "http://ha:8123"),
            ("host", "box:8780"),
            ("x-ingress-path", "/x")
        ]))
        .is_ok());
        // No header: scripts, Home Assistant REST, other sites.
        assert!(from_web_ui(&headers(&[("sec-fetch-site", "same-origin")])).is_err());
        assert!(from_web_ui(&headers(&[])).is_err());
        // Other sites, also sibling hosts of the same site.
        assert!(from_web_ui(&headers(&[ui, ("sec-fetch-site", "cross-site")])).is_err());
        assert!(from_web_ui(&headers(&[ui, ("sec-fetch-site", "same-site")])).is_err());
        assert!(from_web_ui(&headers(&[ui, ("sec-fetch-site", "none")])).is_err());
        assert!(from_web_ui(&headers(&[ui, ("origin", "http://evil.example"), ("host", "box:8780")])).is_err());
    }
}
