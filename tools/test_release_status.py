import unittest
from tools.check_release_status import findings

TAGS = ["v0.0.4", "v0.0.5"]


class ReleaseStatusTests(unittest.TestCase):
    def test_stale_latest_is_flagged(self):
        self.assertTrue(findings("The latest published release is v0.0.4.", TAGS))

    def test_markdown_emphasis_is_handled(self):
        self.assertEqual(findings("The latest *published* release is **v0.0.5** (tag).", TAGS), [])

    def test_candidate_for_an_existing_tag_is_flagged(self):
        self.assertTrue(findings("(v0.0.5 candidate, not in v0.0.4)", TAGS))

    def test_candidate_for_a_future_tag_is_allowed(self):
        self.assertEqual(findings("(v0.0.6 candidate)", TAGS), [])


if __name__ == "__main__":
    unittest.main()
