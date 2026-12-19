"""Tray icon and menu; wires the connection to the ring popup and the main window."""

from __future__ import annotations

from dataclasses import replace

from PySide6.QtCore import QObject
from PySide6.QtGui import QAction
from PySide6.QtWidgets import QApplication, QMenu, QSystemTrayIcon

from .config import ConfigStore
from .connection import DeviceConnection
from .icons import tray_icon
from .main_window import MainWindow
from .protocol import Command
from .ring_popup import RingPopup
from .server_status import ServerStatus


def _on_off(value: bool | None) -> str:
    return "unknown" if value is None else ("on" if value else "off")


class TrayApp(QObject):
    def __init__(self, app: QApplication, conn: DeviceConnection, cfg_store: ConfigStore) -> None:
        super().__init__()
        self.conn = conn
        self.cfg_store = cfg_store
        self.popup = RingPopup(conn)
        # Infos of the rings not acknowledged yet: the white LED of the device is on. Shown as a white dot in the
        # tray icon, in silent mode and normal mode. Cleared by an ackRing from the device or an acknowledge here.
        self._unacked_rings: list[str] = []
        # The doorbell server is only looked for at the primary broker address.
        self.server = ServerStatus(cfg_store.config.brokerAddr, self)
        self.window = MainWindow(conn, cfg_store, self.server)
        # The rule auto-buzz state comes from the server: unknown while it is offline.
        self.server.changed.connect(lambda: conn.set_server_online(self.server.online))
        self.server.start()

        self.menu = QMenu()
        self.ack_action = QAction("Acknowledge Ring", self.menu)
        self.ack_action.triggered.connect(self._acknowledge)
        self.menu.addAction(self.ack_action)
        self.menu.addSeparator()
        self.silent_action = QAction("Silent Mode", self.menu, checkable=True)
        self.silent_action.setChecked(cfg_store.config.silentMode)
        self.silent_action.toggled.connect(self._on_silent_toggled)
        self.menu.addAction(self.silent_action)
        self.auto_buzz_action = QAction("Auto Buzzer", self.menu, checkable=True)
        self.auto_buzz_action.triggered.connect(self._on_auto_buzz_triggered)
        self.menu.addAction(self.auto_buzz_action)
        diag_action = QAction("Config && Diagnostics", self.menu)
        diag_action.triggered.connect(self.window.show_and_refresh)
        self.menu.addAction(diag_action)
        self.menu.addSeparator()
        quit_action = QAction("Quit", self.menu)
        quit_action.triggered.connect(app.quit)
        self.menu.addAction(quit_action)

        self.tray = QSystemTrayIcon()
        self.tray.setContextMenu(self.menu)

        conn.stateChanged.connect(self.update)
        conn.deviceAutoBuzzChanged.connect(lambda _: self.update())
        conn.ruleAutoBuzzChanged.connect(lambda _: self.update())
        conn.ringReceived.connect(self._on_ring)
        conn.ringAcked.connect(self._on_ring_acked)
        self.popup.closed.connect(self.update)
        self.popup.dismissed.connect(self._on_ring_acked)

        self.update()
        self.tray.show()

    @property
    def silent(self) -> bool:
        return self.cfg_store.config.silentMode

    def update(self) -> None:
        conn = self.conn
        connected = conn.is_device_connected
        self.tray.setIcon(
            tray_icon(
                connected,
                self.popup.ring_active,
                bool(conn.device_auto_buzz),
                bool(conn.rule_auto_buzz),
                self.silent,
                bool(self._unacked_rings),
            )
        )
        if self.popup.ring_active:
            lines = ["Doorbell ring"]
        elif self._unacked_rings:
            count = len(self._unacked_rings)
            lines = [
                "Doorbell ring not acknowledged" if count == 1 else f"{count} doorbell rings not acknowledged",
                self._unacked_rings[-1],
            ]
        elif connected:
            lines = [
                f"Device auto-buzz: {_on_off(conn.device_auto_buzz)}",
                f"Rule auto-buzz: {_on_off(conn.rule_auto_buzz)}",
            ]
        else:
            lines = [conn.state_text(), conn.details]
        if self.silent:
            lines.append("Silent mode")
        self.tray.setToolTip("\n".join(line for line in lines if line))

        self.auto_buzz_action.setChecked(bool(conn.device_auto_buzz))
        self.auto_buzz_action.setEnabled(conn.device_auto_buzz is not None)
        self.ack_action.setEnabled(bool(self._unacked_rings))

    def _on_auto_buzz_triggered(self, checked: bool) -> None:
        # Keep the old state until the device confirms the change on the doorRing topic.
        self.auto_buzz_action.setChecked(not checked)
        self.conn.set_device_auto_buzz(checked)

    def _on_ring(self, test_ring: bool, info: str) -> None:
        # "ring auto buzz, <ts>": the device opened the door itself.
        auto_buzz = info.startswith("auto buzz") or bool(self.conn.device_auto_buzz)
        label = "Test ring" if test_ring else "Ring"
        self._unacked_rings.append(f"{label} ({info})" if info else label)
        if not self.silent:
            self.popup.add_ring(test_ring, info, auto_buzz)
        self.update()

    def _on_ring_acked(self) -> None:
        """The ring was acknowledged: on the device, by another controller, or here."""
        self._unacked_rings.clear()
        self.popup.hide_popup()
        self.update()

    def _acknowledge(self) -> None:
        # Like "Dismiss" in the popup: cleared here at once, the device confirms with ackRing and turns off its LED.
        self.conn.send(Command.ACK_RING)
        self._on_ring_acked()

    def _on_silent_toggled(self, silent: bool) -> None:
        self.cfg_store.set_config(replace(self.cfg_store.config, silentMode=silent))
        if silent:
            # An open popup (and its sound) goes away, the unacknowledged ring stays as the white dot.
            self.popup.hide_popup()
        self.update()
