"""Tray icon composed at runtime, imitating the LEDs of the device.

* Grey bell: connected, no unacknowledged ring. Crossed-out grey bell: device not connected.
* Yellow bell: an unacknowledged ring is active (draws attention).
* Orange dot top left: auto-buzz by a rule of the doorbell server.
* Green dot top right: device auto-buzz.
* White dot bottom left: unacknowledged ring, like the white LED of the device.
* Small grey x in the middle of the bell: silent mode (no popup, no sound).
"""

from __future__ import annotations

from pathlib import Path

from PySide6.QtCore import QPointF, Qt
from PySide6.QtGui import QColor, QIcon, QPainter, QPen, QPixmap

RESOURCES = Path(__file__).parent / "resources"

RULE_DOT_COLOR = QColor("#F28C28")
DEVICE_DOT_COLOR = QColor("#2EB82E")
RING_DOT_COLOR = QColor("#FFFFFF")
SILENT_X_COLOR = QColor("#5A5A5A")

_SIZE = 128
_DOT_DIAMETER = 0.42 * _SIZE
_RING_DOT_DIAMETER = 0.34 * _SIZE
# Center of the bell body (the bell is drawn bottom-centered, see _bell) and half the size of the x.
_SILENT_X_CENTER = QPointF(0.5 * _SIZE, 0.56 * _SIZE)
_SILENT_X_HALF = 0.09 * _SIZE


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


def _draw_dot(p: QPainter, center: QPointF, color: QColor, diameter: float = _DOT_DIAMETER, outline: QColor | None = None) -> None:
    r = diameter / 2
    p.setPen(QPen(outline or QColor(255, 255, 255, 235), _SIZE * 0.05))
    p.setBrush(color)
    p.drawEllipse(center, r, r)


def _draw_silent_x(p: QPainter) -> None:
    pen = QPen(SILENT_X_COLOR, _SIZE * 0.055)
    pen.setCapStyle(Qt.PenCapStyle.RoundCap)
    p.setPen(pen)
    c, h = _SILENT_X_CENTER, _SILENT_X_HALF
    p.drawLine(QPointF(c.x() - h, c.y() - h), QPointF(c.x() + h, c.y() + h))
    p.drawLine(QPointF(c.x() - h, c.y() + h), QPointF(c.x() + h, c.y() - h))


def tray_icon(
    connected: bool,
    ring_active: bool,
    device_auto_buzz: bool,
    rule_auto_buzz: bool,
    silent: bool = False,
    unacked_ring: bool = False,
) -> QIcon:
    if ring_active:
        pixmap = _bell("bellimage-transparent.png")
    elif connected:
        pixmap = _bell("bellimage-grey.png")
    else:
        pixmap = _bell("bellimage-grey-off.png")

    p = QPainter(pixmap)
    p.setRenderHint(QPainter.RenderHint.Antialiasing)
    if silent:
        _draw_silent_x(p)
    offset = _DOT_DIAMETER / 2 + _SIZE * 0.03
    if connected and rule_auto_buzz:
        _draw_dot(p, QPointF(offset, offset), RULE_DOT_COLOR)
    if connected and device_auto_buzz:
        _draw_dot(p, QPointF(_SIZE - offset, offset), DEVICE_DOT_COLOR)
    if unacked_ring:
        # Kept while disconnected: the device LED stays on, and a ring before the disconnect is still worth showing.
        # Dark outline, so that the white dot is visible on light panels, too.
        ring_offset = _RING_DOT_DIAMETER / 2 + _SIZE * 0.03
        _draw_dot(p, QPointF(ring_offset, _SIZE - ring_offset), RING_DOT_COLOR, _RING_DOT_DIAMETER, QColor(60, 60, 60, 235))
    p.end()
    return QIcon(pixmap)
