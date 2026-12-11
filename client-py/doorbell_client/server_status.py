"""Checks whether the doorbell server is online, via its public `/serviceState` route.

The server is only looked for at the primary MQTT broker address (it runs on the Raspberry Pi
next to Mosquitto), with its default HTTP port.
"""

from __future__ import annotations

import json
import logging

from PySide6.QtCore import QObject, QTimer, QUrl, Signal
from PySide6.QtNetwork import QNetworkAccessManager, QNetworkReply, QNetworkRequest

log = logging.getLogger(__name__)

SERVER_HTTP_PORT = 3001
POLL_INTERVAL_MS = 20_000
REQUEST_TIMEOUT_MS = 3_000


class ServerStatus(QObject):
    changed = Signal()

    def __init__(self, broker_addr: str, parent: QObject | None = None) -> None:
        super().__init__(parent)
        self._broker_addr = broker_addr
        # None: not checked yet.
        self.online: bool | None = None
        self.version = ""
        self._reply: QNetworkReply | None = None
        self._nam = QNetworkAccessManager(self)
        self._timer = QTimer(self)
        self._timer.setInterval(POLL_INTERVAL_MS)
        self._timer.timeout.connect(self.refresh)

    @property
    def web_ui_url(self) -> str:
        return f"http://{self._broker_addr}:{SERVER_HTTP_PORT}/" if self._broker_addr else ""

    def start(self) -> None:
        self.refresh()
        self._timer.start()

    def set_broker_addr(self, broker_addr: str) -> None:
        if broker_addr != self._broker_addr:
            self._broker_addr = broker_addr
            if self._reply is not None:
                # The answer of the old address must not count anymore.
                reply, self._reply = self._reply, None
                reply.finished.disconnect(self._on_finished)
                reply.abort()
                reply.deleteLater()
            self._set(None, "")
            self.refresh()

    def refresh(self) -> None:
        if self._reply is not None:
            return  # a request is still running
        if not self.web_ui_url:
            self._set(False, "")
            return
        request = QNetworkRequest(QUrl(self.web_ui_url + "serviceState"))
        request.setTransferTimeout(REQUEST_TIMEOUT_MS)
        self._reply = self._nam.get(request)
        self._reply.finished.connect(self._on_finished)

    def _on_finished(self) -> None:
        reply, self._reply = self._reply, None
        if reply is None:
            return
        online, version = False, ""
        if reply.error() == QNetworkReply.NetworkError.NoError:
            try:
                state = json.loads(bytes(reply.readAll().data()).decode("utf-8"))
                online, version = True, str(state.get("version", ""))
            except (ValueError, AttributeError):
                log.debug("Unexpected answer of %s", reply.url().toString())
        else:
            log.debug("Doorbell server not reachable: %s", reply.errorString())
        reply.deleteLater()
        self._set(online, version)

    def _set(self, online: bool | None, version: str) -> None:
        if (online, version) != (self.online, self.version):
            self.online, self.version = online, version
            self.changed.emit()
