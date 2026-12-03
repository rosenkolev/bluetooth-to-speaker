//! "Keep HDMI on": some receivers and TVs drop the HDMI connection (hot-plug) in standby,
//! when they switch inputs, or now and then for no reason. The board then turns the port
//! off, and the audio goes nowhere until the receiver connects again.
//!
//! With the option on for an output, the app keeps that port on with the EDID it learned
//! from the receiver, using standard kernel interfaces:
//! - the EDID is written to `/lib/firmware/edid/b2s-<port>.bin`;
//! - the kernel's `drm.edid_firmware` setting names it for the port;
//! - the port's `status` is set to `on`, so a dropped hot-plug no longer turns it off.
//!
//! Nothing survives a reboot, and turning the option off undoes all three. The writes need
//! root: a small helper process, forked before the app drops root, does only these writes,
//! with no capabilities, and checks every request.

use crate::app::App;
use crate::checks::{Level, Problem};
use crate::config::OutputCfg;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

/// The host's /sys, mounted read-write (only the helper writes through it).
const HOST_SYS: &str = "/host/sys";
/// The host's /lib/firmware/edid, mounted read-write.
const HOST_EDID: &str = "/host/firmware/edid";
/// The kernel's EDID setting; older kernels keep it in drm_kms_helper.
const EDID_PARAMS: [&str; 2] =
    ["module/drm/parameters/edid_firmware", "module/drm_kms_helper/parameters/edid_firmware"];

/// Connection to the helper; None when the app did not start as root.
static HELPER: Mutex<Option<BufReader<UnixStream>>> = Mutex::new(None);
/// Ports this process keeps on, with the EDID used.
static KEPT: Mutex<Option<HashMap<String, Vec<u8>>>> = Mutex::new(None);

/// What the app learned about an HDMI output: its port and the receiver's EDID.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Learned {
    /// DRM connector, e.g. "card0-HDMI-A-2".
    pub connector: String,
    /// The EDID, hex.
    pub edid: String,
}

/// Start the helper. Call before the app drops root and before any thread starts.
pub fn start_helper() {
    if unsafe { libc::geteuid() } != 0 {
        return;
    }
    let Ok((parent, child)) = UnixStream::pair() else { return };
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return;
    }
    if pid == 0 {
        drop(parent);
        helper_main(child);
    }
    drop(child);
    let _ = parent.set_read_timeout(Some(Duration::from_secs(5)));
    *HELPER.lock().unwrap() = Some(BufReader::new(parent));
}

/// The helper process: root without capabilities, until the app closes the connection.
fn helper_main(sock: UnixStream) -> ! {
    unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
    }
    let _ = crate::privilege::set_caps(0);
    let mut out = match sock.try_clone() {
        Ok(s) => s,
        Err(_) => unsafe { libc::_exit(1) },
    };
    for line in BufReader::new(sock).lines() {
        let Ok(line) = line else { break };
        let reply = match handle(&line) {
            Ok(()) => "ok".to_string(),
            Err(e) => format!("error {}", e.replace('\n', " ")),
        };
        if writeln!(out, "{reply}").is_err() {
            break;
        }
    }
    unsafe { libc::_exit(0) }
}

/// One request: "on <connector> <edid hex>" or "off <connector>".
fn handle(line: &str) -> Result<(), String> {
    let mut parts = line.split(' ');
    let (cmd, conn) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let port = port_name(conn).ok_or("not an HDMI or DisplayPort connector")?;
    let sys = Path::new(HOST_SYS);
    let status = sys.join("class/drm").join(conn).join("status");
    if !status.exists() {
        return Err(format!("{HOST_SYS} is not mounted, or there is no port {conn}"));
    }
    let param = EDID_PARAMS
        .iter()
        .map(|p| sys.join(p))
        .find(|p| p.exists())
        .ok_or("this kernel has no edid_firmware setting")?;
    let file = format!("b2s-{port}.bin");
    let fw = Path::new(HOST_EDID).join(&file);
    match cmd {
        "on" => {
            let edid = from_hex(parts.next().unwrap_or("")).ok_or("bad EDID")?;
            check_edid(&edid)?;
            if !Path::new(HOST_EDID).is_dir() {
                return Err(format!("{HOST_EDID} is not mounted"));
            }
            let tmp = fw.with_extension("tmp");
            std::fs::write(&tmp, &edid)
                .and_then(|_| std::fs::rename(&tmp, &fw))
                .map_err(|e| format!("{}: {e}", fw.display()))?;
            let current = std::fs::read_to_string(&param).unwrap_or_default();
            let value = merge_param(&current, port, Some(&format!("edid/{file}")))?;
            write_sys(&param, &value)?;
            write_sys(&status, "on")
        }
        "off" => {
            write_sys(&status, "detect")?;
            let current = std::fs::read_to_string(&param).unwrap_or_default();
            let value = merge_param(&current, port, None)?;
            write_sys(&param, &value)?;
            let _ = std::fs::remove_file(&fw);
            Ok(())
        }
        _ => Err("unknown request".into()),
    }
}

fn write_sys(path: &Path, value: &str) -> Result<(), String> {
    std::fs::write(path, value).map_err(|e| format!("{}: {e}", path.display()))
}

/// "card0-HDMI-A-2" → "HDMI-A-2". Only HDMI and DisplayPort connectors.
fn port_name(conn: &str) -> Option<&str> {
    let rest = conn.strip_prefix("card")?;
    let (n, port) = rest.split_once('-')?;
    let plain = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    let video = port.starts_with("HDMI-") || port.starts_with("DP-");
    (conn.len() <= 32 && !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) && plain(port) && video).then_some(port)
}

/// A complete EDID: header, 1–4 blocks of 128 bytes, every block's checksum right.
fn check_edid(edid: &[u8]) -> Result<(), String> {
    const HEADER: [u8; 8] = [0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0];
    if edid.is_empty() || edid.len() % 128 != 0 || edid.len() > 512 || edid[..8] != HEADER {
        return Err("not an EDID".into());
    }
    if edid.chunks(128).any(|b| b.iter().fold(0u8, |a, &x| a.wrapping_add(x)) != 0) {
        return Err("EDID checksum wrong".into());
    }
    Ok(())
}

/// The kernel's `edid_firmware` value with this port's entry set (`file`) or removed.
/// Entries for other ports stay. A value without a port name applies to every port; that
/// was set by the system owner, so it is left alone.
fn merge_param(current: &str, port: &str, file: Option<&str>) -> Result<String, String> {
    let mut entries: Vec<String> = current
        .trim()
        .split(',')
        .map(str::trim)
        .filter(|e| !e.is_empty() && *e != "(null)")
        .map(str::to_string)
        .collect();
    if entries.iter().any(|e| !e.contains(':')) {
        return Err("the kernel option drm.edid_firmware is set for all ports; not changed".into());
    }
    entries.retain(|e| e.split(':').next() != Some(port));
    if let Some(f) = file {
        entries.push(format!("{port}:{f}"));
    }
    Ok(entries.join(","))
}

fn to_hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn from_hex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

/// Ask the helper. Err when it is not running or the request failed.
fn request(line: &str) -> Result<(), String> {
    let mut guard = HELPER.lock().unwrap();
    let Some(conn) = guard.as_mut() else {
        return Err("the app was not started as root, so it cannot change the HDMI port".into());
    };
    writeln!(conn.get_mut(), "{line}").map_err(|e| format!("helper: {e}"))?;
    let mut reply = String::new();
    conn.read_line(&mut reply).map_err(|e| format!("helper: {e}"))?;
    match reply.trim() {
        "ok" => Ok(()),
        r => Err(r.strip_prefix("error ").unwrap_or(r).to_string()),
    }
}

/// The DRM connector whose EDID belongs to the device in this ELD (manufacturer and
/// product code match). None when there is no single match.
fn connector_for_eld(eld: &[u8]) -> Option<(String, Vec<u8>)> {
    let id = eld.get(16..20)?;
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/sys/class/drm").ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if port_name(&name).is_none() {
            continue;
        }
        let Ok(edid) = std::fs::read(entry.path().join("edid")) else { continue };
        if edid.get(8..12) == Some(id) && check_edid(&edid).is_ok() {
            found.push((name, edid));
        }
    }
    (found.len() == 1).then(|| found.remove(0))
}

/// HDMI addresses ("1.3.0.0") of the ports the enabled outputs play on, from the EDIDs
/// learned while they played. The same address as the gateway's on that port.
pub fn output_addresses(app: &App) -> Vec<String> {
    let learned = load_learned(app);
    app.cfg()
        .outputs
        .iter()
        .filter(|o| o.enabled)
        .filter_map(|o| learned.get(&o.device))
        .filter_map(|l| from_hex(&l.edid))
        .filter_map(|edid| physical_address(&edid))
        .collect()
}

/// The physical address in an EDID: the HDMI vendor block (IEEE OUI 00-0C-03) of a
/// CTA-861 extension.
fn physical_address(edid: &[u8]) -> Option<String> {
    for block in edid.chunks(128).skip(1).filter(|b| b.len() == 128 && b[0] == 0x02) {
        let end = (block[2] as usize).clamp(4, 127);
        let mut i = 4;
        while i < end {
            let (tag, len) = (block[i] >> 5, (block[i] & 0x1f) as usize);
            let data = block.get(i + 1..i + 1 + len)?;
            if tag == 3 && len >= 5 && data[..3] == [0x03, 0x0c, 0x00] {
                let (ab, cd) = (data[3], data[4]);
                return Some(format!("{}.{}.{}.{}", ab >> 4, ab & 0xf, cd >> 4, cd & 0xf));
            }
            i += 1 + len;
        }
    }
    None
}

fn learned_path(app: &App) -> PathBuf {
    app.data_dir.join("hdmi.json")
}

fn load_learned(app: &App) -> HashMap<String, Learned> {
    std::fs::read_to_string(learned_path(app)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

/// What the app knows about this output's port.
pub fn learned(app: &App, device: &str) -> Option<Learned> {
    load_learned(app).remove(device)
}

/// The receiver is connected: remember its port and EDID (saved only when they change).
/// False when the port could not be found yet (the EDID is read a moment after the ELD).
pub fn learn(app: &App, device: &str, eld: &[u8]) -> bool {
    let Some((connector, edid)) = connector_for_eld(eld) else {
        log::debug!("output {device}: no HDMI port with this receiver's EDID yet");
        return false;
    };
    let entry = Learned { connector, edid: to_hex(&edid) };
    let mut all = load_learned(app);
    if all.get(device) == Some(&entry) {
        return true;
    }
    log::info!("output {device}: learned HDMI port {} and its EDID", entry.connector);
    all.insert(device.to_string(), entry);
    if let Ok(s) = serde_json::to_string_pretty(&all) {
        let tmp = learned_path(app).with_extension("tmp");
        if std::fs::write(&tmp, s).and_then(|_| std::fs::rename(&tmp, learned_path(app))).is_err() {
            log::warn!("cannot save {}", learned_path(app).display());
        }
    }
    // A new EDID while the port is kept on: use it.
    if app.cfg().keep_hdmi_on {
        apply(app, device);
    }
    true
}

/// Bring the kernel in line with the setting for one output: kept on while the setting is
/// on and the output is enabled.
pub fn apply(app: &App, device: &str) {
    let cfg = app.cfg();
    let keep = cfg.keep_hdmi_on && cfg.outputs.iter().any(|o| o.device == device && o.enabled);
    let id = format!("hdmi_keep:{device}");
    let mut kept = KEPT.lock().unwrap();
    let kept = kept.get_or_insert_with(HashMap::new);
    let Some(l) = learned(app, device) else {
        if keep {
            app.set_problem(Problem::new(
                &id,
                Level::Info,
                "Keep HDMI on: waiting for the receiver",
                "Turn the receiver on and switch it to this input once, so the app can learn it.",
            ));
        } else {
            app.clear_problem(&id);
        }
        return;
    };
    let edid = from_hex(&l.edid).unwrap_or_default();
    let res = if keep {
        if kept.get(&l.connector) == Some(&edid) {
            return;
        }
        request(&format!("on {} {}", l.connector, l.edid)).map(|_| {
            log::info!("output {device}: keeping HDMI port {} on", l.connector);
            kept.insert(l.connector.clone(), edid);
        })
    } else {
        if kept.remove(&l.connector).is_none() && !forced(&l.connector) {
            app.clear_problem(&id);
            return;
        }
        request(&format!("off {}", l.connector))
            .map(|_| log::info!("output {device}: HDMI port {} back to normal", l.connector))
    };
    match res {
        Ok(()) => app.clear_problem(&id),
        Err(e) => app.set_problem(
            Problem::new(&id, Level::Warning, "Keep HDMI on does not work", e)
                .fix(&[
                    "# docker-compose.yml, volumes of bluetooth-to-speaker:",
                    "- /sys:/host/sys",
                    "- /lib/firmware/edid:/host/firmware/edid",
                ])
                .help("keep-hdmi-on"),
        ),
    }
}

/// The port was kept on by an earlier run of the app (the kernel keeps it until reboot).
fn forced(connector: &str) -> bool {
    let current =
        EDID_PARAMS.iter().find_map(|p| std::fs::read_to_string(Path::new("/sys").join(p)).ok()).unwrap_or_default();
    port_name(connector)
        .is_some_and(|port| current.split(',').any(|e| e.trim() == format!("{port}:edid/b2s-{port}.bin")))
}

/// Apply the setting to every HDMI output (at start and after the settings change).
pub fn sync(app: &App) {
    let known = load_learned(app);
    let outputs: Vec<OutputCfg> = app.cfg().outputs;
    for o in outputs {
        if known.contains_key(&o.device) || (o.enabled && crate::output::HdmiLink::open(&o.device).is_some()) {
            apply(app, &o.device);
        }
    }
    // Outputs no longer in the list: their ports go back to normal.
    for device in known.keys().filter(|d| !app.cfg().outputs.iter().any(|o| &o.device == *d)) {
        apply(app, device);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edid_physical_address() {
        let mut edid = vec![0u8; 256];
        edid[128] = 0x02;
        edid[130] = 12; // data blocks end
        edid[132..138].copy_from_slice(&[0x65, 0x03, 0x0c, 0x00, 0x13, 0x00]);
        assert_eq!(physical_address(&edid).as_deref(), Some("1.3.0.0"));
        assert_eq!(physical_address(&edid[..128]), None);
    }

    #[test]
    fn ports() {
        assert_eq!(port_name("card0-HDMI-A-2"), Some("HDMI-A-2"));
        assert_eq!(port_name("card1-DP-1"), Some("DP-1"));
        assert_eq!(port_name("card0-Writeback-1"), None);
        assert_eq!(port_name("card0-HDMI-A-1/../x"), None);
        assert_eq!(port_name("HDMI-A-1"), None);
    }

    #[test]
    fn params() {
        let f = Some("edid/b2s-HDMI-A-2.bin");
        assert_eq!(merge_param("", "HDMI-A-2", f).unwrap(), "HDMI-A-2:edid/b2s-HDMI-A-2.bin");
        assert_eq!(merge_param("(null)\n", "HDMI-A-2", f).unwrap(), "HDMI-A-2:edid/b2s-HDMI-A-2.bin");
        assert_eq!(
            merge_param("DP-1:edid/x.bin,HDMI-A-2:edid/old.bin", "HDMI-A-2", f).unwrap(),
            "DP-1:edid/x.bin,HDMI-A-2:edid/b2s-HDMI-A-2.bin"
        );
        assert_eq!(merge_param("DP-1:edid/x.bin,HDMI-A-2:edid/b2s.bin", "HDMI-A-2", None).unwrap(), "DP-1:edid/x.bin");
        assert!(merge_param("edid/1920x1080.bin", "HDMI-A-2", f).is_err());
    }

    #[test]
    fn edid_checks() {
        let mut e = vec![0u8; 128];
        e[..8].copy_from_slice(&[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
        let sum = e.iter().fold(0u8, |a, &x| a.wrapping_add(x));
        e[127] = 0u8.wrapping_sub(sum);
        assert!(check_edid(&e).is_ok());
        e[20] = 1;
        assert!(check_edid(&e).is_err());
        assert!(check_edid(&e[..100]).is_err());
        assert_eq!(from_hex(&to_hex(&e)), Some(e));
        assert_eq!(from_hex("0g"), None);
    }
}
