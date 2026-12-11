import unittest

from doorbell_client.commands import COMMAND_TIMEOUT_S, CommandQueue, ResultKind
from doorbell_client.protocol import Command


class Harness:
    def __init__(self, connected=True):
        self.connected = connected
        self.published = []
        self.results = []
        self.queue = CommandQueue(self.published.append, lambda cmd: self.connected, self.results.append)


class CommandQueueTest(unittest.TestCase):
    def test_foreign_auto_buzz_answer_is_not_taken_as_start_time(self):
        # The bug of the Qt client: the server's getAutoBuzz answer arrived while waiting for getStartTime.
        h = Harness()
        got = []
        h.queue.send(Command.GET_START_TIME, got.append)
        h.queue.tick(0.0)
        self.assertEqual(h.published, [Command.GET_START_TIME])

        self.assertFalse(h.queue.handle_response("autoBuzzOff", 0.1))
        self.assertEqual(got, [])
        self.assertEqual(h.queue.waiting_for, Command.GET_START_TIME)

        self.assertTrue(h.queue.handle_response("2026-06-04 09:12:03", 0.2))
        self.assertEqual(len(got), 1)
        self.assertTrue(got[0].ok)
        self.assertEqual(got[0].text, "2026-06-04 09:12:03")
        self.assertTrue(h.queue.is_idle)

    def test_commands_are_serialized(self):
        h = Harness()
        h.queue.send(Command.PING)
        h.queue.send(Command.GET_AUTO_BUZZ)
        h.queue.tick(0.0)
        h.queue.tick(0.1)
        self.assertEqual(h.published, [Command.PING])
        h.queue.handle_response("pong", 0.2)
        h.queue.tick(0.3)
        self.assertEqual(h.published, [Command.PING, Command.GET_AUTO_BUZZ])

    def test_multi_response_skips_foreign_answers(self):
        h = Harness()
        got = []
        h.queue.send(Command.GET_ACTION_LOG, got.append)
        h.queue.tick(0.0)
        for line in ("2026-06-04 14:30:11 ring", "pong", "2026-06-04 09:12:03", "2026-06-04 14:30:14 buzz (manual)"):
            h.queue.handle_response(line, 1.0)
        h.queue.handle_response("endMultiResponse", 1.0)
        self.assertEqual(got[0].text, "2026-06-04 14:30:11 ring\n2026-06-04 14:30:14 buzz (manual)")

    def test_multi_response_lines_extend_timeout(self):
        h = Harness()
        got = []
        h.queue.send(Command.GET_RAW_DATA, got.append)
        h.queue.tick(0.0)
        h.queue.handle_response("line", COMMAND_TIMEOUT_S - 1)
        h.queue.tick(COMMAND_TIMEOUT_S + 1)
        self.assertEqual(got, [])
        h.queue.handle_response("endMultiResponse", COMMAND_TIMEOUT_S + 2)
        self.assertEqual(got[0].text, "line")

    def test_empty_multi_response(self):
        h = Harness()
        got = []
        h.queue.send(Command.GET_ACTION_LOG, got.append)
        h.queue.tick(0.0)
        h.queue.handle_response("endMultiResponse", 0.1)
        self.assertTrue(got[0].ok)
        self.assertEqual(got[0].text, "")

    def test_timeout(self):
        h = Harness()
        got = []
        h.queue.send(Command.PING, got.append)
        h.queue.tick(0.0)
        h.queue.tick(COMMAND_TIMEOUT_S - 0.1)
        self.assertEqual(got, [])
        h.queue.tick(COMMAND_TIMEOUT_S)
        self.assertEqual(got[0].kind, ResultKind.TIMEOUT)
        self.assertEqual(h.results[0].kind, ResultKind.TIMEOUT)
        self.assertTrue(h.queue.is_idle)

    def test_fire_and_forget_does_not_wait(self):
        h = Harness()
        h.queue.send(Command.GET_RULE_AUTO_BUZZ)
        h.queue.send(Command.PING)
        h.queue.tick(0.0)
        self.assertTrue(h.queue.is_idle)
        self.assertEqual(h.results[0].kind, ResultKind.OK)
        h.queue.tick(0.1)
        self.assertEqual(h.published, [Command.GET_RULE_AUTO_BUZZ, Command.PING])

    def test_not_connected(self):
        h = Harness(connected=False)
        got = []
        h.queue.send(Command.GET_START_TIME, got.append)
        h.queue.tick(0.0)
        self.assertEqual(h.published, [])
        self.assertEqual(got[0].kind, ResultKind.NOT_CONNECTED)
        self.assertEqual(got[0].display_text(), "[Not connected]")

    def test_response_without_pending_command_is_ignored(self):
        h = Harness()
        self.assertFalse(h.queue.handle_response("pong", 0.0))


if __name__ == "__main__":
    unittest.main()
