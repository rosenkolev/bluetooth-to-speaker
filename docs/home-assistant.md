# Home Assistant

There are two ways in, and you can use both:

- **DLNA player:** a `media_player` entity. Home Assistant and Music Assistant play to it.
- **MQTT:** buttons, sliders and sensors for everything else: pairing, outputs, the phone.

## DLNA player

Home Assistant discovers the speaker by itself, a few minutes after both are running.
Add it in **Settings > Devices & services > DLNA Digital Media Renderer**.
Discovery needs the app on the host network (`network_mode: host`).

The media player has play, pause, stop and volume. Use it for:

- **Text to speech:** `tts.speak` with the speaker as the media player.
- **The media browser:** local media, radio stations.
- **Music Assistant:** the speaker appears as a DLNA player.

When Home Assistant starts playing, a phone that was playing is paused. After Home Assistant
stops, the phone resumes (setting `resume_bluetooth`).

The DLNA volume is the main volume, shared with the phone.

## MQTT controls

The speaker creates its Home Assistant entities itself, through MQTT discovery. You need an
MQTT broker and the MQTT integration in Home Assistant; nothing else to configure there.

### 1. MQTT broker

**Home Assistant OS or Supervised:** install the **Mosquitto broker** add-on
(**Settings > Add-ons > Add-on store**) and start it.
Then create a user for the speaker: **Settings > People > Users > Add user**, for example
`speaker`, with a password, **Can only log in from the local network** on. The Mosquitto
add-on accepts Home Assistant users.

**Home Assistant in Docker:** run Mosquitto next to it:

```yaml
services:
  mosquitto:
    image: eclipse-mosquitto:2
    container_name: mosquitto
    restart: unless-stopped
    ports:
      - 1883:1883
    volumes:
      - ./mosquitto/config:/mosquitto/config
      - ./mosquitto/data:/mosquitto/data
```

with `./mosquitto/config/mosquitto.conf`:

```text
listener 1883
allow_anonymous false
password_file /mosquitto/config/passwords
persistence true
persistence_location /mosquitto/data/
```

Create the login: `docker exec -it mosquitto mosquitto_passwd -c /mosquitto/config/passwords speaker`,
then `docker restart mosquitto`.

### 2. MQTT integration in Home Assistant

**Settings > Devices & services > Add integration > MQTT.** On Home Assistant OS, the
Mosquitto add-on is found automatically: press **Submit**. Otherwise enter the broker's
address (`127.0.0.1` when Mosquitto runs on the same host), port `1883` and the login.

### 3. Connect the speaker

- **Home Assistant add-on:** nothing to do. With the Mosquitto add-on running, the speaker
  connects by itself.
- **Docker, CasaOS:** set `MQTT_HOST` (the IP of the machine running Mosquitto),
  `MQTT_USERNAME` and `MQTT_PASSWORD` in the compose file, then restart the container.

The log shows `mqtt connected to …`. In Home Assistant, **Settings > Devices & services >
MQTT > Devices** now lists a device named after the speaker.

### 4. Dashboard

A card with everything, assuming the speaker is named **Bluetooth Speaker** and has the
outputs **Audio jack** and **HDMI TV** (entity IDs follow the names; check them on the
device page):

```yaml
type: vertical-stack
cards:
  - type: media-control
    entity: media_player.bluetooth_speaker
  - type: entities
    title: Speaker
    entities:
      - entity: sensor.bluetooth_speaker_connected_phone
      - entity: sensor.bluetooth_speaker_now_playing
      - entity: number.bluetooth_speaker_volume
      - type: section
        label: Outputs
      - entity: switch.bluetooth_speaker_output_audio_jack
      - entity: number.bluetooth_speaker_volume_audio_jack
      - entity: switch.bluetooth_speaker_output_hdmi_tv
      - entity: number.bluetooth_speaker_volume_hdmi_tv
      - type: section
      - entity: button.bluetooth_speaker_pair_new_phone
      - entity: binary_sensor.bluetooth_speaker_pairing
  - type: horizontal-stack
    cards:
      - type: button
        entity: button.bluetooth_speaker_previous_track
        show_name: false
      - type: button
        entity: button.bluetooth_speaker_play
        show_name: false
      - type: button
        entity: button.bluetooth_speaker_pause
        show_name: false
      - type: button
        entity: button.bluetooth_speaker_next_track
        show_name: false
```

The `media-control` card needs the DLNA player (see above).

### If the entities are unavailable

- **Unavailable** means the speaker is offline for MQTT: check its log for `mqtt:` errors
  (wrong host, login or port).
- **No device at all:** the discovery prefix must match Home Assistant's (default
  `homeassistant`).
- **Renamed outputs:** new entities appear for new output names. Remove the old ones on
  the device page.

## MQTT entities

All entities belong to one device, named after the speaker.

| Entity | Description |
| - | - |
| `button` Pair new phone | Opens the pairing window |
| `button` Stop pairing | Closes the pairing window |
| `binary_sensor` Pairing | On while the speaker is visible |
| `select` Phone | Paired phones; the phone buttons act on this one. Defaults to the phone that plays |
| `button` Connect phone, Play from phone, Forget phone | Act on the phone chosen in **Phone** |
| `number` Volume | Main volume |
| `switch` Output *name* | Play on this output, one per output |
| `number` Volume *name* | Volume of this output, one per output |
| `sensor` Source | `idle`, `bluetooth` or `network` |
| `sensor` Connected phone | Name of the phone that plays, or `none` |
| `sensor` Now playing | Artist and title |
| `button` Play, Pause, Next track, Previous track | Control the phone |
| `button` Disconnect phone | Disconnects the phone that plays |
| `binary_sensor` Setup problem | On when the setup needs a fix; the `problems` attribute lists them |
| `sensor` Setup problem details | The first problem, or `none`; the web UI shows the fix |
| `button` Check setup again | Runs the setup checks now |
| `button` Restore output volumes | Sets every output to its default volume |
| `text` Bluetooth name | Name shown on phones |
| `switch` Two phones at once, Reconnect last phone at start, Resume phone after network playback, Restore output volumes after a long pause | Settings |
| `number` Maximum volume, Pairing window, Output buffer | Settings |

Settings that need a restart (adapter, port, MQTT, DLNA, sound outputs) and the linked
devices rules stay in the web UI. The web UI's JSON API is for the web UI only: it refuses
Home Assistant, scripts and other web sites. Use these entities instead.

Notify when the speaker needs attention:

```yaml
automation:
  - alias: Speaker needs setup
    triggers:
      - trigger: state
        entity_id: binary_sensor.bluetooth_speaker_setup_problem
        to: "on"
        for: "00:02:00"
    actions:
      - action: persistent_notification.create
        data:
          title: Bluetooth speaker
          message: "{{ states('sensor.bluetooth_speaker_setup_problem_details') }}. Open the speaker's web UI for the fix."
```

## Examples

Announcement on the speaker, then the music continues:

```yaml
action: tts.speak
target:
  entity_id: tts.google_translate_en_com
data:
  media_player_entity_id: media_player.bluetooth_speaker
  message: The washing machine is done.
```

Play on the living-room TV in the evening, on the jack during the day:

```yaml
triggers:
  - trigger: time
    at: "19:00:00"
actions:
  - action: switch.turn_on
    target:
      entity_id: switch.bluetooth_speaker_output_hdmi_tv
  - action: switch.turn_off
    target:
      entity_id: switch.bluetooth_speaker_output_audio_jack
```

## Linked devices (TV and receiver)

With [bluetooth-to-hdmi-cec](https://github.com/rosenkolev/bluetooth-to-hdmi-cec) on the
same MQTT broker, the web UI shows an **HDMI-CEC** card with one row per HDMI port the
gateway reports, and one switch each. Switched on:

- **When a phone connects or plays:** the receiver turns on and switches to this board, with
  the sound from this board and the TV off. Without a receiver, the TV turns on and switches
  to this board. The speaker finds which HDMI port it plays on by itself (the HDMI address in
  the EDID of its output's port is the gateway's address on that port).
- **Receiver input:** only when no output of the speaker plays on that HDMI port (an analog
  or optical cable into the receiver), since HDMI-CEC cannot find those inputs.
- **When the phone disconnects, or after 30 minutes of silence:** everything goes back as it
  was (the gateway's session). "Back" restores only what is still as the speaker left it: an
  input someone switched by hand stays.
- **Keys:** play, pause, next and previous on the TV remote control the phone; TV volume keys
  change the speaker volume when the gateway acts as the sound system.

The settings are kept in `links` in `config.json` (`auto`, `audio_input`); rules written there by hand still work. On a host where both apps run, the speaker
pairs phones; bluetooth-to-hdmi-cec notices it and steps back by itself. Keep the speaker's
`pairing_agent` at `default`.

The speaker announces itself at `peerlink/bt2speaker_<id>` and publishes `playback`
(`idle`, `playing`, `paused`) in its state and as events on
`bluetooth-to-speaker/bt2speaker_<id>/event`.

## Home Assistant add-on

On Home Assistant OS, add this repository in **Settings > Add-ons > Add-on store > ⋮ >
Repositories**: `https://github.com/rosenkolev/bluetooth-to-speaker`. The web UI opens from
the sidebar (**Speaker**).
