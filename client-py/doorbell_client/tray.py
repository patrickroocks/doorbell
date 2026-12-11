"""Tray icon and menu; wires the connection to the ring popup and the main window."""

from __future__ import annotations

from PySide6.QtCore import QObject
from PySide6.QtGui import QAction
from PySide6.QtWidgets import QApplication, QMenu, QSystemTrayIcon

from .config import ConfigStore
from .connection import DeviceConnection
from .icons import tray_icon
from .main_window import MainWindow
from .ring_popup import RingPopup
from .server_status import ServerStatus


def _on_off(value: bool | None) -> str:
    return "unknown" if value is None else ("on" if value else "off")


class TrayApp(QObject):
    def __init__(self, app: QApplication, conn: DeviceConnection, cfg_store: ConfigStore) -> None:
        super().__init__()
        self.conn = conn
        self.popup = RingPopup(conn)
        # The doorbell server is only looked for at the primary broker address.
        self.server = ServerStatus(cfg_store.config.brokerAddr, self)
        self.window = MainWindow(conn, cfg_store, self.server)
        # The rule auto-buzz state comes from the server: unknown while it is offline.
        self.server.changed.connect(lambda: conn.set_server_online(self.server.online))
        self.server.start()

        self.menu = QMenu()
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
        conn.ringAcked.connect(self.popup.hide_popup)
        self.popup.closed.connect(self.update)

        self.update()
        self.tray.show()

    def update(self) -> None:
        conn = self.conn
        connected = conn.is_device_connected
        self.tray.setIcon(
            tray_icon(connected, self.popup.ring_active, bool(conn.device_auto_buzz), bool(conn.rule_auto_buzz))
        )
        if self.popup.ring_active:
            lines = ["Doorbell ring"]
        elif connected:
            lines = [
                f"Device auto-buzz: {_on_off(conn.device_auto_buzz)}",
                f"Rule auto-buzz: {_on_off(conn.rule_auto_buzz)}",
            ]
        else:
            lines = [conn.state_text(), conn.details]
        self.tray.setToolTip("\n".join(line for line in lines if line))

        self.auto_buzz_action.setChecked(bool(conn.device_auto_buzz))
        self.auto_buzz_action.setEnabled(conn.device_auto_buzz is not None)

    def _on_auto_buzz_triggered(self, checked: bool) -> None:
        # Keep the old state until the device confirms the change on the doorRing topic.
        self.auto_buzz_action.setChecked(not checked)
        self.conn.set_device_auto_buzz(checked)

    def _on_ring(self, test_ring: bool, info: str) -> None:
        # "ring auto buzz, <ts>": the device opened the door itself.
        auto_buzz = info.startswith("auto buzz") or bool(self.conn.device_auto_buzz)
        self.popup.add_ring(test_ring, info, auto_buzz)
        self.update()
