"""Determines the SSID of the current WiFi connection.

get_wlan_ssid() starts a subprocess and may take some time: don't call it in the GUI thread.
"""

from __future__ import annotations

import re
import subprocess
import sys

_WIN_SSID_RE = re.compile(r"^\s*SSID\s*:\s*(.+)$", re.MULTILINE)
_TIMEOUT_S = 3

# Patterns that match every SSID, also none (e.g. a PC with Ethernet only): no WiFi check needed.
_MATCH_ALL_PATTERNS = ("", ".*")


def wifi_check_needed(pattern: str) -> bool:
    """False if the pattern accepts every network, so the SSID does not need to be determined."""
    return pattern.strip() not in _MATCH_ALL_PATTERNS


def _run(args: list[str], **kwargs) -> str:
    return subprocess.run(args, capture_output=True, text=True, timeout=_TIMEOUT_S, **kwargs).stdout


def _parse_nmcli(out: str) -> str:
    """Parses `nmcli -t -f active,ssid dev wifi`: the line `yes:<ssid>` is the active network."""
    for line in out.splitlines():
        active, _, ssid = line.partition(":")
        if active == "yes":
            # nmcli -t escapes ":" in values as "\:".
            return ssid.replace("\\:", ":").strip()
    return ""


def _linux_ssid() -> str:
    try:
        return _run(["iwgetid", "-r"]).strip()
    except OSError:
        # iwgetid (wireless-tools) is deprecated and often not installed anymore.
        return _parse_nmcli(_run(["nmcli", "-t", "-f", "active,ssid", "dev", "wifi"]))


def get_wlan_ssid() -> str:
    """Returns the SSID or an empty string if there is no WiFi connection."""
    try:
        if sys.platform == "win32":
            out = _run(["netsh", "wlan", "show", "interfaces"], creationflags=subprocess.CREATE_NO_WINDOW)
            match = _WIN_SSID_RE.search(out)
            return match.group(1).strip() if match else ""
        return _linux_ssid()
    except (OSError, subprocess.SubprocessError):
        return ""
