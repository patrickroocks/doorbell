"""Entry point: python -m doorbell_client [--config PATH] [--debug]"""

from __future__ import annotations

import argparse
import ctypes.util
import logging
import logging.handlers
import os
import signal
import sys
import time
from pathlib import Path

log = logging.getLogger("doorbell_client")

# Log file in the working directory (client-py/ when started via run-doorbell-client.sh/.bat), so that
# the log is kept also without console (pythonw.exe, output to /dev/null).
LOG_FILE = "doorbell-client.log"
LOG_FILE_MAX_BYTES = 1_000_000
LOG_FILE_BACKUPS = 2

# At login, the client may start before the system tray. The tray icon is essential (it shows the
# auto-buzz states), so the client waits for it and exits if it does not appear.
TRAY_WAIT_S = 60
TRAY_POLL_S = 2


def _prefer_xwayland() -> None:
    # Under Wayland, applications cannot place their windows or keep them on top. The ring popup
    # needs both, so use X11 via XWayland if the Qt xcb plugin can be loaded (needs libxcb-cursor0).
    if not sys.platform.startswith("linux") or "QT_QPA_PLATFORM" in os.environ or not os.environ.get("WAYLAND_DISPLAY"):
        return
    if ctypes.util.find_library("xcb-cursor"):
        os.environ["QT_QPA_PLATFORM"] = "xcb"
    else:
        log.warning("libxcb-cursor0 not found: running on Wayland, the ring popup cannot be placed top right")


def _setup_logging(debug: bool) -> None:
    handlers: list[logging.Handler] = [logging.StreamHandler()]
    try:
        handlers.append(
            logging.handlers.RotatingFileHandler(
                Path.cwd() / LOG_FILE, maxBytes=LOG_FILE_MAX_BYTES, backupCount=LOG_FILE_BACKUPS, encoding="utf-8"
            )
        )
    except OSError as e:
        print(f"Cannot open log file {LOG_FILE}: {e}", file=sys.stderr)
    logging.basicConfig(
        level=logging.DEBUG if debug else logging.INFO,
        format="%(asctime)s %(levelname)s %(name)s: %(message)s",
        handlers=handlers,
    )


def _wait_for_system_tray(app) -> bool:
    from PySide6.QtWidgets import QSystemTrayIcon

    deadline = time.monotonic() + TRAY_WAIT_S
    if not QSystemTrayIcon.isSystemTrayAvailable():
        log.info("System tray not available yet, waiting up to %d s...", TRAY_WAIT_S)
    while not QSystemTrayIcon.isSystemTrayAvailable():
        if time.monotonic() >= deadline:
            return False
        time.sleep(TRAY_POLL_S)
        app.processEvents()
    return True


def main() -> int:
    parser = argparse.ArgumentParser(prog="doorbell-client", description="Doorbell PC client")
    parser.add_argument("--config", type=Path, help="config file (default: user config directory)")
    parser.add_argument("--debug", action="store_true", help="verbose logging")
    args = parser.parse_args()

    _setup_logging(args.debug)
    _prefer_xwayland()

    from PySide6.QtCore import QStandardPaths, QTimer
    from PySide6.QtWidgets import QApplication

    from . import __version__
    from .config import ConfigStore
    from .connection import DeviceConnection
    from .style import follow_system_theme
    from .tray import TrayApp

    app = QApplication(sys.argv)
    app.setApplicationName("doorbell-client")
    app.setQuitOnLastWindowClosed(False)
    follow_system_theme(app)

    if not _wait_for_system_tray(app):
        log.error("System tray not available after %d s, exiting.", TRAY_WAIT_S)
        return 1

    config_path = args.config or Path(QStandardPaths.writableLocation(QStandardPaths.StandardLocation.AppConfigLocation)) / "config.json"
    cfg_store = ConfigStore(config_path)
    log.info("Doorbell client %s, config: %s", __version__, config_path)

    conn = DeviceConnection(cfg_store.config)
    tray_app = TrayApp(app, conn, cfg_store)  # noqa: F841 (keep a reference)
    conn.start()
    app.aboutToQuit.connect(conn.stop)

    # Let Python handle Ctrl+C while the Qt event loop runs.
    signal.signal(signal.SIGINT, lambda *_: app.quit())
    keep_python_responsive = QTimer()
    keep_python_responsive.start(500)
    keep_python_responsive.timeout.connect(lambda: None)

    return app.exec()


if __name__ == "__main__":
    sys.exit(main())
