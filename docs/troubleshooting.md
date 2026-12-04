# Troubleshooting

The app checks its setup at start and every minute. When something is wrong, the web UI
shows a **Setup** card with the cause and the command that fixes it, the log has the same
line, and Home Assistant (MQTT) has a **Setup problem** sensor. After a fix, press **Check
again**. The app never changes the host itself.

The log: `docker logs bluetooth-to-speaker` (add-on: the **Log** tab).

## Runs as root

The app starts as root only to give the data folder and the sound devices to user 1000,
then runs as that user. Through the host's D-Bus, root could control the whole host; a
normal user can use Bluetooth and nothing else. When that switch is not possible, the app
stays root (everything still works) and says why:

- **Missing capabilities**: add `CHOWN`, `SETUID` and `SETGID` to `cap_add` (see
  [compose.yaml](../deploy/compose.yaml)).
- **BlueZ allows only root**: some distributions limit BlueZ to root and the `bluetooth`
  group. Allow user 1000, then restart the app:

  ```sh
  echo '<busconfig><policy user="1000"><allow send_destination="org.bluez"/></policy></busconfig>' \
    | sudo tee /etc/dbus-1/system.d/bluetooth-to-speaker.conf
  sudo systemctl reload dbus
  ```

- Another user: set `PUID` and `PGID`. To stay root on purpose: `RUN_AS_ROOT=1`.

Going back to version 0.1.0 after a newer version: 0.1.0 runs as root and cannot read the
settings files of the new user, and replaces them with defaults. Give the files to root
first: `sudo chown -R 0:0 <data folder>`.

## The phone does not see the speaker

The speaker is hidden on purpose. Press **Pair new phone** in the web UI (or the Home
Assistant Pairing switch); it is visible for 2 minutes.

## The phone sees the speaker but cannot connect or pair

- **The phone forgot the speaker, the speaker did not forget the phone.** The phone then
  connects and drops at once. Press **Pair new phone** and try again from the phone: after
  two such drops in the pairing window, the speaker removes its old pairing and the phone
  pairs fresh.
- **The Bluetooth controller stopped taking connections.** Some controllers (Realtek, for
  example on the Radxa ROCK 5B) do this after a while; the kernel log shows
  `hci0: command 0x2042 tx timeout`. **Pair new phone** switches the adapter off and on
  first (only when no phone is connected), which brings it back.
- **Home Assistant's Bluetooth integration uses the same adapter.** Its constant scanning
  is what usually stalls such controllers. Give Home Assistant its own adapter (an ESPHome
  Bluetooth proxy or a USB dongle) and disable the shared one in **Settings > Devices &
  services > Bluetooth**.

## Another program takes the phone's audio

Only one program can be the Bluetooth speaker. The app finds bluez-alsa as a service, and
PipeWire or PulseAudio when a phone's sound goes to them instead. Look for them:

```sh
ps -e | grep -Ei 'pipewire|pulse|wireplumber|bluealsa'
```

- **bluez-alsa**: `sudo systemctl disable --now bluealsa bluealsa-aplay`
- **PipeWire** (desktops): keep Bluetooth headsets working, and stop PipeWire from being a
  speaker:

  ```sh
  mkdir -p ~/.config/wireplumber/wireplumber.conf.d
  echo 'monitor.bluez.properties = { bluez5.roles = [ a2dp_source hfp_ag hsp_ag bap_source ] }' \
    > ~/.config/wireplumber/wireplumber.conf.d/90-no-speaker.conf
  systemctl --user restart wireplumber
  ```

- **PulseAudio**: remove its Bluetooth module (`sudo apt remove pulseaudio-module-bluetooth`).

## "BlueZ not reachable" or "No adapter"

- `/run/dbus` must be mounted into the container, and `bluetoothd` must run on the host
  (`systemctl status bluetooth`). Not installed: `sudo apt install bluez` (Debian, Ubuntu,
  Raspberry Pi OS), `sudo dnf install bluez` (Fedora), then
  `sudo systemctl enable --now bluetooth`.
- The adapter must be on: `bluetoothctl power on`. Blocked: `sudo rfkill unblock bluetooth`.
  Check the name with `bluetoothctl list` and set `adapter` (`BT_ADAPTER`) to match.

## No sound

- Check **Play on** in the web UI: at least one output must be on, and its state should be
  **playing** while music plays.
- An output shows **unavailable**: the device is missing. For HDMI, the TV must be on.
- **Used by another program**: PulseAudio, PipeWire or another player on the host keeps the
  card open. `sudo fuser -v /dev/snd/*` shows which.
- Jack still silent: some codecs start muted. Run `alsamixer -c <card>` on the host and
  unmute the headphone or line-out switches.
- `/dev/snd` must be passed to the container.

## HDMI no signal

The output shows **no signal** and the web UI shows "No HDMI signal": audio plays, but
nothing on the HDMI port takes it.

- Turn the receiver or TV off and on again, or switch it to the input the board is connected
  to. The sound starts by itself; there is no need to stop the music.
- Some receivers drop the HDMI connection in standby, when they switch inputs, or when the TV
  after them turns off. The board then stops sending to that port until the receiver connects
  again.
- The message clears when the receiver is back, or when the music stops.
- Look in the receiver's HDMI settings for an option that keeps HDMI working in standby,
  often called "Standby Through", "HDMI Pass Through" or "HDMI Control". Turning it on often
  stops the drops.
- If the CEC gateway (bluetooth-to-hdmi-cec) is installed and reaches the receiver over
  HDMI-CEC, it turns the receiver on when music starts.

### Keep HDMI on

When nothing above helps, turn on **Force keep HDMI ON** in **Outputs** (also a switch in Home
Assistant). It applies to every enabled HDMI output.

**Why.** An HDMI receiver tells the board "I am here" with a hot-plug signal, and sends its
EDID: the list of video and audio formats it takes. Many receivers drop the hot-plug signal
in standby, when they switch inputs, or when the TV after them turns off, and some drop it
now and then for no reason. The board then turns the port off. When the receiver comes back,
the board does not always read its EDID again; without it the port sends video without
audio. Either way the music goes nowhere until the receiver is turned off and on. This is a
common problem with Raspberry Pi, Rockchip and other Linux boards; media centres such as
LibreELEC fix it by hand with kernel boot options. This setting does the same at run time,
without touching the boot configuration.

**How it works.**

1. While music plays to the receiver, the app finds its HDMI port and saves its EDID in the
   data folder (`hdmi.json`). Play to the receiver once while it is on and on that input,
   so the app can learn it. Until then the web UI shows "waiting for the receiver".
2. With the setting on, the app keeps the port on with that EDID, using standard kernel
   interfaces on the host:
   - the EDID is written to `/lib/firmware/edid/b2s-<port>.bin`;
   - the kernel setting `drm.edid_firmware` names that file for the port (entries for other
     ports stay as they are);
   - the port's status is set to `on`, so a dropped hot-plug signal no longer turns it off.
3. The board keeps sending sound to the port. When the receiver is back on that input, the
   music plays at once.

It keeps the port on only; it does not turn the receiver on. For that, see the CEC gateway
above.

**Risks.**

- It changes the host's HDMI port settings until a reboot or until the setting is turned
  off. Nothing is written to the boot configuration, so a reboot always gives the normal
  behavior back.
- A different TV or screen plugged into such a port gets the learned receiver's formats, and
  the port counts as connected even with nothing plugged in. Turn the setting off before you
  rewire, then turn it on again and play once, so the app learns the new device.
- Writing the port status makes the board set up the port again, which can cause a short
  blink on a screen on that port.

**Turning it off** sets the port back to automatic detection, removes the entry from
`drm.edid_firmware` and deletes the EDID file. Turning an output off in the settings does
the same for its port.

**Security.** The writes need root. A small helper process, started before the app drops
root, does only these writes: it runs as root with no capabilities, accepts only two
requests (keep a port on, set it back), and checks the port name and the EDID (header and
checksums) first. The app itself still runs as a normal user. It needs these mounts, which
are in the default compose files; remove them to opt out completely:

```yaml
    volumes:
      - /sys:/host/sys
      - /lib/firmware/edid:/host/firmware/edid
```

Not available in the Home Assistant add-on. If the kernel option `drm.edid_firmware` is
already set for all ports (a boot option set by the system owner), the app leaves it alone
and says so.

## Settings are lost after a restart

The data folder is not writable. The app gives it to its user at start (with the `CHOWN`
capability); without that capability, give it yourself: `sudo chown -R 1000:1000 ./data`.

## The web UI does not open from other devices

It opens on the host itself (`curl http://127.0.0.1:8780`) but not from your PC or phone:
the host's firewall blocks it. The app uses the host network, so the firewall filters it,
unlike containers with published ports, which Docker opens itself. Open TCP 8780 (web UI,
DLNA player) and UDP 1900 (DLNA discovery):

```sh
# firewalld (Fedora, Rocky, Debian with firewalld): zone of your LAN interface
sudo firewall-cmd --permanent --zone=home --add-port=8780/tcp --add-port=1900/udp
sudo firewall-cmd --reload
# ufw (Ubuntu)
sudo ufw allow 8780/tcp && sudo ufw allow 1900/udp
```

The app reads firewalld's rules and shows the exact command for your zone. It cannot read
ufw's.

## Home Assistant entities are missing

MQTT is off, or the broker refuses the app. Set the broker with `MQTT_HOST`,
`MQTT_USERNAME` and `MQTT_PASSWORD` (the add-on finds the Mosquitto add-on by itself).
**Diagnostics** in the web UI shows the connection. See
[Home Assistant](home-assistant.md).

## Home Assistant does not find the DLNA player

- The app needs the host network (`network_mode: host`) for SSDP discovery.
- Discovery can take a few minutes after Home Assistant starts.
- Several network interfaces (Docker bridges, VPN): set `ADVERTISE_IP` to the LAN address.

## Wi-Fi drops or the board freezes while streaming

See [Wi-Fi and Bluetooth on one chip](hardware.md#wi-fi-and-bluetooth-on-one-chip).

## Stutter

- Raise `latency_ms` (buffer) to 300–500.
- Lower the quality to **Wi-Fi friendly**.
- Check the **underruns** counter under **Diagnostics** in the web UI.
