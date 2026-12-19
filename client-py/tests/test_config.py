import unittest
from dataclasses import replace

from doorbell_client.config import Config


class SilentModeConfigTest(unittest.TestCase):
    def test_silent_mode_defaults_to_off(self):
        self.assertFalse(Config.from_json({}).silentMode)

    def test_silent_mode_only_on_for_true(self):
        self.assertTrue(Config.from_json({"silentMode": True}).silentMode)
        for value in (False, "true", 1, None):
            self.assertFalse(Config.from_json({"silentMode": value}).silentMode, value)

    def test_silent_mode_does_not_change_connection_settings(self):
        config = Config.default()
        self.assertEqual(config.connection_settings(), replace(config, silentMode=True).connection_settings())
        self.assertNotEqual(config.connection_settings(), replace(config, brokerAddr="other").connection_settings())


if __name__ == "__main__":
    unittest.main()
