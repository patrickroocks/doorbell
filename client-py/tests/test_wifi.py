import unittest

from doorbell_client.wifi import _parse_nmcli, wifi_check_needed


class WifiTest(unittest.TestCase):
    def test_match_all_patterns_need_no_check(self):
        for pattern in ("", ".*", " .* "):
            self.assertFalse(wifi_check_needed(pattern), repr(pattern))
        self.assertTrue(wifi_check_needed("Home.*"))

    def test_parse_nmcli(self):
        out = "no:Neighbour\nyes:Home\\:5G\nno:\n"
        self.assertEqual(_parse_nmcli(out), "Home:5G")
        self.assertEqual(_parse_nmcli("no:Neighbour\n"), "")
        self.assertEqual(_parse_nmcli(""), "")


if __name__ == "__main__":
    unittest.main()
