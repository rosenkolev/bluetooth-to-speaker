//! Linked devices: gateways such as bluetooth-to-hdmi-cec, found over MQTT (`peerlink/+`).
//! The speaker owns its rules ("when playback starts, turn the receiver on"); the gateway
//! only says what its devices can do and runs commands. TV remote keys and TV volume keys
//! from a gateway control playback and the volume.

use crate::app::{App, BtCmd, Source};
use peerlink::{Action, Command, Info, Reply, Role, Target};
use rumqttc::{AsyncClient, QoS};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

/// One linked gateway and what the speaker does with it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Link {
    /// Gateway node, e.g. `bt2cec_ab12cd34`.
    pub gateway: String,
    pub rules: Vec<Rule>,
    /// TV remote keys that control playback.
    pub remote_keys: Option<RemoteKeys>,
    /// Device whose volume keys change the speaker volume (the gateway's virtual audio system).
    pub volume_keys: Option<String>,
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

/// idle, playing or paused.
pub fn playback(app: &App) -> &'static str {
    if app.output.current() != Source::Idle {
        return "playing";
    }
    let st = app.status.lock().unwrap();
    if st.track.status == "paused" && st.devices.iter().any(|d| d.connected) {
        "paused"
    } else {
        "idle"
    }
}

fn phone_connected(app: &App) -> bool {
    app.status.lock().unwrap().devices.iter().any(|d| d.connected)
}

/// After connecting: announce the speaker and look for gateways.
pub async fn announce(app: &App, client: &AsyncClient, base: &str) {
    let ip = crate::net::local_ip().map(|i| i.to_string()).unwrap_or_default();
    let info = Info {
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
        "availability" => g.online = payload == b"online",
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
    if info.role != Role::Gateway || info.peer_api != peerlink::PEER_API || info.node != peer {
        return;
    }
    let subscribe = !app.gateways.lock().unwrap().contains_key(peer);
    let topics: Vec<String> = ["availability", "devices", "state", "event"]
        .iter()
        .map(|t| format!("{}/{t}", info.base))
        .chain(std::iter::once(peerlink::reply_topic(&info.base, &node(app))))
        .collect();
    app.gateways
        .lock()
        .unwrap()
        .insert(peer.into(), Gateway { info, online: false, devices: None, state: None, last_error: None });
    if subscribe {
        let client = client.clone();
        tokio::spawn(async move {
            for t in topics {
                let _ = client.subscribe(t, QoS::AtLeastOnce).await;
            }
        });
    }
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
    if link.volume_keys.as_deref() == Some(device.as_str()) {
        let v = app.volume();
        match key.as_str() {
            "volume_up" => app.set_volume(v.saturating_add(5).min(100), false),
            "volume_down" => app.set_volume(v.saturating_sub(5), false),
            "mute" => app.set_volume(0, false),
            _ => {}
        }
        return;
    }
    let wanted = link.remote_keys.as_ref().is_some_and(|r| &r.device == device && r.keys.contains(key));
    if !wanted || playback(app) == "idle" {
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

/// The gateway's virtual audio system shows the speaker's volume on the TV.
fn report_volume(app: &Arc<App>, volume: u8) {
    for link in app.cfg().links {
        if let Some(device) = link.volume_keys {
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
        for rule in link.rules.iter().filter(|r| r.when == when) {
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

/// Publish a command to a gateway, after `delay_secs` if playback is still idle then.
fn send(app: &Arc<App>, gateway: &str, cmd: Command, delay_secs: u64) {
    let Some((client, _)) = app.mqtt.lock().unwrap().clone() else { return };
    let Some(base) = app.gateways.lock().unwrap().get(gateway).map(|g| g.info.base.clone()) else {
        return log::debug!("link {gateway}: gateway not found");
    };
    let app = app.clone();
    tokio::spawn(async move {
        if delay_secs > 0 {
            tokio::time::sleep(Duration::from_secs(delay_secs)).await;
            if playback(&app) == "playing" {
                return;
            }
        }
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
}
