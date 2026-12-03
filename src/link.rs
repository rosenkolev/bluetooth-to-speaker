//! Linked devices: gateways such as bluetooth-to-hdmi-cec, found over MQTT (`peerlink/+`).
//! The speaker owns its rules ("when playback starts, turn the receiver on"); the gateway
//! only says what its devices can do and runs commands. TV remote keys and TV volume keys
//! from a gateway control playback and the volume.

use crate::app::{App, BtCmd, Source};
use peerlink::{Action, Command, Info, Reply, Role, Target};
use rumqttc::{AsyncClient, QoS};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Increases on every playback change: a delayed command fires only if nothing changed.
static PLAYBACK_CHANGES: AtomicU64 = AtomicU64::new(0);
/// Volume before the TV mute key, restored by the next press (0: not muted).
static VOLUME_BEFORE_MUTE: AtomicU8 = AtomicU8::new(0);

/// One linked gateway and what the speaker does with it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Link {
    /// Gateway node, e.g. `bt2cec_ab12cd34`.
    pub gateway: String,
    #[serde(deserialize_with = "lenient")]
    pub rules: Vec<Rule>,
    /// TV remote keys that control playback.
    pub remote_keys: Option<RemoteKeys>,
    /// Device whose volume keys change the speaker volume (the gateway's virtual audio system).
    pub volume_keys: Option<String>,
    /// Turn on and switch to this board when a phone connects or plays; put everything back
    /// when it disconnects (or after 30 minutes of silence). The rules come from what the
    /// gateway's port has (`auto_rules`).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub auto: bool,
    /// Receiver input (1-8) the speaker's analog or optical cable is on; HDMI-CEC cannot
    /// find it. Only when no output plays on the gateway's HDMI port.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_input: Option<u8>,
}

/// The session the automatic rules open and close.
const AUTO_SESSION: &str = "speaker-main";
/// Silence that ends the automatic session while a phone stays connected.
const AUTO_IDLE_SECS: u64 = 30 * 60;

/// An enabled output of this speaker plays on the gateway's HDMI port (same HDMI address).
pub fn plays_on(app: &App, g: &Gateway) -> bool {
    let Some(address) = g.state.as_ref().and_then(|s| s.bus.physical_address.clone()) else { return false };
    crate::hdmi::output_addresses(app).contains(&address)
}

/// Rules of a link with `auto`: open the session on connect and play, close it on
/// disconnect and after long silence. On the board's own HDMI port the receiver selects the
/// board (System Audio with its address), or the TV does when there is no receiver. On
/// another port only the receiver turns on, to the input set by hand.
fn auto_rules(app: &App, link: &Link) -> Vec<Rule> {
    let Some(g) = app.gateways.lock().unwrap().get(&link.gateway).cloned() else { return Vec::new() };
    let has = |id: &str| g.devices.as_ref().is_some_and(|d| d.devices.iter().any(|x| x.id == id));
    let on = |device: &str| Target { device: device.into(), power: Some("on".into()), ..Default::default() };
    let targets = match (plays_on(app, &g), has("audio")) {
        (true, true) => vec![Target { system_audio: Some("on".into()), ..on("audio") }],
        (true, false) if has("tv") => {
            vec![on("tv"), Target { device: "bus".into(), source: Some("board".into()), ..Default::default() }]
        }
        (false, true) => vec![Target { audio_input: link.audio_input.map(|n| format!("input:{n}")), ..on("audio") }],
        _ => return Vec::new(),
    };
    let rule = |when: &str, action: Action, delay_secs: u64| Rule {
        when: when.into(),
        source: any(),
        delay_secs,
        action,
        session: Some(AUTO_SESSION.into()),
        restore: (action == Action::SessionEnd).then_some(true),
        targets: if action == Action::SessionStart { targets.clone() } else { Vec::new() },
    };
    vec![
        rule("phone_connected", Action::SessionStart, 0),
        rule("playing", Action::SessionStart, 0),
        rule("phone_disconnected", Action::SessionEnd, 0),
        rule("idle", Action::SessionEnd, AUTO_IDLE_SECS),
    ]
}

impl Link {
    /// TV remote keys: set by hand, or the TV's with `auto`.
    fn remote_device(&self) -> Option<&str> {
        self.remote_keys.as_ref().map(|r| r.device.as_str()).or(self.auto.then_some("tv"))
    }

    /// Volume keys: set by hand, or the gateway's virtual audio system with `auto`.
    fn volume_device(&self) -> Option<&str> {
        self.volume_keys.as_deref().or(self.auto.then_some("board_audio"))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Rule {
    /// playing, idle, phone_connected or phone_disconnected.
    pub when: String,
    /// `playing` only: bluetooth, network or any.
    #[serde(default = "any")]
    pub source: String,
    /// `idle`: seconds of silence first. For `session.end` the gateway waits, so playing
    /// again in the meantime cancels the restore.
    #[serde(default)]
    pub delay_secs: u64,
    pub action: Action,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<Target>,
}

fn any() -> String {
    "any".into()
}

/// A list where entries that do not parse (a typo, a newer version) are dropped with a
/// warning, so one bad rule never makes the whole config.json unreadable.
pub fn lenient<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let raw = Vec::<serde_json::Value>::deserialize(d)?;
    Ok(raw
        .into_iter()
        .filter_map(|v| match serde_json::from_value(v.clone()) {
            Ok(t) => Some(t),
            Err(e) => {
                log::warn!("links: ignored {v} ({e})");
                None
            }
        })
        .collect())
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RemoteKeys {
    pub device: String,
    pub keys: Vec<String>,
}

/// What the speaker knows about one gateway.
#[derive(Clone, Debug, Serialize)]
pub struct Gateway {
    pub info: Info,
    pub online: bool,
    pub devices: Option<peerlink::Devices>,
    pub state: Option<peerlink::State>,
    /// Last command that failed, for the web UI.
    pub last_error: Option<String>,
}

pub type Gateways = BTreeMap<String, Gateway>;

pub fn node(app: &App) -> String {
    format!("bt2speaker_{}", &app.uid[..8])
}

/// idle, playing or paused. A paused DLNA stream keeps the output but counts as paused.
pub fn playback(app: &App) -> &'static str {
    let source = app.output.current();
    let st = app.status.lock().unwrap();
    if source == Source::Network {
        let paused = st.network.as_ref().is_some_and(|n| n.state == "PAUSED_PLAYBACK");
        return if paused { "paused" } else { "playing" };
    }
    if source != Source::Idle {
        return "playing";
    }
    if st.track.status == "paused" && st.devices.iter().any(|d| d.connected) {
        "paused"
    } else {
        "idle"
    }
}

fn phone_connected(app: &App) -> bool {
    app.status.lock().unwrap().devices.iter().any(|d| d.connected)
}

/// A command that waited this long (broker outage) is dropped by the gateway.
const COMMAND_TTL_MS: u64 = 30_000;

/// Machine id of the host from the system bus, shared by every container that mounts
/// /run/dbus: a gateway on the same host leaves pairing to the speaker.
async fn machine_id() -> String {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    if let Some(id) = ID.get() {
        return id.clone();
    }
    // Some hosts let only root ask the bus daemon; every D-Bus peer (BlueZ too) answers with
    // the same id.
    let ask = |dest: &'static str, path: &'static str| async move {
        let conn = zbus::Connection::system().await?;
        let reply = conn.call_method(Some(dest), path, Some("org.freedesktop.DBus.Peer"), "GetMachineId", &()).await?;
        reply.body().deserialize::<String>()
    };
    let id = match ask("org.freedesktop.DBus", "/org/freedesktop/DBus").await {
        Ok(id) => id,
        Err(_) => ask("org.bluez", "/").await.unwrap_or_default(),
    };
    if !id.is_empty() {
        let _ = ID.set(id.clone());
    }
    id
}

/// After connecting: announce the speaker and look for gateways.
pub async fn announce(app: &App, client: &AsyncClient, base: &str) {
    let ip = crate::net::local_ip().map(|i| i.to_string()).unwrap_or_default();
    let info = Info {
        host: machine_id().await,
        app: "bluetooth-to-speaker".into(),
        role: Role::Consumer,
        node: node(app),
        base: base.into(),
        name: app.cfg().name,
        version: crate::VERSION.into(),
        peer_api: peerlink::PEER_API,
        url: format!("http://{ip}:{}", app.cfg().http_port),
    };
    let text = serde_json::to_string(&info).unwrap_or_default();
    let _ = client.publish(peerlink::discovery_topic(&info.node), QoS::AtLeastOnce, true, text).await;
    let _ = client.subscribe(format!("{}/+", peerlink::DISCOVERY_ROOT), QoS::AtLeastOnce).await;
}

/// Messages on the peer channel. Returns false when the topic is not ours.
pub fn on_publish(app: &Arc<App>, client: &AsyncClient, topic: &str, payload: &[u8]) -> bool {
    if let Some(peer) = topic.strip_prefix(&format!("{}/", peerlink::DISCOVERY_ROOT)) {
        on_info(app, client, peer, payload);
        return true;
    }
    let found = {
        let gateways = app.gateways.lock().unwrap();
        gateways.values().find_map(|g| {
            topic.strip_prefix(&format!("{}/", g.info.base)).map(|rest| (g.info.node.clone(), rest.to_string()))
        })
    };
    let Some((gateway, rest)) = found else { return false };
    let mut gateways = app.gateways.lock().unwrap();
    let Some(g) = gateways.get_mut(&gateway) else { return true };
    match rest.as_str() {
        "availability" => {
            let came_online = !g.online && payload == b"online";
            g.online = payload == b"online";
            if came_online {
                drop(gateways);
                report_volume(app, app.volume()); // its virtual audio system starts at a default
                app.notify();
                return true;
            }
        }
        "devices" => g.devices = serde_json::from_slice(payload).ok(),
        "state" => g.state = serde_json::from_slice(payload).ok(),
        "event" => {
            drop(gateways);
            if let Ok(e) = serde_json::from_slice::<peerlink::Event>(payload) {
                on_event(app, &gateway, &e);
            }
            return true;
        }
        _ if rest.starts_with("reply/") => {
            if let Ok(r) = serde_json::from_slice::<Reply>(payload) {
                g.last_error = (!r.ok).then(|| {
                    let failed: Vec<String> = r
                        .results
                        .iter()
                        .filter(|f| !f.ok)
                        .map(|f| format!("{} {}: {}", f.device, f.field, f.message.clone().unwrap_or_default()))
                        .collect();
                    failed.join("; ")
                });
            }
        }
        _ => return true,
    }
    drop(gateways);
    app.notify();
    true
}

fn on_info(app: &App, client: &AsyncClient, peer: &str, payload: &[u8]) {
    if payload.is_empty() {
        app.gateways.lock().unwrap().remove(peer);
        return app.notify();
    }
    let Ok(info) = serde_json::from_slice::<Info>(payload) else { return };
    let own_base = app.mqtt.lock().unwrap().as_ref().map(|(_, b)| b.clone()).unwrap_or_default();
    if info.role != Role::Gateway
        || info.peer_api != peerlink::PEER_API
        || info.node != peer
        || !peerlink::safe_base(&info.base, &own_base)
    {
        return;
    }
    // Every time, also after a reconnect: a clean MQTT session forgets the subscriptions.
    let topics: Vec<String> = ["availability", "devices", "state", "event"]
        .iter()
        .map(|t| format!("{}/{t}", info.base))
        .chain(std::iter::once(peerlink::reply_topic(&info.base, &node(app))))
        .collect();
    {
        let mut gateways = app.gateways.lock().unwrap();
        match gateways.get_mut(peer) {
            Some(g) => g.info = info, // keep the catalog and state it already sent
            None => {
                gateways
                    .insert(peer.into(), Gateway { info, online: false, devices: None, state: None, last_error: None });
            }
        }
    }
    let client = client.clone();
    tokio::spawn(async move {
        for t in topics {
            let _ = client.subscribe(t, QoS::AtLeastOnce).await;
        }
    });
    app.notify();
}

/// Remote keys control playback; volume keys change the volume. Only while something plays
/// or is paused: otherwise the TV keeps its keys for itself.
fn on_event(app: &App, gateway: &str, e: &peerlink::Event) {
    let (Some(device), Some(key)) = (&e.device, &e.key) else { return };
    if e.kind != "key" || e.origin.as_deref() == Some(&node(app)) {
        return;
    }
    let Some(link) = app.cfg().links.into_iter().find(|l| l.gateway == gateway) else { return };
    if link.volume_device() == Some(device.as_str()) {
        let v = app.volume();
        match key.as_str() {
            "volume_up" => app.set_volume(v.saturating_add(5).min(100), false),
            "volume_down" => app.set_volume(v.saturating_sub(5), false),
            // Mute toggles: the next press brings the old level back.
            "mute" => match VOLUME_BEFORE_MUTE.swap(0, Ordering::Relaxed) {
                0 if v > 0 => {
                    VOLUME_BEFORE_MUTE.store(v, Ordering::Relaxed);
                    app.set_volume(0, false);
                }
                0 => {}
                before => app.set_volume(before, false),
            },
            _ => {}
        }
        return;
    }
    let keys =
        link.remote_keys.as_ref().map(|r| r.keys.clone()).unwrap_or_else(|| AUTO_KEYS.map(String::from).to_vec());
    let wanted = link.remote_device() == Some(device.as_str()) && keys.contains(key);
    // Media keys reach the phone; DLNA playback has its own controller.
    if !wanted || playback(app) == "idle" || app.output.current() == Source::Network {
        return;
    }
    let action = match key.as_str() {
        "play" | "pause" | "next" | "previous" => key.as_str(),
        "stop" => "pause",
        _ => return,
    };
    log::info!("TV remote {key}: {action}");
    let _ = app.bt_tx.send(BtCmd::Media(action.into()));
}

/// Watches playback and phones; runs the rules of every link on each change.
pub async fn run(app: Arc<App>) {
    let mut rx = app.changed.subscribe();
    let (mut last_playback, mut last_phone, mut last_volume) = ("idle", phone_connected(&app), None::<u8>);
    let mut last_source = Source::Idle;
    loop {
        if rx.changed().await.is_err() {
            return;
        }
        let (playback, phone, source) = (playback(&app), phone_connected(&app), app.output.current());
        if source != Source::Idle {
            last_source = source;
        }
        let mut events = Vec::new();
        if playback != last_playback {
            PLAYBACK_CHANGES.fetch_add(1, Ordering::Relaxed);
            events.push(("playback", serde_json::json!(playback)));
            if playback == "playing" {
                fire(&app, "playing", Some(source));
            } else if last_playback == "playing" {
                fire(&app, "idle", Some(last_source));
            }
            last_playback = playback;
        }
        if phone != last_phone {
            fire(&app, if phone { "phone_connected" } else { "phone_disconnected" }, None);
            last_phone = phone;
        }
        let volume = app.volume();
        if last_volume != Some(volume) {
            last_volume = Some(volume);
            report_volume(&app, volume);
        }
        publish_events(&app, events);
    }
}

fn publish_events(app: &App, events: Vec<(&str, serde_json::Value)>) {
    let Some((client, base)) = app.mqtt.lock().unwrap().clone() else { return };
    for (kind, value) in events {
        let e =
            peerlink::Event { kind: kind.into(), value: Some(value), origin: Some(node(app)), ..Default::default() };
        let (client, topic) = (client.clone(), format!("{base}/event"));
        let text = serde_json::to_string(&e).unwrap_or_default();
        tokio::spawn(async move {
            let _ = client.publish(topic, QoS::AtLeastOnce, false, text).await;
        });
    }
}

/// Remote keys that control playback.
const AUTO_KEYS: [&str; 5] = ["play", "pause", "stop", "next", "previous"];

/// The gateway's virtual audio system shows the speaker's volume on the TV.
pub fn report_volume(app: &Arc<App>, volume: u8) {
    for link in app.cfg().links {
        if let Some(device) = link.volume_device().map(String::from) {
            // Only to a device the gateway has (a port without the virtual audio system has none).
            let known = app.gateways.lock().unwrap().get(&link.gateway).and_then(|g| g.devices.clone());
            if !known.is_some_and(|d| d.devices.iter().any(|x| x.id == device)) {
                continue;
            }
            let target = Target { device, volume: Some(peerlink::Volume::Level(volume)), ..Default::default() };
            let mut cmd = Command::new(id(), node(app), Action::Apply);
            cmd.reply = false;
            cmd.targets.push(target);
            send(app, &link.gateway, cmd, 0);
        }
    }
}

fn fire(app: &Arc<App>, when: &str, source: Option<Source>) {
    for link in app.cfg().links {
        let auto = if link.auto { auto_rules(app, &link) } else { Vec::new() };
        for rule in link.rules.iter().chain(&auto).filter(|r| r.when == when) {
            let source_ok = match (rule.source.as_str(), source) {
                ("bluetooth", Some(s)) => s == Source::Bluetooth,
                ("network", Some(s)) => s == Source::Network,
                _ => true,
            };
            if !source_ok {
                continue;
            }
            let mut cmd = Command::new(id(), node(app), rule.action);
            cmd.session = rule.session.clone();
            cmd.restore = rule.restore;
            cmd.targets = rule.targets.clone();
            // The gateway delays a restore itself (and cancels it when playback starts again).
            let local_delay = if rule.action == Action::SessionEnd {
                cmd.delay_secs = Some(rule.delay_secs);
                0
            } else {
                rule.delay_secs
            };
            log::info!("link {}: {when} -> {:?}", link.gateway, rule.action);
            send(app, &link.gateway, cmd, local_delay);
        }
    }
}

fn id() -> String {
    format!(
        "{}",
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_micros()).unwrap_or(0)
    )
}

/// Publish a command to a gateway, after `delay_secs` if playback did not change meanwhile
/// (pause, play, pause again restarts the wait).
fn send(app: &Arc<App>, gateway: &str, cmd: Command, delay_secs: u64) {
    let Some((client, _)) = app.mqtt.lock().unwrap().clone() else { return };
    let Some(base) = app.gateways.lock().unwrap().get(gateway).map(|g| g.info.base.clone()) else {
        return log::debug!("link {gateway}: gateway not found");
    };
    let changes = PLAYBACK_CHANGES.load(Ordering::Relaxed);
    tokio::spawn(async move {
        if delay_secs > 0 {
            tokio::time::sleep(Duration::from_secs(delay_secs)).await;
            if PLAYBACK_CHANGES.load(Ordering::Relaxed) != changes {
                return;
            }
        }
        // Queued while the broker was away: too late to turn the receiver on.
        let mut cmd = cmd;
        cmd.expires_ms = Some(peerlink::now_ms() + COMMAND_TTL_MS);
        let text = serde_json::to_string(&cmd).unwrap_or_default();
        let _ = client.publish(format!("{base}/cmd"), QoS::AtLeastOnce, false, text).await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rule_config_round_trip() {
        let text = r#"{"gateway":"bt2cec_ab12cd34","rules":[
            {"when":"playing","action":"session.start","session":"speaker-main","targets":[{"device":"audio","power":"on"}]},
            {"when":"idle","delay_secs":30,"action":"session.end","session":"speaker-main","restore":true}],
            "remote_keys":{"device":"tv","keys":["play","pause"]}}"#;
        let link: Link = serde_json::from_str(text).unwrap();
        assert_eq!(link.rules[0].source, "any");
        assert_eq!(link.rules[1].action, Action::SessionEnd);
        assert_eq!(serde_json::from_str::<Link>(&serde_json::to_string(&link).unwrap()).unwrap(), link);
    }

    #[test]
    fn a_bad_rule_is_dropped_not_the_config() {
        let text =
            r#"{"gateway":"g","rules":[{"when":"playing","action":"teleport"},{"when":"idle","action":"apply"}]}"#;
        let link: Link = serde_json::from_str(text).unwrap();
        assert_eq!(link.rules.len(), 1);
    }

    #[test]
    fn gateway_base_topics() {
        use peerlink::safe_base;
        let own = "bluetooth-to-speaker/bt2speaker_1";
        assert!(safe_base("bluetooth-to-hdmi-cec/bt2cec_1", own));
        assert!(!safe_base("", own));
        assert!(!safe_base("#", own));
        assert!(!safe_base("bluetooth-to-speaker", own));
        assert!(!safe_base("bluetooth-to-speaker/bt2speaker_1/cmd", own));
    }
}
