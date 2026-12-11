"""Command queue with response correlation (no Qt dependency, unit tested).

Only one command is in flight at a time. Responses on the shared `response` topic are only
accepted if they can belong to the command in flight (cf. protocol.Command); answers to commands
of other controllers (e.g. the doorbell server) are dropped instead of being misattributed.
"""

from __future__ import annotations

import logging
from collections import deque
from dataclasses import dataclass, field
from enum import Enum
from typing import Callable

from .protocol import Command, Response, is_multi_response_line

log = logging.getLogger(__name__)

COMMAND_TIMEOUT_S = 5.0


class ResultKind(Enum):
    OK = "ok"
    TIMEOUT = "timeout"
    NOT_CONNECTED = "notConnected"


@dataclass(frozen=True)
class CommandResult:
    command: Command
    kind: ResultKind
    # The response; for multi-responses all lines joined by "\n".
    text: str = ""

    @property
    def ok(self) -> bool:
        return self.kind == ResultKind.OK

    def display_text(self) -> str:
        if self.kind == ResultKind.TIMEOUT:
            return f"[Timeout while sending command '{self.command.value}']"
        if self.kind == ResultKind.NOT_CONNECTED:
            return "[Not connected]"
        return self.text


Callback = Callable[[CommandResult], None]


@dataclass
class _Pending:
    command: Command
    callback: Callback | None
    sent_at: float
    lines: list[str] = field(default_factory=list)


class CommandQueue:
    """Serializes commands and correlates responses.

    `publish(command)` sends a command and `can_send(command)` tells whether the connection allows
    sending it. `on_result(result)` is called for every finished command (before its callback),
    so that the connection can track its state (e.g. ping/pong, timeouts).
    """

    def __init__(
        self,
        publish: Callable[[Command], None],
        can_send: Callable[[Command], bool],
        on_result: Callable[[CommandResult], None],
    ) -> None:
        self._publish = publish
        self._can_send = can_send
        self._on_result = on_result
        self._queue: deque[tuple[Command, Callback | None]] = deque()
        self._pending: _Pending | None = None

    @property
    def waiting_for(self) -> Command | None:
        return self._pending.command if self._pending else None

    @property
    def is_idle(self) -> bool:
        return self._pending is None

    def send(self, command: Command, callback: Callback | None = None) -> None:
        self._queue.append((command, callback))

    def abort_pending(self) -> None:
        """Answers the command in flight as not connected (connection lost)."""
        if self._pending is not None:
            self._finish(ResultKind.NOT_CONNECTED)

    def tick(self, now: float) -> None:
        """Sends the next command or detects a timeout. Call this periodically."""
        if self._pending is not None:
            if now - self._pending.sent_at >= COMMAND_TIMEOUT_S:
                self._finish(ResultKind.TIMEOUT)
            return

        if not self._queue:
            return
        command, callback = self._queue.popleft()
        if not self._can_send(command):
            self._deliver(CommandResult(command, ResultKind.NOT_CONNECTED), callback)
            return

        if command.needs_response:
            self._pending = _Pending(command, callback, now)
        self._publish(command)
        if not command.needs_response:
            # Fire and forget: answered immediately, effects (if any) arrive on the doorRing topic.
            self._deliver(CommandResult(command, ResultKind.OK), callback)

    def handle_response(self, payload: str, now: float) -> bool:
        """Handles a message of the `response` topic. Returns True if it was consumed."""
        pending = self._pending
        if pending is None:
            log.debug("Ignoring response %r, no command in flight", payload)
            return False

        command = pending.command
        if command.is_multi_response:
            if payload == Response.END_MULTI_RESPONSE:
                self._finish(ResultKind.OK, "\n".join(pending.lines))
                return True
            if is_multi_response_line(payload):
                pending.lines.append(payload)
                pending.sent_at = now  # more lines to come, avoid running into the timeout
                return True
        elif command.matches_single_response(payload):
            self._finish(ResultKind.OK, payload)
            return True

        log.debug("Ignoring response %r while waiting for %s (answer to another controller)", payload, command.value)
        return False

    def _finish(self, kind: ResultKind, text: str = "") -> None:
        pending = self._pending
        assert pending is not None
        self._pending = None
        self._deliver(CommandResult(pending.command, kind, text), pending.callback)

    def _deliver(self, result: CommandResult, callback: Callback | None) -> None:
        self._on_result(result)
        if callback is not None:
            callback(result)
