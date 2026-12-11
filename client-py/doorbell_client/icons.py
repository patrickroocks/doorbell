"""Tray icon composed at runtime, imitating the LEDs of the device.

* Grey bell: connected, no unacknowledged ring. Crossed-out grey bell: device not connected.
* Yellow bell: an unacknowledged ring is active (draws attention).
* Orange dot top left: auto-buzz by a rule of the doorbell server.
* Green dot top right: device auto-buzz.
"""

from __future__ import annotations

from pathlib import Path

from PySide6.QtCore import QPointF, Qt
from PySide6.QtGui import QColor, QIcon, QPainter, QPen, QPixmap

RESOURCES = Path(__file__).parent / "resources"

RULE_DOT_COLOR = QColor("#F28C28")
DEVICE_DOT_COLOR = QColor("#2EB82E")

_SIZE = 128
_DOT_DIAMETER = 0.42 * _SIZE


def resource(name: str) -> str:
    return str(RESOURCES / name)


def _bell(name: str) -> QPixmap:
    src = QPixmap(resource(name))
    canvas = QPixmap(_SIZE, _SIZE)
    canvas.fill(Qt.GlobalColor.transparent)
    p = QPainter(canvas)
    p.setRenderHint(QPainter.RenderHint.SmoothPixmapTransform)
    # The bell is centered and slightly smaller, so that the dots in the corners don't hide too much of it.
    bell = src.scaled(int(_SIZE * 0.86), int(_SIZE * 0.86), Qt.AspectRatioMode.KeepAspectRatio, Qt.TransformationMode.SmoothTransformation)
    p.drawPixmap((_SIZE - bell.width()) // 2, _SIZE - bell.height(), bell)
    p.end()
    return canvas


def _draw_dot(p: QPainter, center: QPointF, color: QColor) -> None:
    r = _DOT_DIAMETER / 2
    p.setPen(QPen(QColor(255, 255, 255, 235), _SIZE * 0.05))
    p.setBrush(color)
    p.drawEllipse(center, r, r)


def tray_icon(connected: bool, ring_active: bool, device_auto_buzz: bool, rule_auto_buzz: bool) -> QIcon:
    if ring_active:
        pixmap = _bell("bellimage-transparent.png")
    elif connected:
        pixmap = _bell("bellimage-grey.png")
    else:
        pixmap = _bell("bellimage-grey-off.png")

    if connected and (device_auto_buzz or rule_auto_buzz):
        p = QPainter(pixmap)
        p.setRenderHint(QPainter.RenderHint.Antialiasing)
        offset = _DOT_DIAMETER / 2 + _SIZE * 0.03
        if rule_auto_buzz:
            _draw_dot(p, QPointF(offset, offset), RULE_DOT_COLOR)
        if device_auto_buzz:
            _draw_dot(p, QPointF(_SIZE - offset, offset), DEVICE_DOT_COLOR)
        p.end()
    return QIcon(pixmap)
