"""Window "Config & Diagnostics": connection state, auto-buzz states, client settings, device logs."""

from __future__ import annotations

from dataclasses import replace

from PySide6.QtCore import Qt
from PySide6.QtGui import QIcon, QPixmap
from PySide6.QtWidgets import (
    QFormLayout,
    QFrame,
    QGridLayout,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QListWidget,
    QMessageBox,
    QPlainTextEdit,
    QPushButton,
    QStackedWidget,
    QVBoxLayout,
    QWidget,
)

from . import __version__
from .commands import CommandResult
from .config import Config, ConfigStore
from .connection import ConnState, DeviceConnection
from .icons import resource
from .protocol import Command
from .server_status import ServerStatus
from .style import set_tone


# Same width for the label column of all cards, so that the status chips are aligned.
LABEL_COLUMN_WIDTH = 120


def _card(title: str | None = None) -> tuple[QFrame, QVBoxLayout]:
    card = QFrame(objectName="Card")
    layout = QVBoxLayout(card)
    layout.setContentsMargins(16, 14, 16, 14)
    layout.setSpacing(10)
    if title:
        layout.addWidget(QLabel(title, objectName="CardTitle"))
    return card, layout


def _page(title: str) -> tuple[QWidget, QVBoxLayout]:
    page = QWidget(objectName="Page")
    layout = QVBoxLayout(page)
    layout.setContentsMargins(24, 20, 24, 20)
    layout.setSpacing(14)
    layout.addWidget(QLabel(title, objectName="PageTitle"))
    return page, layout


def _chip() -> QLabel:
    chip = QLabel()
    chip.setAlignment(Qt.AlignmentFlag.AlignCenter)
    chip.setFixedHeight(22)
    chip.setMinimumWidth(84)
    return chip


class MainWindow(QWidget):
    PAGES = ("Status", "Settings", "Ring/Buzz log", "Raw data", "About")

    def __init__(self, conn: DeviceConnection, cfg_store: ConfigStore, server: ServerStatus) -> None:
        super().__init__()
        self.conn = conn
        self.cfg_store = cfg_store
        self.server = server
        self.setWindowTitle("Doorbell – Config & Diagnostics")
        self.setWindowIcon(QIcon(resource("bellimage-grey.png")))
        self.resize(820, 560)

        self._sidebar = QListWidget(objectName="Sidebar")
        self._sidebar.addItems(self.PAGES)
        self._sidebar.setFixedWidth(170)
        self._stack = QStackedWidget(objectName="Content")
        self._stack.addWidget(self._build_status_page())
        self._stack.addWidget(self._build_settings_page())
        self._log_text, log_page = self._build_text_page("Ring/Buzz log", "Device action log", self._refresh_action_log)
        self._stack.addWidget(log_page)
        self._raw_text, raw_page = self._build_text_page("Raw data", "Raw samples of the bell input", self._refresh_raw_data)
        self._stack.addWidget(raw_page)
        self._stack.addWidget(self._build_about_page())

        root = QHBoxLayout(self)
        root.setContentsMargins(0, 0, 0, 0)
        root.setSpacing(0)
        root.addWidget(self._sidebar)
        root.addWidget(self._stack, 1)

        self._sidebar.currentRowChanged.connect(self._on_page_changed)
        conn.stateChanged.connect(self._update_state)
        conn.deviceAutoBuzzChanged.connect(lambda _: self._update_state())
        conn.ruleAutoBuzzChanged.connect(lambda _: self._update_state())
        server.changed.connect(self._update_server_state)
        self._sidebar.setCurrentRow(0)
        self._update_state()
        self._update_server_state()

    # ---------------------------------------------------------------- pages

    def _build_status_page(self) -> QWidget:
        page, layout = _page("Status")

        card, c = _card("Connection")
        grid = QGridLayout()
        grid.setHorizontalSpacing(12)
        grid.setVerticalSpacing(10)
        grid.setColumnMinimumWidth(0, LABEL_COLUMN_WIDTH)
        grid.addWidget(QLabel("Device"), 0, 0)
        self._conn_chip = _chip()
        grid.addWidget(self._conn_chip, 0, 1)
        self._conn_text = QLabel()
        grid.addWidget(self._conn_text, 0, 2)
        reconnect = QPushButton("Reconnect now")
        reconnect.clicked.connect(self.conn.reconnect)
        grid.addWidget(reconnect, 0, 3)
        self._conn_details = QLabel(objectName="Muted")
        self._conn_details.setWordWrap(True)
        grid.addWidget(self._conn_details, 1, 2, 1, 2)
        grid.addWidget(QLabel("Doorbell server"), 2, 0)
        self._server_chip = _chip()
        grid.addWidget(self._server_chip, 2, 1)
        self._server_link = QLabel()
        self._server_link.setOpenExternalLinks(True)
        self._server_link.setTextInteractionFlags(Qt.TextInteractionFlag.TextBrowserInteraction)
        grid.addWidget(self._server_link, 2, 2, 1, 2)
        grid.setColumnStretch(2, 1)
        c.addLayout(grid)
        layout.addWidget(card)

        card, c = _card("Auto-buzz")
        grid = QGridLayout()
        grid.setHorizontalSpacing(12)
        grid.setVerticalSpacing(10)
        grid.setColumnMinimumWidth(0, LABEL_COLUMN_WIDTH)
        grid.addWidget(QLabel("Device"), 0, 0)
        self._device_chip = _chip()
        grid.addWidget(self._device_chip, 0, 1)
        self._toggle_auto_buzz = QPushButton()
        self._toggle_auto_buzz.clicked.connect(self._on_toggle_auto_buzz)
        grid.addWidget(self._toggle_auto_buzz, 0, 3)
        grid.addWidget(QLabel("Rule"), 1, 0)
        self._rule_chip = _chip()
        grid.addWidget(self._rule_chip, 1, 1)
        grid.setColumnStretch(2, 1)
        c.addLayout(grid)
        layout.addWidget(card)

        card, c = _card("Device")
        form = QFormLayout()
        self._start_time = QLabel("–")
        self._start_time.setTextInteractionFlags(Qt.TextInteractionFlag.TextSelectableByMouse)
        form.addRow("Started at", self._start_time)
        c.addLayout(form)
        row = QHBoxLayout()
        test_ring = QPushButton("Test ring")
        test_ring.clicked.connect(lambda: self.conn.send(Command.TEST_RING))
        test_buzz = QPushButton("Test buzzer…")
        test_buzz.clicked.connect(self._on_test_buzz)
        refresh = QPushButton("Refresh")
        refresh.clicked.connect(self._refresh_start_time)
        row.addWidget(test_ring)
        row.addWidget(test_buzz)
        row.addStretch(1)
        row.addWidget(refresh)
        c.addLayout(row)
        layout.addWidget(card)

        layout.addStretch(1)
        return page

    def _build_settings_page(self) -> QWidget:
        page, layout = _page("Settings")
        card, c = _card()
        form = QFormLayout()
        form.setVerticalSpacing(10)
        form.setHorizontalSpacing(16)

        def add(label: str, edit: QLineEdit, hint: str) -> None:
            edit.setToolTip(hint)
            form.addRow(label, edit)

        self._broker = QLineEdit()
        self._broker_fallback = QLineEdit()
        self._wlan_pattern = QLineEdit()
        self._client_id = QLineEdit()
        add("MQTT broker", self._broker, "Tried first, normally Mosquitto on the Raspberry Pi.")
        add("Fallback broker", self._broker_fallback, "Tried if the first fails, normally the broker on the device. Empty: none.")
        add("WiFi pattern", self._wlan_pattern, "Regular expression for the SSID; only connect in matching WiFis.")
        add("MQTT client ID", self._client_id, "Must be unique per client.")
        c.addLayout(form)

        row = QHBoxLayout()
        restore = QPushButton("Restore defaults")
        restore.clicked.connect(lambda: self._load_settings(Config.default()))
        apply = QPushButton("Apply", objectName="Primary")
        apply.clicked.connect(self._apply_settings)
        row.addWidget(restore)
        row.addStretch(1)
        row.addWidget(apply)
        c.addLayout(row)
        layout.addWidget(card)
        layout.addStretch(1)
        return page

    def _build_text_page(self, title: str, subtitle: str, refresh_fn) -> tuple[QPlainTextEdit, QWidget]:
        page, layout = _page(title)
        row = QHBoxLayout()
        row.addWidget(QLabel(subtitle, objectName="Muted"))
        row.addStretch(1)
        refresh = QPushButton("Refresh")
        refresh.clicked.connect(refresh_fn)
        row.addWidget(refresh)
        layout.addLayout(row)
        text = QPlainTextEdit(readOnly=True)
        text.setLineWrapMode(QPlainTextEdit.LineWrapMode.NoWrap)
        layout.addWidget(text, 1)
        return text, page

    def _build_about_page(self) -> QWidget:
        page, layout = _page("About")
        card, c = _card()
        row = QHBoxLayout()
        logo = QLabel()
        logo.setPixmap(
            QPixmap(resource("logo.png")).scaled(
                140, 140, Qt.AspectRatioMode.KeepAspectRatio, Qt.TransformationMode.SmoothTransformation
            )
        )
        row.addWidget(logo)
        text = QLabel(
            f"<b>Doorbell client</b><br>Version {__version__}<br><br>"
            "Shows door rings and controls the door buzzer.<br><br>"
            "Copyright © 2026 by Patrick Roocks"
        )
        text.setWordWrap(True)
        row.addWidget(text, 1)
        c.addLayout(row)
        layout.addWidget(card)
        layout.addStretch(1)
        return page

    # ---------------------------------------------------------------- state

    def _update_state(self) -> None:
        conn = self.conn
        if conn.state == ConnState.DEVICE_CONNECTED:
            self._conn_chip.setText("Connected")
            set_tone(self._conn_chip, "green")
        elif conn.state == ConnState.MQTT_CONNECTED:
            self._conn_chip.setText("Broker only")
            set_tone(self._conn_chip, "orange")
        else:
            self._conn_chip.setText("Disconnected")
            set_tone(self._conn_chip, "red")
        self._conn_text.setText(conn.state_text())
        details = conn.details or (f"MQTT broker: {conn.broker_text()}" if conn.is_device_connected else "")
        self._conn_details.setText(details)
        self._conn_details.setVisible(bool(details))

        self._set_state_chip(self._device_chip, conn.device_auto_buzz, "On", "green")
        self._set_state_chip(self._rule_chip, conn.rule_auto_buzz, "Active", "orange")
        self._toggle_auto_buzz.setText("Turn off" if conn.device_auto_buzz else "Turn on")
        self._toggle_auto_buzz.setEnabled(conn.device_auto_buzz is not None)

    def _update_server_state(self) -> None:
        server = self.server
        if server.online is None:
            self._server_chip.setText("Checking…")
            set_tone(self._server_chip, "grey")
        elif server.online:
            self._server_chip.setText("Online")
            set_tone(self._server_chip, "green")
        else:
            self._server_chip.setText("Offline")
            set_tone(self._server_chip, "red")
        self._server_chip.setToolTip(f"Version {server.version}" if server.version else "")
        url = server.web_ui_url
        self._server_link.setText(f'<a href="{url}">{url}</a>' if url else "")

    @staticmethod
    def _set_state_chip(chip: QLabel, value: bool | None, on_text: str, on_tone: str) -> None:
        if value is None:
            chip.setText("Unknown")
            set_tone(chip, "grey")
        elif value:
            chip.setText(on_text)
            set_tone(chip, on_tone)
        else:
            chip.setText("Off")
            set_tone(chip, "grey")

    # ---------------------------------------------------------------- actions

    def _on_page_changed(self, row: int) -> None:
        self._stack.setCurrentIndex(row)
        self.refresh_current_page()

    def refresh_current_page(self) -> None:
        page = self.PAGES[self._sidebar.currentRow()]
        if page == "Status":
            self._refresh_start_time()
            self.server.refresh()
        elif page == "Settings":
            self._load_settings(self.cfg_store.config)
        elif page == "Ring/Buzz log":
            self._refresh_action_log()
        elif page == "Raw data":
            self._refresh_raw_data()

    def _refresh_start_time(self) -> None:
        self._start_time.setText("Receiving start time…")
        self.conn.send(Command.GET_START_TIME, lambda r: self._start_time.setText(r.display_text()))

    def _refresh_action_log(self) -> None:
        self._log_text.setPlainText("Receiving action log…")
        self.conn.send(Command.GET_ACTION_LOG, lambda r: self._show_text(self._log_text, r))

    def _refresh_raw_data(self) -> None:
        self._raw_text.setPlainText("Receiving raw data…")
        self.conn.send(Command.GET_RAW_DATA, lambda r: self._show_text(self._raw_text, r))

    @staticmethod
    def _show_text(edit: QPlainTextEdit, result: CommandResult) -> None:
        text = result.display_text()
        edit.setPlainText(text if text else "(empty)")
        edit.verticalScrollBar().setValue(edit.verticalScrollBar().maximum())

    def _on_toggle_auto_buzz(self) -> None:
        if self.conn.device_auto_buzz is not None:
            self.conn.set_device_auto_buzz(not self.conn.device_auto_buzz)

    def _on_test_buzz(self) -> None:
        reply = QMessageBox.question(self, "Test buzzer", "Do you really want to press the door buzzer?")
        if reply == QMessageBox.StandardButton.Yes:
            self.conn.send(Command.BUZZ)

    def _load_settings(self, config: Config) -> None:
        self._broker.setText(config.brokerAddr)
        self._broker_fallback.setText(config.brokerAddrFallback)
        self._wlan_pattern.setText(config.wlanPattern)
        self._client_id.setText(config.mqttClientID)

    def _apply_settings(self) -> None:
        # replace(): keeps the settings made elsewhere (silent mode in the tray menu).
        config = replace(
            self.cfg_store.config,
            wlanPattern=self._wlan_pattern.text().strip(),
            brokerAddr=self._broker.text().strip(),
            brokerAddrFallback=self._broker_fallback.text().strip(),
            mqttClientID=self._client_id.text().strip(),
        )
        self.cfg_store.set_config(config)
        self.conn.apply_config(config)
        self.server.set_broker_addr(config.brokerAddr)

    # ---------------------------------------------------------------- window

    def show_and_refresh(self) -> None:
        self.show()
        self.raise_()
        self.activateWindow()
        self.refresh_current_page()

