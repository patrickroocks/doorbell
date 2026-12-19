"""Connection to the doorbell device via the MQTT broker.

paho-mqtt runs its network loop in its own thread; its callbacks only emit Qt signals, which are
delivered to the GUI thread. All state lives in the GUI thread.

MQTT protocol contract (topics, messages, examples): see doc/mqtt-contract.md - keep in sync.
"""

from __future__ import annotations

import logging
import re
import threading
import time
from datetime import datetime
from enum import Enum

import paho.mqtt.client as mqtt
from PySide6.QtCore import QObject, QTimer, Signal

from .commands import Callback, CommandQueue, CommandResult, ResultKind
from .config import Config
from .protocol import Command, Response, RingKind, Topic, parse_ring_message, parse_rule_auto_buzz
from .wifi import get_wlan_ssid, wifi_check_needed

log = logging.getLogger(__name__)

MQTT_PORT = 1883
MAIN_LOOP_CYCLE_MS = 200
RECONNECT_DELAY_S = 5.0
ACTIVITY_REFRESH_S = 20.0
# A main loop gap larger than this means the system was suspended: the device state is not known anymore.
MAIN_LOOP_GAP_S = 1.0

DATE_FORMAT = "%Y-%m-%d %H:%M:%S"


class ConnState(Enum):
    DISCONNECTED = "disconnected"
    MQTT_CONNECTED = "mqttConnected"
    DEVICE_CONNECTED = "deviceConnected"


def _fmt(ts: float) -> str:
    return datetime.fromtimestamp(ts).strftime(DATE_FORMAT)


class DeviceConnection(QObject):
    # Connection state or details changed.
    stateChanged = Signal()
    # Device auto-buzz: True/False, None = unknown.
    deviceAutoBuzzChanged = Signal(object)
    # Rule auto-buzz (reported by the doorbell server): True/False, None = unknown.
    ruleAutoBuzzChanged = Signal(object)
    # A ring (or test ring) was received: (isTestRing, additional info).
    ringReceived = Signal(bool, str)
    # The active ring was acknowledged (on the device or by any controller).
    ringAcked = Signal()

    # Bridge from the paho thread into the GUI thread, tagged with the client generation.
    _mqttConnected = Signal(int, bool, str)
    _mqttDisconnected = Signal(int, str)
    _mqttMessage = Signal(int, str, str)
    # Result of the WiFi check (runs in its own thread): (generation, SSID).
    _wifiChecked = Signal(int, str)

    def __init__(self, config: Config, parent: QObject | None = None) -> None:
        super().__init__(parent)
        self.config = config
        self.state = ConnState.DISCONNECTED
        self.details = ""
        self.device_auto_buzz: bool | None = None
        self.rule_auto_buzz: bool | None = None

        now = time.time()
        self.ts_last_conn_state_change = now
        self._ts_last_activity = now
        self._ts_last_run = now

        self._client: mqtt.Client | None = None
        self._generation = 0
        # Index into config.broker_addrs(): the primary broker first, then the fallback.
        self._broker_index = 0
        # True if the last _mqtt_connect() really tried to reach a broker (WiFi check passed).
        self._connect_attempted = False
        self._queue = CommandQueue(self._publish, self._can_send, self._on_command_result)
        # Doorbell server online (None: not checked yet), see set_server_online().
        self._server_online: bool | None = None

        self._mqttConnected.connect(self._on_mqtt_connected)
        self._mqttDisconnected.connect(self._on_mqtt_disconnected)
        self._mqttMessage.connect(self._on_mqtt_message)
        self._wifiChecked.connect(self._on_wifi_checked)

        self._timer = QTimer(self)
        self._timer.setInterval(MAIN_LOOP_CYCLE_MS)
        self._timer.timeout.connect(self._run_main_loop)

    # ---------------------------------------------------------------- public interface

    def start(self) -> None:
        self._mqtt_connect()
        self._timer.start()

    def stop(self) -> None:
        self._timer.stop()
        self._stop_client()

    def send(self, command: Command, callback: Callback | None = None) -> None:
        self._queue.send(command, callback)

    def set_device_auto_buzz(self, on: bool) -> None:
        # The device confirms a change with autoBuzzOn/Off on the doorRing topic.
        self.send(Command.AUTO_BUZZ_ON if on else Command.AUTO_BUZZ_OFF)

    def reconnect(self) -> None:
        """Reconnects, starting again with the primary broker."""
        self._broker_index = 0
        self._stop_client()
        self._mqtt_connect()

    def apply_config(self, config: Config) -> None:
        reconnect = config.connection_settings() != self.config.connection_settings()
        self.config = config
        if reconnect:
            self.reconnect()

    def set_server_online(self, online: bool | None) -> None:
        """Called with the state of the doorbell server (None: not checked yet).

        The rule auto-buzz state comes from the server: unknown while it is offline, requested again
        when it is back.
        """
        was_online, self._server_online = self._server_online, online
        if online is False:
            self._set_rule_auto_buzz(None)
        elif online and not was_online and self.is_device_connected:
            self.send(Command.GET_RULE_AUTO_BUZZ)

    @property
    def broker_addr(self) -> str:
        addrs = self.config.broker_addrs()
        return addrs[self._broker_index % len(addrs)] if addrs else ""

    def broker_text(self) -> str:
        addrs = self.config.broker_addrs()
        if not addrs:
            return "(no broker configured)"
        role = "primary" if self._broker_index % len(addrs) == 0 else "fallback"
        return f"{self.broker_addr} ({role})" if len(addrs) > 1 else self.broker_addr

    @property
    def is_device_connected(self) -> bool:
        return self.state == ConnState.DEVICE_CONNECTED

    def state_text(self) -> str:
        prefix = "Connected to" if self.is_device_connected else "Disconnected from"
        return f"{prefix} device since {_fmt(self.ts_last_conn_state_change)}"

    # ---------------------------------------------------------------- main loop

    def _run_main_loop(self) -> None:
        now = time.time()
        self._handle_connection(now)
        self._queue.tick(now)
        self._ts_last_run = now

    def _handle_connection(self, now: float) -> None:
        inactive = now - self._ts_last_activity
        if self.state == ConnState.DISCONNECTED:
            if inactive > RECONNECT_DELAY_S:
                if self._connect_attempted:
                    # The broker was not reachable: try the next one.
                    self._switch_to_next_broker()
                self._stop_client()
                self._mqtt_connect()
        elif self.state == ConnState.MQTT_CONNECTED:
            if inactive > RECONNECT_DELAY_S:
                # The device did not answer via this broker (it may be connected to the other one).
                self._switch_to_next_broker()
                self._stop_client()
                self._mqtt_connect()
        elif inactive > ACTIVITY_REFRESH_S:
            self._ts_last_activity = now
            self.send(Command.PING)

        if self.is_device_connected and now - self._ts_last_run > MAIN_LOOP_GAP_S:
            log.info("Main loop gap of %.1fs (suspend?), refreshing auto-buzz states", now - self._ts_last_run)
            self._request_auto_buzz_states()

    def _switch_to_next_broker(self) -> None:
        addrs = self.config.broker_addrs()
        if len(addrs) > 1:
            self._broker_index = (self._broker_index + 1) % len(addrs)
            log.info("Switching to broker %s", self.broker_text())

    def _request_auto_buzz_states(self) -> None:
        self.send(Command.GET_AUTO_BUZZ)
        # Answered by the doorbell server with ruleAutoBuzzOn/Off on the cmd topic. Without a
        # running server there is no answer and the state stays unknown.
        self.send(Command.GET_RULE_AUTO_BUZZ)

    # ---------------------------------------------------------------- state

    def _set_state(self, state: ConnState, details: str) -> None:
        was_device_connected = self.is_device_connected
        self.state = state
        self.details = details
        if was_device_connected != self.is_device_connected:
            self.ts_last_conn_state_change = time.time()
            if not self.is_device_connected:
                self._set_device_auto_buzz(None)
                self._set_rule_auto_buzz(None)
        log.info("Connection state: %s (%s)", state.value, details)
        self.stateChanged.emit()

    def _set_device_auto_buzz(self, value: bool | None) -> None:
        if value != self.device_auto_buzz:
            self.device_auto_buzz = value
            self.deviceAutoBuzzChanged.emit(value)

    def _set_rule_auto_buzz(self, value: bool | None) -> None:
        if value != self.rule_auto_buzz:
            self.rule_auto_buzz = value
            self.ruleAutoBuzzChanged.emit(value)

    def _check_wifi(self, ssid: str) -> bool:
        last_check = f", last check at {_fmt(time.time())}"
        if not ssid:
            self._set_state(ConnState.DISCONNECTED, "No WiFi connection found" + last_check)
            return False
        try:
            matches = re.fullmatch(self.config.wlanPattern, ssid) is not None
        except re.error as e:
            self._set_state(ConnState.DISCONNECTED, f'Invalid WiFi pattern "{self.config.wlanPattern}": {e}')
            return False
        if not matches:
            self._set_state(
                ConnState.DISCONNECTED,
                f'WiFi SSID "{ssid}" does not match pattern "{self.config.wlanPattern}"' + last_check,
            )
            return False
        return True

    # ---------------------------------------------------------------- MQTT client

    def _mqtt_connect(self) -> None:
        self._ts_last_activity = time.time()
        self._connect_attempted = False
        if not self.broker_addr:
            self._set_state(ConnState.DISCONNECTED, "No MQTT broker configured")
            return
        self._set_state(ConnState.DISCONNECTED, f"Connecting to MQTT broker {self.broker_text()}...")
        if not wifi_check_needed(self.config.wlanPattern):
            self._connect_broker()
            return

        # Determining the SSID starts a subprocess: don't block the GUI thread. A late result (after a
        # reconnect or stop) is ignored by its generation.
        self._generation += 1
        gen = self._generation
        threading.Thread(target=lambda: self._wifiChecked.emit(gen, get_wlan_ssid()), daemon=True).start()

    def _on_wifi_checked(self, gen: int, ssid: str) -> None:
        if gen != self._generation:
            return
        if self._check_wifi(ssid):
            self._connect_broker()

    def _connect_broker(self) -> None:
        # The broker gets the full RECONNECT_DELAY_S, also after a slow WiFi check.
        self._ts_last_activity = time.time()
        self._connect_attempted = True

        self._generation += 1
        gen = self._generation
        client = mqtt.Client(mqtt.CallbackAPIVersion.VERSION2, client_id=self.config.mqttClientID)
        client.connect_timeout = RECONNECT_DELAY_S

        def on_connect(c, userdata, flags, reason_code, properties):
            if not reason_code.is_failure:
                c.subscribe([(Topic.RING, 0), (Topic.RESPONSE, 0), (Topic.COMMAND, 0)])
            self._mqttConnected.emit(gen, not reason_code.is_failure, str(reason_code))

        def on_connect_fail(c, userdata):
            self._mqttDisconnected.emit(gen, "connect failed")

        def on_disconnect(c, userdata, flags, reason_code, properties):
            self._mqttDisconnected.emit(gen, str(reason_code))

        def on_message(c, userdata, msg):
            self._mqttMessage.emit(gen, msg.topic, msg.payload.decode("utf-8", errors="replace"))

        client.on_connect = on_connect
        client.on_connect_fail = on_connect_fail
        client.on_disconnect = on_disconnect
        client.on_message = on_message

        self._client = client
        try:
            client.connect_async(self.broker_addr, MQTT_PORT)
            client.loop_start()
        except (OSError, ValueError) as e:
            self._client = None
            self._set_state(ConnState.DISCONNECTED, f"Cannot connect to broker {self.broker_text()}: {e}")

    def _stop_client(self) -> None:
        """Stops the current client. Its late callbacks are ignored by their generation."""
        client, self._client = self._client, None
        self._generation += 1
        self._queue.abort_pending()
        if client is None:
            return

        def stop() -> None:
            client.disconnect()
            client.loop_stop()

        # loop_stop() joins the network thread, which may hang in a connect: don't block the GUI.
        threading.Thread(target=stop, daemon=True).start()

    def _on_mqtt_connected(self, gen: int, success: bool, reason: str) -> None:
        if gen != self._generation:
            return
        if not success:
            self._on_mqtt_disconnected(gen, reason)
            return
        self._set_state(ConnState.MQTT_CONNECTED, f"Connected to MQTT broker {self.broker_text()}, waiting for the device")
        self._ts_last_activity = time.time()
        self.send(Command.PING)

    def _on_mqtt_disconnected(self, gen: int, reason: str) -> None:
        if gen != self._generation:
            return
        log.info("MQTT disconnected: %s", reason)
        if self.is_device_connected:
            # A working connection was lost: start again with the primary broker.
            self._broker_index = 0
            self._connect_attempted = False
        self._stop_client()
        self._set_state(ConnState.DISCONNECTED, f"No connection to broker {self.broker_text()}")

    def _on_mqtt_message(self, gen: int, topic: str, payload: str) -> None:
        if gen != self._generation:
            return
        now = time.time()
        if topic == Topic.RING:
            self._ts_last_activity = now
            self._handle_ring_message(payload)
        elif topic == Topic.RESPONSE:
            # Any response proves that the device is alive, even an answer to another controller.
            self._ts_last_activity = now
            self._queue.handle_response(payload, now)
        elif topic == Topic.COMMAND:
            # Commands of all controllers (including ours). Not device activity.
            rule_state = parse_rule_auto_buzz(payload)
            if rule_state is not None and self.is_device_connected:
                self._set_rule_auto_buzz(rule_state)

    def _handle_ring_message(self, payload: str) -> None:
        msg = parse_ring_message(payload)
        if msg is None:
            log.warning("Unknown message on ring topic: %r", payload)
        elif msg.kind in (RingKind.RING, RingKind.TEST_RING):
            self.ringReceived.emit(msg.kind == RingKind.TEST_RING, msg.info)
        elif msg.kind == RingKind.ACK_RING:
            self.ringAcked.emit()
        elif msg.kind in (RingKind.AUTO_BUZZ_ON, RingKind.AUTO_BUZZ_OFF):
            if self.is_device_connected:
                self._set_device_auto_buzz(msg.kind == RingKind.AUTO_BUZZ_ON)
        # deviceBuzz: the physical button opened the door, nothing to show.

    # ---------------------------------------------------------------- commands

    def _can_send(self, command: Command) -> bool:
        # The device connection is required, only ping needs just the MQTT connection (it establishes the device connection).
        return self.is_device_connected or (self.state == ConnState.MQTT_CONNECTED and command == Command.PING)

    def _publish(self, command: Command) -> None:
        if self._client is not None:
            self._client.publish(Topic.COMMAND, command.value)

    def _on_command_result(self, result: CommandResult) -> None:
        if result.kind == ResultKind.OK:
            if result.command == Command.PING and not self.is_device_connected:
                self._set_state(ConnState.DEVICE_CONNECTED, "")
                self._request_auto_buzz_states()
            elif result.command == Command.GET_AUTO_BUZZ:
                self._set_device_auto_buzz(result.text == Response.AUTO_BUZZ_ON)
        elif result.kind == ResultKind.TIMEOUT:
            details = f"Connected to MQTT broker {self.broker_text()}, device not responding, last try at {_fmt(time.time())}"
            if self.is_device_connected:
                # After a command timeout, reconnect entirely.
                log.info("Command %s timed out, reconnecting", result.command.value)
                self.reconnect()
            else:
                self._set_state(self.state, details)
