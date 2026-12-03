# Bluetooth to Speaker (DLNA & MQTT support)

<p align="center"><img src="docs/images/icon-256.png" alt="" width="96"></p>

[![CI](https://github.com/rosenkolev/bluetooth-to-speaker/actions/workflows/ci.yml/badge.svg)](https://github.com/rosenkolev/bluetooth-to-speaker/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/rosenkolev/bluetooth-to-speaker)](https://github.com/rosenkolev/bluetooth-to-speaker/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

Turn a Raspberry Pi, a Radxa board, a NAS or any Linux box with Bluetooth into a Bluetooth
speaker. Phones play to it like to any speaker. Home Assistant and Music Assistant play to it
over DLNA, and MQTT gives Home Assistant its controls. It runs as one small container: about
6 MB of memory.

## Features

- **Bluetooth speaker.** Phones stream over Bluetooth (A2DP, SBC). The phone's volume buttons
  and the speaker volume stay in sync.
- **Safe pairing.** The speaker stays hidden until you press **Pair new phone**; then it is
  visible for 2 minutes. Paired phones reconnect at any time.
- **Switch phones.** Pick the speaker on another paired phone or tablet and press play.
- **Several outputs.** Jack, HDMI and USB sound cards, alone or several at once, kept in sync.
  Each output has its own volume, default volume and delay. The web UI says when a receiver
  drops the HDMI connection, and **Keep HDMI on** keeps the port working for receivers that
  do that often.
- **DLNA.** A media player for Home Assistant TTS, the media browser and Music Assistant.
  When Home Assistant speaks, the phone pauses and resumes afterwards.
- **MQTT.** On by default: Home Assistant finds the speaker by itself, with controls for
  pairing, phones, outputs, volumes and settings. Without a broker the web UI says so, and
  everything else works.
- **TV and receiver (HDMI-CEC).** With [bluetooth-to-hdmi-cec](https://github.com/rosenkolev/bluetooth-to-hdmi-cec)
  on the same MQTT broker, the receiver turns on when a phone connects or plays and goes back
  to how it was when it stops. TV remote keys control playback, TV volume keys the volume.
- **Web UI** for everything, on port 8780.
- **Light and small.** One container of about 15 MB that uses a few MB of memory and almost
  no CPU. Gentle on Wi-Fi: low radio use, for boards where Wi-Fi and Bluetooth share one chip.
- **Secured.** No privileged mode and no host changes (except **Keep HDMI on**, which you
  turn on yourself): it uses the host's BlueZ over D-Bus.
  It runs as a normal user with only real-time audio priority, on a read-only file system.
  Its API serves only its own web UI; everything else goes through MQTT.

## Install

### Docker Compose

```yaml
services:
  bluetooth-to-speaker:
    image: ghcr.io/rosenkolev/bluetooth-to-speaker:latest
    container_name: bluetooth-to-speaker
    restart: unless-stopped
    network_mode: host
    devices:
      - /dev/snd:/dev/snd
    volumes:
      - /run/dbus:/run/dbus:ro
      - ./data:/data
      - /sys:/host/sys # optional: "Keep HDMI on"
      - /lib/firmware/edid:/host/firmware/edid # optional: "Keep HDMI on"
    cap_drop: [ALL]
    cap_add: [CHOWN, SETUID, SETGID, SYS_NICE] # starts as root, then runs as user 1000
    read_only: true
```

Then open `http://<host>:8780` and press **Pair new phone**. If something on the host is
missing (BlueZ, a firewall rule, another Bluetooth receiver), the web UI says what and shows
the command that fixes it. With a host firewall (firewalld, ufw), open TCP 8780 and UDP 1900:
see [troubleshooting](docs/troubleshooting.md#the-web-ui-does-not-open-from-other-devices).
A commented version is in [deploy/compose.yaml](deploy/compose.yaml).

### Home Assistant add-on

[![Add repository](https://my.home-assistant.io/badges/supervisor_add_addon_repository.svg)](https://my.home-assistant.io/redirect/supervisor_add_addon_repository/?repository_url=https%3A%2F%2Fgithub.com%2Frosenkolev%2Fbluetooth-to-speaker)

Or add `https://github.com/rosenkolev/bluetooth-to-speaker` in
**Settings > Add-ons > Add-on store > ⋮ > Repositories**, then install **Bluetooth to Speaker**.

### CasaOS, Docker Apps

In the app store [rosenkolev/app-store](https://github.com/rosenkolev/app-store):

- **CasaOS:** **App Store > More apps > Add source**, `https://github.com/rosenkolev/app-store/archive/refs/heads/main.zip`
- **Docker Apps** (Home Assistant): add the app store repository `https://github.com/rosenkolev/app-store`, format CasaOS

## With bluetooth-to-hdmi-cec on the same host

[bluetooth-to-hdmi-cec](https://github.com/rosenkolev/bluetooth-to-hdmi-cec) controls the TV
and receiver. Both apps use the host's Bluetooth adapter, so phones see one device for audio
and keys.

- The Bluetooth name is the adapter's, so both apps show the same one. **Change** on either
  web page renames it (by default it is the host's name).
- This app pairs phones; the gateway's **Pair a phone** opens the pairing window here.
- Both apps use the same MQTT broker and the same variables (`MQTT_HOST`, `MQTT_PORT`,
  `MQTT_USERNAME`, `MQTT_PASSWORD`, `BT_ADAPTER`, `PUID`, `PGID`). MQTT is on by default in
  both, so they find each other without extra settings.

## Before you start

- **BlueZ** must run on the host (`bluetoothd`); almost every Linux has it.
- **No other Bluetooth audio receiver** on the host: PipeWire or PulseAudio with Bluetooth,
  or bluez-alsa, compete for the phone. See [troubleshooting](docs/troubleshooting.md).
- `arm64` or `amd64`.

## Documentation

- [Configuration](docs/configuration.md): every setting and environment variable
- [Home Assistant](docs/home-assistant.md): DLNA player, MQTT entities, examples
- [Hardware](docs/hardware.md): tested boards, outputs, Wi-Fi and Bluetooth on one chip
- [Troubleshooting](docs/troubleshooting.md)
- [Development](docs/development.md): how it works, building, the test sandbox, releases

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Security reports: [SECURITY.md](SECURITY.md).

## License

[MIT](LICENSE). The image includes libsbc (LGPL-2.1, linked dynamically) and alsa-lib
(LGPL-2.1); Rust dependencies are under MIT, Apache-2.0, MPL-2.0 and similar licenses.
