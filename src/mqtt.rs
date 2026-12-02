//! MQTT with Home Assistant discovery.

use crate::app::{App, BtCmd};
use crate::checks::{Level, Problem};
use crate::config::Config;
use rumqttc::{AsyncClient, Event, LastWill, MqttOptions, Packet, QoS};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub async fn run(app: Arc<App>) {
    let mut cfg = app.cfg();
    // Home Assistant add-on: take the broker from the Supervisor (Mosquitto add-on) unless
    // another broker is set.
    let default_host = cfg.mqtt.host == crate::config::MqttConfig::default().host;
    if !cfg.mqtt.enabled || default_host {
        match tokio::task::spawn_blocking(supervisor_mqtt).await.ok().flatten() {
            Some(m) => {
                log::info!("mqtt: using the broker from the Home Assistant Supervisor");
                cfg.mqtt.enabled = true;
                cfg.mqtt.host = m.host;
                cfg.mqtt.port = m.port;
                cfg.mqtt.username = m.username;
                cfg.mqtt.password = m.password;
            }
            None if !cfg.mqtt.enabled => return,
            None => {}
        }
    }
    let node = format!("bt2speaker_{}", &app.uid[..8]);
    let base = format!("bluetooth-to-speaker/{node}");
    let avail = format!("{base}/availability");

    let mut opts = MqttOptions::new(node.clone(), cfg.mqtt.host.clone(), cfg.mqtt.port);
    opts.set_keep_alive(Duration::from_secs(30));
    if !cfg.mqtt.username.is_empty() {
        opts.set_credentials(cfg.mqtt.username.clone(), cfg.mqtt.password.clone());
    }
    opts.set_last_will(LastWill::new(avail.clone(), "offline", QoS::AtLeastOnce, true));
    let (client, mut events) = AsyncClient::new(opts, 64);
    *app.mqtt.lock().unwrap() = Some((client.clone(), base.clone()));

    // Publish state on every change (debounced); re-announce entities when outputs change.
    {
        let app = app.clone();
        let client = client.clone();
        let topic = format!("{base}/state");
        let (prefix, node, base) = (cfg.mqtt.discovery_prefix.clone(), node.clone(), base.clone());
        tokio::spawn(async move {
            let mut rx = app.changed.subscribe();
            let mut last = String::new();
            let mut shape = discovery_shape(&app);
            loop {
                if rx.changed().await.is_err() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
                let now = discovery_shape(&app);
                if now != shape {
                    shape = now;
                    publish_discovery(&app, &client, &prefix, &node, &base).await;
                }
                let payload = state_json(&app);
                if payload != last {
                    let _ = client.publish(&topic, QoS::AtMostOnce, true, payload.clone()).await;
                    last = payload;
                }
            }
        });
    }

    loop {
        match events.poll().await {
            Ok(Event::Incoming(Packet::ConnAck(_))) => {
                log::info!("mqtt connected to {}:{}", cfg.mqtt.host, cfg.mqtt.port);
                app.clear_problem("mqtt");
                *app.mqtt_broker.lock().unwrap() = Some(format!("{}:{}", cfg.mqtt.host, cfg.mqtt.port));
                // In its own task: publishing waits for room in the client queue, which only
                // this loop empties. Awaiting it here could block the loop on itself.
                let (app, client) = (app.clone(), client.clone());
                let (prefix, node, base, avail) =
                    (cfg.mqtt.discovery_prefix.clone(), node.clone(), base.clone(), avail.clone());
                tokio::spawn(async move {
                    publish_discovery(&app, &client, &prefix, &node, &base).await;
                    let _ = client.subscribe(format!("{base}/cmd/#"), QoS::AtLeastOnce).await;
                    let _ = client.publish(&avail, QoS::AtLeastOnce, true, "online").await;
                    let _ = client.publish(format!("{base}/state"), QoS::AtMostOnce, true, state_json(&app)).await;
                    crate::link::announce(&app, &client, &base).await;
                });
            }
            Ok(Event::Incoming(Packet::Publish(p))) => {
                if crate::link::on_publish(&app, &client, &p.topic, &p.payload) {
                    continue;
                }
                let payload = String::from_utf8_lossy(&p.payload).trim().to_string();
                let cmd = p.topic.strip_prefix(&format!("{base}/cmd/")).unwrap_or("");
                if let Some(id) = cmd.strip_prefix("output_volume/") {
                    let device =
                        app.cfg().outputs.iter().find(|o| output_id(&o.device) == id).map(|o| o.device.clone());
                    if let (Some(device), Ok(v)) = (device, payload.parse::<f32>()) {
                        if v.is_finite() {
                            app.set_output_volume(&device, v.clamp(0.0, 100.0).round() as u8);
                            app.save_config();
                        }
                    }
                    continue;
                }
                if let Some(key) = cmd.strip_prefix("setting/") {
                    apply_setting(&app, key, &payload);
                    continue;
                }
                if let Some(id) = cmd.strip_prefix("output/") {
                    let device =
                        app.cfg().outputs.iter().find(|o| output_id(&o.device) == id).map(|o| o.device.clone());
                    if let Some(device) = device {
                        app.enable_output(&device, payload.eq_ignore_ascii_case("ON"));
                    }
                    continue;
                }
                match cmd {
                    "pair" => {
                        let _ = app.bt_tx.send(BtCmd::OpenPairing);
                    }
                    "volume" => {
                        if let Ok(v) = payload.parse::<f32>() {
                            if v.is_finite() {
                                app.set_volume(v.clamp(0.0, 100.0).round() as u8, false);
                            }
                        }
                    }
                    "media" => {
                        if ["play", "pause", "next", "previous"].contains(&payload.as_str()) {
                            let _ = app.bt_tx.send(BtCmd::Media(payload));
                        }
                    }
                    "pair_cancel" => {
                        let _ = app.bt_tx.send(BtCmd::ClosePairing);
                    }
                    "disconnect" => {
                        let active = app.status.lock().unwrap().active_device.clone();
                        if let Some(a) = active {
                            let _ = app.bt_tx.send(BtCmd::Disconnect(a));
                        }
                    }
                    "restore_volumes" => {
                        app.restore_default_volumes();
                        app.save_config();
                    }
                    "checks" => app.check_now.notify_one(),
                    "phone_select" => {
                        if let Some((address, _)) = phones(&app).into_iter().find(|(_, label)| *label == payload) {
                            *SELECTED.lock().unwrap() = Some(address);
                        }
                        app.notify(); // echo the state, also when the choice was not found
                    }
                    "phone_connect" | "phone_play" | "phone_forget" => {
                        if let Some((address, _)) = selected(&app) {
                            let _ = app.bt_tx.send(match cmd {
                                "phone_connect" => BtCmd::Connect(address),
                                "phone_play" => BtCmd::Resume(address),
                                _ => BtCmd::Remove(address),
                            });
                        }
                    }
                    _ => {}
                }
            }
            Ok(_) => {}
            Err(e) => {
                *app.mqtt_broker.lock().unwrap() = None;
                log::debug!("mqtt: {e}");
                let auth = matches!(
                    &e,
                    rumqttc::ConnectionError::ConnectionRefused(
                        rumqttc::ConnectReturnCode::BadUserNamePassword | rumqttc::ConnectReturnCode::NotAuthorized
                    )
                );
                // MQTT is on by default: no broker is a normal setup, not an error.
                let (level, title, fix) = if auth {
                    (
                        Level::Warning,
                        "MQTT broker refuses the login",
                        "# web UI: Settings > MQTT: check the username and password",
                    )
                } else {
                    (
                        Level::Info,
                        "MQTT broker not found",
                        "# web UI: Settings > MQTT: set the broker host and port, or turn MQTT off",
                    )
                };
                app.set_problem(
                    Problem::new(
                        "mqtt",
                        level,
                        title,
                        format!(
                            "{}:{}: {e}. Home Assistant controls and HDMI-CEC links need an MQTT broker \
                             (for example Mosquitto); DLNA playback works without one.",
                            cfg.mqtt.host, cfg.mqtt.port
                        ),
                    )
                    .fix(&[fix])
                    .help("home-assistant-entities-are-missing"),
                );
                // Try again now and then; a broker started later is found by itself.
                tokio::time::sleep(Duration::from_secs(if auth { 5 } else { 30 })).await;
            }
        }
    }
}

struct SupervisorMqtt {
    host: String,
    port: u16,
    username: String,
    password: String,
}

/// MQTT service from the Home Assistant Supervisor, when running as an add-on.
fn supervisor_mqtt() -> Option<SupervisorMqtt> {
    let token = std::env::var("SUPERVISOR_TOKEN").ok()?;
    let body = ureq::get("http://supervisor/services/mqtt")
        .set("Authorization", &format!("Bearer {token}"))
        .timeout(Duration::from_secs(5))
        .call()
        .ok()?
        .into_string()
        .ok()?;
    let v: serde_json::Value = serde_json::from_str(&body).ok()?;
    let d = v.get("data")?;
    Some(SupervisorMqtt {
        host: d.get("host")?.as_str()?.to_string(),
        port: d.get("port").and_then(|p| p.as_u64()).unwrap_or(1883) as u16,
        username: d.get("username").and_then(|s| s.as_str()).unwrap_or_default().to_string(),
        password: d.get("password").and_then(|s| s.as_str()).unwrap_or_default().to_string(),
    })
}

fn state_json(app: &App) -> String {
    let st = app.status.lock().unwrap().clone();
    let phone = st
        .active_device
        .as_ref()
        .and_then(|a| st.devices.iter().find(|d| &d.address == a))
        .map(|d| d.name.clone())
        .or_else(|| st.devices.iter().find(|d| d.connected).map(|d| d.name.clone()))
        .unwrap_or_else(|| "none".into());
    let track = match app.output.current() {
        crate::app::Source::Network => st.network.map(|n| n.title).unwrap_or_default(),
        _ if !st.track.title.is_empty() => {
            if st.track.artist.is_empty() {
                st.track.title
            } else {
                format!("{} — {}", st.track.artist, st.track.title)
            }
        }
        _ => String::new(),
    };
    let outputs: serde_json::Map<String, serde_json::Value> =
        app.cfg().outputs.iter().map(|o| (output_id(&o.device), json!(if o.enabled { "ON" } else { "OFF" }))).collect();
    let output_volumes: serde_json::Map<String, serde_json::Value> =
        app.cfg().outputs.iter().map(|o| (output_id(&o.device), json!(o.volume))).collect();
    // Problems that need the user (info-level hints stay in the web UI).
    let problems: Vec<String> =
        app.problems().into_iter().filter(|p| p.level != Level::Info).map(|p| p.title).collect();
    let mut cfg = app.cfg();
    let mut settings = serde_json::Map::new();
    for (key, ..) in FLAGS {
        let on = flag(&mut cfg, key).map(|f| *f).unwrap_or_default();
        settings.insert(key.into(), json!(if on { "ON" } else { "OFF" }));
    }
    for (key, ..) in NUMBERS {
        settings.insert(key.into(), json!(number(&cfg, key)));
    }
    json!({
        "problem": problems.first().cloned().unwrap_or_else(|| "none".into()),
        "problems": problems,
        "volume": app.volume(),
        "source": app.output.current(),
        "playback": crate::link::playback(app),
        "phone": phone,
        "track": track,
        "pairing": app.pairing_open(),
        "outputs": outputs,
        "output_volumes": output_volumes,
        "phone_selected": selected(app).map(|(_, label)| label).unwrap_or_else(|| "none".into()),
        "name": cfg.name,
        "settings": settings,
    })
    .to_string()
}

/// Phone chosen in the "Phone" select (Bluetooth address).
static SELECTED: Mutex<Option<String>> = Mutex::new(None);

/// Paired phones as (address, label). A name that is empty or used twice gets the address.
fn phones(app: &App) -> Vec<(String, String)> {
    let devices = app.status.lock().unwrap().devices.clone();
    devices
        .iter()
        .map(|d| {
            let twin = devices.iter().filter(|o| o.name == d.name).count() > 1;
            let label = if d.name.trim().is_empty() || twin {
                format!("{} ({})", d.name.trim(), d.address)
            } else {
                d.name.clone()
            };
            (d.address.clone(), label.trim().to_string())
        })
        .collect()
}

/// The phone the phone buttons act on: the one picked while still paired, else the one
/// playing or connected, else the first.
fn selected(app: &App) -> Option<(String, String)> {
    let list = phones(app);
    let picked = SELECTED.lock().unwrap().clone();
    let active = {
        let st = app.status.lock().unwrap();
        st.active_device.clone().or_else(|| st.devices.iter().find(|d| d.connected).map(|d| d.address.clone()))
    };
    [picked, active]
        .into_iter()
        .flatten()
        .find_map(|a| list.iter().find(|(x, _)| *x == a).cloned())
        .or_else(|| list.first().cloned())
}

/// What the discovery messages depend on; a change publishes them again.
fn discovery_shape(app: &App) -> (u64, String, Vec<(String, String)>) {
    (app.outputs_gen.load(std::sync::atomic::Ordering::Relaxed), app.cfg().name, phones(app))
}

/// Settings that apply at once, as switches: (key, label, icon).
const FLAGS: [(&str, &str, &str); 5] = [
    ("multipoint", "Two phones at once", "mdi:cellphone-link"),
    ("reconnect_on_start", "Reconnect last phone at start", "mdi:bluetooth-connect"),
    ("resume_bluetooth", "Resume phone after network playback", "mdi:play-circle-outline"),
    ("restore_default_volumes", "Restore output volumes after a long pause", "mdi:volume-source"),
    ("keep_hdmi_on", "Keep HDMI on", "mdi:video-input-hdmi"),
];

/// Settings that apply at once, as numbers: (key, label, min, max, step, unit, icon).
const NUMBERS: [(&str, &str, u32, u32, u32, &str, &str); 3] = [
    ("max_volume", "Maximum volume", 1, 100, 1, "%", "mdi:volume-plus"),
    ("pairing_window_secs", "Pairing window", 10, 600, 10, "s", "mdi:timer-outline"),
    ("latency_ms", "Output buffer", 40, 1000, 10, "ms", "mdi:timer-sand"),
];

fn flag<'a>(c: &'a mut Config, key: &str) -> Option<&'a mut bool> {
    match key {
        "multipoint" => Some(&mut c.multipoint),
        "reconnect_on_start" => Some(&mut c.reconnect_on_start),
        "resume_bluetooth" => Some(&mut c.resume_bluetooth),
        "restore_default_volumes" => Some(&mut c.restore_default_volumes),
        "keep_hdmi_on" => Some(&mut c.keep_hdmi_on),
        _ => None,
    }
}

fn number(c: &Config, key: &str) -> Option<u64> {
    match key {
        "max_volume" => Some(c.max_volume.into()),
        "pairing_window_secs" => Some(c.pairing_window_secs),
        "latency_ms" => Some(c.latency_ms.into()),
        _ => None,
    }
}

/// A setting changed in Home Assistant: name, a switch or a number. Saved like the web UI does.
fn apply_setting(app: &App, key: &str, payload: &str) {
    let mut c = app.cfg.write().unwrap();
    let old_name = c.name.clone();
    let value = payload.parse::<f64>().ok().filter(|v| v.is_finite()).map(|v| v.round().max(0.0) as u64);
    match (key, value) {
        ("name", _) => c.name = payload.to_string(),
        ("max_volume", Some(v)) => c.max_volume = v.min(100) as u8,
        ("pairing_window_secs", Some(v)) => c.pairing_window_secs = v,
        ("latency_ms", Some(v)) => c.latency_ms = v.min(u32::MAX.into()) as u32,
        _ => match flag(&mut c, key) {
            Some(f) => *f = payload.eq_ignore_ascii_case("ON"),
            None => return,
        },
    }
    c.sanitize();
    let renamed = (c.name != old_name).then(|| c.name.clone());
    drop(c);
    if let Some(name) = renamed {
        let _ = app.bt_tx.send(BtCmd::Rename(name));
    }
    if key == "max_volume" {
        app.set_volume(app.volume(), false); // within the new maximum
    }
    if key == "keep_hdmi_on" {
        crate::hdmi::sync(app);
    }
    app.save_config();
    app.notify();
}

/// MQTT-safe id for an ALSA device name.
fn output_id(device: &str) -> String {
    device.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' }).collect()
}

async fn publish_discovery(app: &App, client: &AsyncClient, prefix: &str, node: &str, base: &str) {
    let name = app.cfg().name;
    let device = json!({
        "identifiers": [node],
        "name": name,
        "manufacturer": "bluetooth-to-speaker",
        "model": "Bluetooth speaker",
        "sw_version": crate::VERSION,
        "configuration_url": format!("http://{}:{}/", crate::net::local_ip().map(|i| i.to_string()).unwrap_or_default(), app.cfg().http_port),
    });
    let common = |id: &str, ent_name: &str| {
        json!({
            "unique_id": format!("{node}_{id}"),
            "name": ent_name,
            "availability_topic": format!("{base}/availability"),
            "device": device,
        })
    };
    let state = format!("{base}/state");
    let mut entities: Vec<(&str, &str, serde_json::Value)> = Vec::new();

    let mut e = common("pair", "Pair new phone");
    e["command_topic"] = json!(format!("{base}/cmd/pair"));
    e["icon"] = json!("mdi:bluetooth-connect");
    entities.push(("button", "pair", e));

    let mut e = common("volume", "Volume");
    e["command_topic"] = json!(format!("{base}/cmd/volume"));
    e["state_topic"] = json!(state);
    e["value_template"] = json!("{{ value_json.volume }}");
    e["min"] = json!(0);
    e["max"] = json!(100);
    e["icon"] = json!("mdi:volume-high");
    entities.push(("number", "volume", e));

    for (id, label, tpl, icon) in [
        ("source", "Source", "{{ value_json.source }}", "mdi:speaker"),
        ("phone", "Connected phone", "{{ value_json.phone }}", "mdi:cellphone"),
        ("track", "Now playing", "{{ value_json.track }}", "mdi:music"),
    ] {
        let mut e = common(id, label);
        e["state_topic"] = json!(state);
        e["value_template"] = json!(tpl);
        e["icon"] = json!(icon);
        entities.push(("sensor", id, e));
    }

    // Setup problems: on when something needs the user; the text says what (details in the web UI).
    let mut e = common("problem", "Setup problem");
    e["state_topic"] = json!(state);
    e["value_template"] = json!("{{ 'ON' if value_json.problems | length > 0 else 'OFF' }}");
    e["json_attributes_topic"] = json!(state);
    e["json_attributes_template"] = json!("{{ {'problems': value_json.problems} | tojson }}");
    e["device_class"] = json!("problem");
    e["entity_category"] = json!("diagnostic");
    entities.push(("binary_sensor", "problem", e));

    let mut e = common("problem_text", "Setup problem details");
    e["state_topic"] = json!(state);
    e["value_template"] = json!("{{ value_json.problem }}");
    e["icon"] = json!("mdi:alert-circle-outline");
    e["entity_category"] = json!("diagnostic");
    entities.push(("sensor", "problem_text", e));

    let mut e = common("pairing", "Pairing");
    e["state_topic"] = json!(state);
    e["value_template"] = json!("{{ 'ON' if value_json.pairing else 'OFF' }}");
    e["icon"] = json!("mdi:bluetooth-audio");
    entities.push(("binary_sensor", "pairing", e));

    for (action, label, icon) in [
        ("play", "Play", "mdi:play"),
        ("pause", "Pause", "mdi:pause"),
        ("next", "Next track", "mdi:skip-next"),
        ("previous", "Previous track", "mdi:skip-previous"),
    ] {
        let mut e = common(action, label);
        e["command_topic"] = json!(format!("{base}/cmd/media"));
        e["payload_press"] = json!(action);
        e["icon"] = json!(icon);
        entities.push(("button", action, e));
    }

    let mut e = common("disconnect", "Disconnect phone");
    e["command_topic"] = json!(format!("{base}/cmd/disconnect"));
    e["icon"] = json!("mdi:bluetooth-off");
    entities.push(("button", "disconnect", e));

    for (id, label, icon, category) in [
        ("pair_cancel", "Stop pairing", "mdi:bluetooth-off", None),
        ("restore_volumes", "Restore output volumes", "mdi:volume-source", Some("config")),
        ("checks", "Check setup again", "mdi:refresh", Some("diagnostic")),
    ] {
        let mut e = common(id, label);
        e["command_topic"] = json!(format!("{base}/cmd/{id}"));
        e["icon"] = json!(icon);
        if let Some(c) = category {
            e["entity_category"] = json!(c);
        }
        entities.push(("button", id, e));
    }

    // Paired phones: pick one, then connect, play or forget it.
    let labels: Vec<String> = phones(app).into_iter().map(|(_, label)| label).collect();
    let mut e = common("phone_select", "Phone");
    e["command_topic"] = json!(format!("{base}/cmd/phone_select"));
    e["state_topic"] = json!(state);
    e["value_template"] = json!("{{ value_json.phone_selected }}");
    e["options"] = json!(if labels.is_empty() { vec!["none".to_string()] } else { labels });
    e["icon"] = json!("mdi:cellphone-cog");
    entities.push(("select", "phone_select", e));
    for (id, label, icon) in [
        ("phone_connect", "Connect phone", "mdi:bluetooth-connect"),
        ("phone_play", "Play from phone", "mdi:cellphone-play"),
        ("phone_forget", "Forget phone", "mdi:delete-outline"),
    ] {
        let mut e = common(id, label);
        e["command_topic"] = json!(format!("{base}/cmd/{id}"));
        e["icon"] = json!(icon);
        entities.push(("button", id, e));
    }

    // Settings that apply without a restart.
    let mut settings: Vec<(&str, String, serde_json::Value)> = Vec::new();
    let mut e = common("setting_name", "Bluetooth name");
    e["command_topic"] = json!(format!("{base}/cmd/setting/name"));
    e["state_topic"] = json!(state);
    e["value_template"] = json!("{{ value_json.name }}");
    e["min"] = json!(1);
    e["max"] = json!(248);
    e["icon"] = json!("mdi:rename");
    e["entity_category"] = json!("config");
    settings.push(("text", "setting_name".into(), e));
    for (key, label, icon) in FLAGS {
        let mut e = common(&format!("setting_{key}"), label);
        e["command_topic"] = json!(format!("{base}/cmd/setting/{key}"));
        e["state_topic"] = json!(state);
        e["value_template"] = json!(format!("{{{{ value_json.settings.{key} }}}}"));
        e["icon"] = json!(icon);
        e["entity_category"] = json!("config");
        settings.push(("switch", format!("setting_{key}"), e));
    }
    for (key, label, min, max, step, unit, icon) in NUMBERS {
        let mut e = common(&format!("setting_{key}"), label);
        e["command_topic"] = json!(format!("{base}/cmd/setting/{key}"));
        e["state_topic"] = json!(state);
        e["value_template"] = json!(format!("{{{{ value_json.settings.{key} }}}}"));
        e["min"] = json!(min);
        e["max"] = json!(max);
        e["step"] = json!(step);
        e["mode"] = json!("box");
        e["unit_of_measurement"] = json!(unit);
        e["icon"] = json!(icon);
        e["entity_category"] = json!("config");
        settings.push(("number", format!("setting_{key}"), e));
    }
    for (component, id, payload) in settings {
        let topic = format!("{prefix}/{component}/{node}/{id}/config");
        let _ = client.publish(topic, QoS::AtLeastOnce, true, payload.to_string()).await;
    }

    // One switch per output: play here on/off.
    let mut switches = Vec::new();
    let mut numbers = Vec::new();
    for o in app.cfg().outputs {
        let id = output_id(&o.device);
        let mut e = common(&format!("output_{id}"), &format!("Output {}", o.name));
        e["command_topic"] = json!(format!("{base}/cmd/output/{id}"));
        e["state_topic"] = json!(state);
        e["value_template"] = json!(format!("{{{{ value_json.outputs['{id}'] | default('OFF') }}}}"));
        e["icon"] = json!("mdi:speaker-wireless");
        switches.push((format!("output_{id}"), e));

        let mut e = common(&format!("output_volume_{id}"), &format!("Volume {}", o.name));
        e["command_topic"] = json!(format!("{base}/cmd/output_volume/{id}"));
        e["state_topic"] = json!(state);
        e["value_template"] = json!(format!("{{{{ value_json.output_volumes['{id}'] | default(0) }}}}"));
        e["min"] = json!(0);
        e["max"] = json!(100);
        e["icon"] = json!("mdi:volume-medium");
        // Unavailable while the output is off: only outputs that play have a volume.
        if let Some(m) = e.as_object_mut() {
            m.remove("availability_topic");
        }
        e["availability"] = json!([
            { "topic": format!("{base}/availability") },
            {
                "topic": state,
                "value_template": format!("{{{{ 'online' if value_json.outputs['{id}'] == 'ON' else 'offline' }}}}"),
            },
        ]);
        e["availability_mode"] = json!("all");
        numbers.push((format!("output_volume_{id}"), e));
    }
    for (id, payload) in numbers {
        let topic = format!("{prefix}/number/{node}/{id}/config");
        let _ = client.publish(topic, QoS::AtLeastOnce, true, payload.to_string()).await;
    }

    for (component, id, payload) in entities {
        let topic = format!("{prefix}/{component}/{node}/{id}/config");
        let _ = client.publish(topic, QoS::AtLeastOnce, true, payload.to_string()).await;
    }
    for (id, payload) in switches {
        let topic = format!("{prefix}/switch/{node}/{id}/config");
        let _ = client.publish(topic, QoS::AtLeastOnce, true, payload.to_string()).await;
    }
}
