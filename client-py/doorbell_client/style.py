"""Flat light/dark theme, following the color scheme of the system."""

from __future__ import annotations

from PySide6.QtCore import Qt
from PySide6.QtGui import QColor, QGuiApplication, QPalette
from PySide6.QtWidgets import QApplication, QWidget

_LIGHT = dict(
    bg="#F4F5F7", card="#FFFFFF", border="#E1E4E8", text="#1F2328", muted="#656D76",
    accent="#2F6FEB", accentHover="#255FD0", accentText="#FFFFFF",
    sidebar="#ECEEF1", selected="#DCE6FB", button="#FFFFFF", buttonHover="#F0F2F5",
    input="#FFFFFF", mono="#F6F8FA",
    green="#1A7F37", greenBg="#DAFBE1", orange="#9A5B00", orangeBg="#FFF1DC",
    grey="#57606A", greyBg="#EAEEF2", red="#CF222E", redBg="#FFEBE9",
)
_DARK = dict(
    bg="#1E1F22", card="#2B2D31", border="#3A3C42", text="#E6E7E9", muted="#9DA3AE",
    accent="#4C8DFF", accentHover="#6AA0FF", accentText="#FFFFFF",
    sidebar="#232428", selected="#2F3B55", button="#34363C", buttonHover="#3D4047",
    input="#1E1F22", mono="#1E1F22",
    green="#4AC26B", greenBg="#1F3A27", orange="#F2A33A", orangeBg="#3D2E17",
    grey="#AEB4BD", greyBg="#3A3C42", red="#FF7B72", redBg="#4A2226",
)

_QSS = """
QWidget {{ color: {text}; font-size: 10pt; }}
QMainWindow, QDialog, #Page, #Content {{ background: {bg}; }}

#Sidebar {{ background: {sidebar}; border: none; border-right: 1px solid {border}; padding: 8px 6px; outline: 0; }}
#Sidebar::item {{ padding: 8px 12px; border-radius: 6px; margin: 1px 0; }}
#Sidebar::item:hover {{ background: {buttonHover}; }}
#Sidebar::item:selected {{ background: {selected}; color: {text}; font-weight: 600; }}

#PageTitle {{ font-size: 15pt; font-weight: 600; }}
#Card {{ background: {card}; border: 1px solid {border}; border-radius: 10px; }}
#CardTitle {{ font-weight: 600; }}
#Muted, #Hint {{ color: {muted}; }}
#Hint {{ font-size: 9pt; }}

QPushButton {{
    background: {button}; border: 1px solid {border}; border-radius: 6px; padding: 6px 14px;
}}
QPushButton:hover {{ background: {buttonHover}; }}
QPushButton:disabled {{ color: {muted}; }}
QPushButton#Primary {{ background: {accent}; border-color: {accent}; color: {accentText}; font-weight: 600; }}
QPushButton#Primary:hover {{ background: {accentHover}; border-color: {accentHover}; }}

QLineEdit {{
    background: {input}; border: 1px solid {border}; border-radius: 6px; padding: 6px 8px;
    selection-background-color: {accent};
}}
QLineEdit:focus {{ border-color: {accent}; }}
QPlainTextEdit {{
    background: {mono}; border: 1px solid {border}; border-radius: 6px; padding: 6px;
    font-family: "JetBrains Mono", "DejaVu Sans Mono", Consolas, monospace; font-size: 9pt;
}}

QLabel[tone] {{ border-radius: 10px; padding: 2px 10px; font-weight: 600; }}
QLabel[tone="green"] {{ color: {green}; background: {greenBg}; }}
QLabel[tone="orange"] {{ color: {orange}; background: {orangeBg}; }}
QLabel[tone="grey"] {{ color: {grey}; background: {greyBg}; }}
QLabel[tone="red"] {{ color: {red}; background: {redBg}; }}

#RingCard {{ background: {card}; border: 1px solid {border}; border-radius: 14px; }}
#RingTitle {{ font-size: 14pt; font-weight: 600; }}
QMenu {{ background: {card}; border: 1px solid {border}; padding: 4px; }}
QMenu::item {{ padding: 6px 20px; border-radius: 4px; }}
QMenu::item:selected {{ background: {selected}; }}
"""


def is_dark() -> bool:
    return QGuiApplication.styleHints().colorScheme() == Qt.ColorScheme.Dark


def apply_theme(app: QApplication) -> None:
    colors = _DARK if is_dark() else _LIGHT
    app.setStyle("Fusion")
    # Links in rich text labels are colored by the palette, not by the style sheet.
    palette = app.palette()
    palette.setColor(QPalette.ColorRole.Link, QColor(colors["accent"]))
    app.setPalette(palette)
    app.setStyleSheet(_QSS.format(**colors))


def follow_system_theme(app: QApplication) -> None:
    apply_theme(app)
    QGuiApplication.styleHints().colorSchemeChanged.connect(lambda _: apply_theme(app))


def set_tone(label: QWidget, tone: str) -> None:
    """Sets the color of a status chip: green, orange, grey or red."""
    label.setProperty("tone", tone)
    label.style().unpolish(label)
    label.style().polish(label)
