"""Client configuration, stored as JSON (same keys as the former Qt client)."""

from __future__ import annotations

import json
import logging
import socket
from dataclasses import asdict, dataclass
from pathlib import Path

log = logging.getLogger(__name__)

DEFAULT_BROKER_ADDR = "localhost"
DEFAULT_WLAN_PATTERN = ".*"


def default_client_id() -> str:
    return f"DoorbellClient_{socket.gethostname()}"


@dataclass(frozen=True)
class Config:
    wlanPattern: str = DEFAULT_WLAN_PATTERN
    # Primary broker (normally Mosquitto on the Raspberry Pi), tried first.
    brokerAddr: str = DEFAULT_BROKER_ADDR
    # Fallback broker (normally the broker on the device itself), tried if the primary fails. Empty: none.
    brokerAddrFallback: str = ""
    mqttClientID: str = ""
    # Silent mode: no popup and no sound on a ring, only the white dot in the tray icon. Set in the tray menu.
    silentMode: bool = False

    def connection_settings(self) -> tuple:
        """The settings the connection depends on (not e.g. the silent mode)."""
        return (self.wlanPattern, self.brokerAddr, self.brokerAddrFallback, self.mqttClientID)

    def broker_addrs(self) -> list[str]:
        return [addr for addr in (self.brokerAddr.strip(), self.brokerAddrFallback.strip()) if addr]

    @staticmethod
    def default() -> Config:
        return Config(mqttClientID=default_client_id())

    @staticmethod
    def from_json(obj: dict) -> Config:
        default = Config.default()
        return Config(
            wlanPattern=str(obj.get("wlanPattern", default.wlanPattern)),
            brokerAddr=str(obj.get("brokerAddr", default.brokerAddr)),
            brokerAddrFallback=str(obj.get("brokerAddrFallback", default.brokerAddrFallback)),
            mqttClientID=str(obj.get("mqttClientID", default.mqttClientID)),
            silentMode=obj.get("silentMode") is True,
        )


class ConfigStore:
    def __init__(self, path: Path) -> None:
        self.path = path
        self.config = Config.from_json(self._read())
        self._write()

    def set_config(self, config: Config) -> None:
        self.config = config
        self._write()

    def _read(self) -> dict:
        try:
            obj = json.loads(self.path.read_text(encoding="utf-8"))
            return obj if isinstance(obj, dict) else {}
        except FileNotFoundError:
            return {}
        except (OSError, ValueError) as e:
            log.warning("Cannot read config %s, using defaults: %s", self.path, e)
            return {}

    def _write(self) -> None:
        try:
            self.path.parent.mkdir(parents=True, exist_ok=True)
            self.path.write_text(json.dumps(asdict(self.config), indent=4) + "\n", encoding="utf-8")
        except OSError as e:
            log.warning("Cannot write config %s: %s", self.path, e)
