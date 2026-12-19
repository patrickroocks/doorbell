"""Popup shown on a door ring: always on top, top right of the primary screen."""

from __future__ import annotations

from PySide6.QtCore import Qt, QTimer, Signal
from PySide6.QtGui import QColor, QGuiApplication, QPixmap
from PySide6.QtWidgets import (
    QFrame,
    QGraphicsDropShadowEffect,
    QHBoxLayout,
    QLabel,
    QPushButton,
    QVBoxLayout,
    QWidget,
)

from . import sound
from .commands import CommandResult
from .connection import DeviceConnection
from .icons import RESOURCES, resource
from .protocol import Command

WAV_PLAY_INTERVAL_MS = 5000
SCREEN_MARGIN = 16
SHADOW_MARGIN = 18


class RingPopup(QWidget):
    # The popup was hidden (acknowledged here or elsewhere).
    closed = Signal()
    # The user acknowledged the ring here (Dismiss/OK, Escape, or the door was opened).
    dismissed = Signal()

    def __init__(self, conn: DeviceConnection) -> None:
        super().__init__(
            None,
            Qt.WindowType.Tool | Qt.WindowType.FramelessWindowHint | Qt.WindowType.WindowStaysOnTopHint,
        )
        self.conn = conn
        self.setWindowTitle("Doorbell ring")
        self.setAttribute(Qt.WidgetAttribute.WA_TranslucentBackground)

        self._ring_count = 0
        self._test_ring_count = 0
        self._allowed_to_open = False
        self._infos: list[str] = []
        self._sound_timer = QTimer(self)
        self._sound_timer.setInterval(WAV_PLAY_INTERVAL_MS)
        self._sound_timer.timeout.connect(self._play_sound)

        self._build_ui()

    def _build_ui(self) -> None:
        outer = QVBoxLayout(self)
        outer.setContentsMargins(SHADOW_MARGIN, SHADOW_MARGIN, SHADOW_MARGIN, SHADOW_MARGIN)
        card = QFrame(objectName="RingCard")
        shadow = QGraphicsDropShadowEffect(card, blurRadius=28, offset=0, color=QColor(0, 0, 0, 90))
        card.setGraphicsEffect(shadow)
        outer.addWidget(card)

        layout = QHBoxLayout(card)
        layout.setContentsMargins(20, 18, 20, 18)
        layout.setSpacing(18)

        bell = QLabel()
        bell.setPixmap(
            QPixmap(resource("bellimage-transparent.png")).scaled(
                72, 72, Qt.AspectRatioMode.KeepAspectRatio, Qt.TransformationMode.SmoothTransformation
            )
        )
        bell.setAlignment(Qt.AlignmentFlag.AlignTop)
        layout.addWidget(bell)

        right = QVBoxLayout()
        right.setSpacing(6)
        self._title = QLabel(objectName="RingTitle")
        self._subtitle = QLabel(objectName="Muted")
        self._infos_label = QLabel(objectName="Hint")
        self._infos_label.setTextInteractionFlags(Qt.TextInteractionFlag.TextSelectableByMouse)
        right.addWidget(self._title)
        right.addWidget(self._subtitle)
        right.addWidget(self._infos_label)
        right.addStretch(1)

        buttons = QHBoxLayout()
        buttons.addStretch(1)
        self._dismiss_btn = QPushButton("Dismiss")
        self._dismiss_btn.clicked.connect(self.dismiss)
        self._open_btn = QPushButton("Open door", objectName="Primary")
        self._open_btn.clicked.connect(self._open_door)
        buttons.addWidget(self._dismiss_btn)
        buttons.addWidget(self._open_btn)
        right.addSpacing(6)
        right.addLayout(buttons)
        layout.addLayout(right, 1)

        card.setMinimumWidth(400)

    # ---------------------------------------------------------------- interface

    @property
    def ring_active(self) -> bool:
        return self.isVisible()

    def add_ring(self, test_ring: bool, info: str, device_auto_buzz: bool) -> None:
        if test_ring:
            self._test_ring_count += 1
        else:
            self._ring_count += 1
            if not device_auto_buzz:
                # With device auto-buzz on, the device already opened the door itself.
                self._allowed_to_open = True

        label = "Test ring" if test_ring else "Ring"
        self._infos.append(f"{label} ({info})" if info else label)

        if self._test_ring_count == 0:
            self._title.setText("Door ring!" if self._ring_count == 1 else f"Door rings ({self._ring_count})")
        else:
            self._title.setText(f"Door rings (normal: {self._ring_count}, test: {self._test_ring_count})")
        if self._ring_count and device_auto_buzz and not self._allowed_to_open:
            self._subtitle.setText("Auto-buzz is on, the door was opened by the device.")
        else:
            self._subtitle.setText("Someone is at the door." if self._ring_count else "This is a test ring.")
        self._infos_label.setText("\n".join(self._infos[-6:]))
        self._open_btn.setVisible(self._allowed_to_open)
        self._open_btn.setEnabled(True)
        self._dismiss_btn.setText("Dismiss" if self._allowed_to_open else "OK")

        if not self._sound_timer.isActive():
            self._play_sound()
            self._sound_timer.start()

        self.adjustSize()
        self._place_top_right()
        self.show()
        self.raise_()

    def dismiss(self) -> None:
        """Acknowledges the ring on the device and hides the popup."""
        self.conn.send(Command.ACK_RING)
        self.hide_popup()
        self.dismissed.emit()

    def hide_popup(self) -> None:
        """Hides the popup without acknowledging (e.g. the ring was acknowledged elsewhere)."""
        self._ring_count = 0
        self._test_ring_count = 0
        self._allowed_to_open = False
        self._infos.clear()
        self._sound_timer.stop()
        was_visible = self.isVisible()
        self.hide()
        if was_visible:
            self.closed.emit()

    # ---------------------------------------------------------------- internals

    def _open_door(self) -> None:
        self._subtitle.setText("Waiting for door buzzer...")
        self._open_btn.setEnabled(False)
        self.conn.send(Command.BUZZ, self._on_buzz_result)

    def _on_buzz_result(self, result: CommandResult) -> None:
        if result.ok:
            self.dismiss()
        else:
            self._subtitle.setText(f"Door buzzer failed: {result.display_text()}")
            self._open_btn.setEnabled(True)

    def _play_sound(self) -> None:
        sound.play_wav(RESOURCES / "alarm.wav")

    def _place_top_right(self) -> None:
        # Needs X11/XWayland on Linux, see __main__.py.
        screen = QGuiApplication.primaryScreen().availableGeometry()
        x = screen.right() - self.width() - SCREEN_MARGIN + SHADOW_MARGIN
        y = screen.top() + SCREEN_MARGIN - SHADOW_MARGIN
        self.move(x, y)

    def keyPressEvent(self, event) -> None:  # noqa: N802 (Qt naming)
        if event.key() == Qt.Key.Key_Escape:
            self.dismiss()
        else:
            super().keyPressEvent(event)
