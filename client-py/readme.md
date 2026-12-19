# Doorbell client (Python)

The PC client shows door rings and controls the door buzzer. It replaces the Qt client in [../client-qt](../client-qt). Have a look at [../readme.md](../readme.md) for an overview of the entire project.

It sits in the system tray. The tray icon imitates the LEDs of the device:

| Icon                     | Meaning                                                          |
| ------------------------ | ---------------------------------------------------------------- |
| crossed-out grey bell    | not connected to the device                                      |
| grey bell                | connected                                                        |
| yellow bell              | a ring is active and not acknowledged yet                        |
| orange dot top left      | auto-buzz by a rule of the doorbell server is active             |
| green dot top right      | device auto-buzz is on                                           |
| white dot bottom left    | a ring is not acknowledged yet, like the white LED of the device |
| small grey x in the bell | silent mode is on                                                |

On a ring, a popup appears top right with "Open door" (only if the device did not open the door itself) and "Dismiss", and an alarm sound plays. The white dot stays until the ring is acknowledged: with "Dismiss" in the popup, with "Acknowledge Ring" in the tray menu (greyed out if there is no unacknowledged ring), or on the device or by another controller. Acknowledging here also turns off the LED on the device.

In silent mode (checkbox "Silent Mode" in the tray menu, kept after a restart) there is no popup and no sound, only the white dot. Switching to silent mode closes an open popup; switching back does not show a popup for rings that happened in silent mode. The device still rings the external bell. The client cannot ask the device whether a ring is active: a ring or an acknowledgement while the client was disconnected is not reflected by the dot.

The tray menu also offers the device auto-buzz toggle and the window "Config & Diagnostics" (connection, doorbell server online/offline with a link to its web UI, auto-buzz states, device start time, ring/buzz log, raw data, client settings). The doorbell server is looked for at the primary MQTT broker address, port 3001 (`/serviceState`). Everything else is configured in the web UI of the doorbell server.

## Installation

Needs Python 3.10 or newer. The only dependencies are `PySide6-Essentials` and `paho-mqtt`, installed in a virtual environment:

```
cd client-py
python3 -m venv .venv
.venv/bin/pip install -e .
```

On Ubuntu without the package `python3-venv`, create the environment without pip and use the pip of the system:

```
python3 -m venv --without-pip .venv
python3 -m pip --python .venv/bin/python install -e .
```

On Windows:

```
cd client-py
py -m venv .venv
.venv\Scripts\pip install -e .
```

### Linux: Wayland

Under Wayland, an application can neither place its windows nor keep them on top. Therefore the client runs via XWayland (`QT_QPA_PLATFORM=xcb`) if the library `libxcb-cursor0` is installed (`sudo apt install libxcb-cursor0`). Disabling Wayland is not needed anymore.

## Start

```
.venv/bin/doorbell-client            # or: .venv/bin/python -m doorbell_client
.venv/bin/doorbell-client --debug    # verbose logging, e.g. ignored responses
```

[run-doorbell-client.sh](run-doorbell-client.sh) (Linux) and [run-doorbell-client.bat](run-doorbell-client.bat) (Windows) start the client in the background, without a console.

The client logs to `doorbell-client.log` in the working directory (`client-py/` when started via the scripts above; rotated at 1 MB, two backups).

The tray icon is essential (it shows the auto-buzz states). At login, the client may start before the system tray: it waits up to 60 s for it, otherwise it logs an error and exits.

### Autostart

Linux (GNOME): create `~/.config/autostart/doorbell-client.desktop`:

```
[Desktop Entry]
Type=Application
Exec=/home/<user>/code/doorbell/client-py/run-doorbell-client.sh
Name=doorbell-client
X-GNOME-Autostart-enabled=true
```

Windows: put a shortcut to `run-doorbell-client.bat` into the autostart folder (`Win+R`, `shell:startup`).

## Configuration

The settings are made in the window "Config & Diagnostics" and stored in `config.json` in the user config directory (`~/.config/doorbell-client/` or `%LOCALAPPDATA%\doorbell-client\`), or in the file given with `--config`.

| Key                  | Meaning                                                                                                                                                     |
| -------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `brokerAddr`         | MQTT broker tried first, normally Mosquitto on the Raspberry Pi.                                                                                            |
| `brokerAddrFallback` | MQTT broker tried if the first fails, normally the broker on the device. Empty: none.                                                                       |
| `wlanPattern`        | Regular expression for the WiFi SSID; the client only connects in matching WiFis. `.*` (default) or empty: no WiFi check, e.g. for a PC with Ethernet only. |
| `mqttClientID`       | MQTT client ID, unique per client.                                                                                                                          |
| `silentMode`         | `true`: silent mode, set in the tray menu.                                                                                                                  |

A broker "fails" if it is not reachable or if the device does not answer `ping` there within 5 s; then the other one is tried. After losing a working connection, the client starts again with the first broker. The client never asks the device to reboot, that is left to the doorbell server.

The SSID is determined with `iwgetid` or, if not installed, `nmcli` on Linux and `netsh` on Windows. On Windows 11 (24H2 and newer), `netsh` may only show the SSID if location access is allowed for desktop apps; otherwise use the pattern `.*`.

## Protocol notes

See [../doc/mqtt-contract.md](../doc/mqtt-contract.md). All controllers share the `response` topic, and the device does not tell which command a response belongs to. The client therefore knows which responses can belong to the command it waits for (e.g. only a timestamp for `getStartTime`) and ignores all others: they are answers to the doorbell server. Known limitation: if the server requests `getActionLog` while the client receives `getRawData`, the device switches to the action log, which the client cannot detect.

The rule auto-buzz state is requested with `getRuleAutoBuzz`; the doorbell server answers with `ruleAutoBuzzOn`/`ruleAutoBuzzOff` on the `cmd` topic. Without a running server, the state stays "unknown"; it is reset to "unknown" when the server goes offline and requested again when the server is back online.

## Tests

```
.venv/bin/python -m unittest
```
