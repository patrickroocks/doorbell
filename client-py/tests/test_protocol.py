import unittest

from doorbell_client.protocol import (
    Command,
    RingKind,
    is_multi_response_line,
    is_start_time,
    parse_ring_message,
    parse_rule_auto_buzz,
)


class StartTimeTest(unittest.TestCase):
    def test_ntp_time_and_fallback_are_start_times(self):
        self.assertTrue(is_start_time("2026-06-04 09:12:03"))
        self.assertTrue(is_start_time("(No NTP time, seconds since device start: 12)"))

    def test_other_responses_are_no_start_times(self):
        for payload in ("autoBuzzOff", "autoBuzzOn", "pong", "buzzAck", "false", "2026-06-04 09:12:03 ring"):
            self.assertFalse(is_start_time(payload), payload)


class CommandMatcherTest(unittest.TestCase):
    def test_get_start_time_only_accepts_timestamps(self):
        self.assertFalse(Command.GET_START_TIME.matches_single_response("autoBuzzOff"))
        self.assertTrue(Command.GET_START_TIME.matches_single_response("2026-06-04 09:12:03"))

    def test_get_auto_buzz_only_accepts_auto_buzz_state(self):
        self.assertTrue(Command.GET_AUTO_BUZZ.matches_single_response("autoBuzzOn"))
        self.assertTrue(Command.GET_AUTO_BUZZ.matches_single_response("autoBuzzOff"))
        self.assertFalse(Command.GET_AUTO_BUZZ.matches_single_response("2026-06-04 09:12:03"))
        self.assertFalse(Command.GET_AUTO_BUZZ.matches_single_response("pong"))

    def test_fire_and_forget_commands(self):
        for cmd in (Command.AUTO_BUZZ_ON, Command.AUTO_BUZZ_OFF, Command.ACK_RING, Command.TEST_RING, Command.GET_RULE_AUTO_BUZZ):
            self.assertFalse(cmd.needs_response, cmd)

    def test_multi_response_lines_skip_foreign_answers(self):
        self.assertTrue(is_multi_response_line("2026-06-04 14:30:11 ring"))
        self.assertTrue(is_multi_response_line("[dummy raw data]"))
        for foreign in ("pong", "buzzAck", "autoBuzzOn", "autoBuzzOff", "ackReboot", "2026-06-04 09:12:03", "endMultiResponse"):
            self.assertFalse(is_multi_response_line(foreign), foreign)


class RingMessageTest(unittest.TestCase):
    def test_parse(self):
        self.assertEqual(parse_ring_message("ring 2026-06-04 14:30:11").kind, RingKind.RING)
        self.assertEqual(parse_ring_message("ring 2026-06-04 14:30:11").info, "2026-06-04 14:30:11")
        self.assertEqual(parse_ring_message("ring auto buzz, 2026-06-04 14:31:42").info, "auto buzz, 2026-06-04 14:31:42")
        self.assertEqual(parse_ring_message("testRing 2026-06-04 14:35:00").kind, RingKind.TEST_RING)
        self.assertEqual(parse_ring_message("ackRing").kind, RingKind.ACK_RING)
        self.assertEqual(parse_ring_message("deviceBuzz").kind, RingKind.DEVICE_BUZZ)
        self.assertEqual(parse_ring_message("autoBuzzOn").kind, RingKind.AUTO_BUZZ_ON)
        self.assertIsNone(parse_ring_message("ringing"))

    def test_rule_auto_buzz(self):
        self.assertTrue(parse_rule_auto_buzz("ruleAutoBuzzOn"))
        self.assertFalse(parse_rule_auto_buzz("ruleAutoBuzzOff"))
        self.assertIsNone(parse_rule_auto_buzz("ping"))


if __name__ == "__main__":
    unittest.main()
