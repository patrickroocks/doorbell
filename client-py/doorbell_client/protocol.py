"""MQTT protocol of the doorbell device.

MQTT protocol contract (topics, messages, examples): see doc/mqtt-contract.md - keep in sync.

All controllers (server, PC clients) share the `response` topic and the device does not tell
which command a response belongs to. Therefore each command knows which responses can belong
to it, and everything else is ignored while the command waits for its answer.
"""

from __future__ import annotations

import re
from dataclasses import dataclass
from enum import Enum


class Topic:
    RING = "doorRing"
    COMMAND = "cmd"
    RESPONSE = "response"


class Response:
    PONG = "pong"
    BUZZ_ACK = "buzzAck"
    AUTO_BUZZ_ON = "autoBuzzOn"
    AUTO_BUZZ_OFF = "autoBuzzOff"
    END_MULTI_RESPONSE = "endMultiResponse"
    ACK_REBOOT = "ackReboot"


# Fixed responses that answer a single command and are never part of a multi-response.
KNOWN_SINGLE_RESPONSES = frozenset(
    {Response.PONG, Response.BUZZ_ACK, Response.AUTO_BUZZ_ON, Response.AUTO_BUZZ_OFF, Response.ACK_REBOOT}
)

# Start time of the device: NTP time or a fallback if the device has no NTP time.
_START_TIME_RE = re.compile(r"^\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}$")
_NO_NTP_PREFIX = "(No NTP time"


def is_start_time(payload: str) -> bool:
    return bool(_START_TIME_RE.match(payload)) or payload.startswith(_NO_NTP_PREFIX)


class Command(Enum):
    PING = "ping"
    BUZZ = "buzz"
    ACK_RING = "ackRing"
    AUTO_BUZZ_ON = "autoBuzzOn"
    AUTO_BUZZ_OFF = "autoBuzzOff"
    GET_AUTO_BUZZ = "getAutoBuzz"
    GET_RULE_AUTO_BUZZ = "getRuleAutoBuzz"
    GET_RAW_DATA = "getRawData"
    GET_START_TIME = "getStartTime"
    GET_ACTION_LOG = "getActionLog"
    TEST_RING = "testRing"

    @property
    def needs_response(self) -> bool:
        return self in _SINGLE_RESPONSE_MATCHERS or self.is_multi_response

    @property
    def is_multi_response(self) -> bool:
        return self in (Command.GET_ACTION_LOG, Command.GET_RAW_DATA)

    def matches_single_response(self, payload: str) -> bool:
        """True if `payload` on the response topic is a possible answer to this command."""
        matcher = _SINGLE_RESPONSE_MATCHERS.get(self)
        return matcher is not None and matcher(payload)


def is_multi_response_line(payload: str) -> bool:
    """True if `payload` can be a line of a multi-response (action log / raw data).

    Answers to commands of other controllers are filtered out: the fixed single responses and a
    bare timestamp (the answer to `getStartTime`). Real log lines carry text after the timestamp.
    """
    if payload == Response.END_MULTI_RESPONSE or payload in KNOWN_SINGLE_RESPONSES:
        return False
    return not is_start_time(payload)


_SINGLE_RESPONSE_MATCHERS = {
    Command.PING: lambda p: p == Response.PONG,
    Command.BUZZ: lambda p: p == Response.BUZZ_ACK,
    Command.GET_AUTO_BUZZ: lambda p: p in (Response.AUTO_BUZZ_ON, Response.AUTO_BUZZ_OFF),
    Command.GET_START_TIME: is_start_time,
}


# --------------------------------------------------------------------------------------------
# doorRing topic


class RingKind(Enum):
    RING = "ring"
    TEST_RING = "testRing"
    ACK_RING = "ackRing"
    DEVICE_BUZZ = "deviceBuzz"
    AUTO_BUZZ_ON = "autoBuzzOn"
    AUTO_BUZZ_OFF = "autoBuzzOff"


@dataclass(frozen=True)
class RingMessage:
    kind: RingKind
    # For ring/testRing: the rest of the payload, e.g. "2026-06-04 14:30:11" or "auto buzz, 2026-06-04 14:31:42".
    info: str = ""


def parse_ring_message(payload: str) -> RingMessage | None:
    for kind in (RingKind.ACK_RING, RingKind.DEVICE_BUZZ, RingKind.AUTO_BUZZ_ON, RingKind.AUTO_BUZZ_OFF):
        if payload == kind.value:
            return RingMessage(kind)
    keyword, _, rest = payload.partition(" ")
    if keyword == RingKind.RING.value:
        return RingMessage(RingKind.RING, rest.strip())
    if keyword == RingKind.TEST_RING.value:
        return RingMessage(RingKind.TEST_RING, rest.strip())
    return None


# --------------------------------------------------------------------------------------------
# cmd topic: the rule auto-buzz state is sent by the server to the device on this topic.

RULE_AUTO_BUZZ_ON = "ruleAutoBuzzOn"
RULE_AUTO_BUZZ_OFF = "ruleAutoBuzzOff"


def parse_rule_auto_buzz(payload: str) -> bool | None:
    """Returns the rule auto-buzz state for ruleAutoBuzzOn/Off, None for all other commands."""
    if payload == RULE_AUTO_BUZZ_ON:
        return True
    if payload == RULE_AUTO_BUZZ_OFF:
        return False
    return None
