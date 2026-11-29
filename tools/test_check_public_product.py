import json
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

from tools import check_public_product as c

TAGS = ["v0.0.4", "v0.0.5"]


def fixture(test: unittest.TestCase) -> Path:
    tmp = Path(tempfile.mkdtemp())
    test.addCleanup(shutil.rmtree, tmp, ignore_errors=True)
    for rel in ("public-product.json", "site/public-surface.json", "README.md", "Cargo.toml"):
        (tmp / rel).parent.mkdir(parents=True, exist_ok=True)
        shutil.copy(c.ROOT / rel, tmp / rel)
    return tmp


def edit(tmp: Path, **changes) -> None:
    p = tmp / "public-product.json"
    data = json.loads(p.read_text())
    data.update(changes)
    p.write_text(json.dumps(data))


class PublicProduct(unittest.TestCase):
    def test_repository_is_consistent(self):
        self.assertEqual(c.check(c.ROOT, c.release_tags(c.ROOT)), [])

    def test_release_tags_sort_numerically_and_skip_other_tags(self):
        tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, tmp, ignore_errors=True)
        git = ["git", "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false", "-c", "user.name=t", "-c", "user.email=t@t"]
        subprocess.run(["git", "init", "-q"], cwd=tmp, check=True)
        subprocess.run([*git, "commit", "-q", "--allow-empty", "-m", "x"], cwd=tmp, check=True)
        for t in ["v0.0.9", "v0.0.10", "v0.0.8-rc.1", "archive-v0.0.1"]:
            subprocess.run([*git, "tag", t], cwd=tmp, check=True)
        self.assertEqual(c.release_tags(tmp), ["v0.0.9", "v0.0.10"])

    def test_stale_tag_is_caught(self):
        tmp = fixture(self)
        edit(tmp, latest_published_tag="v0.0.4")
        self.assertTrue(any(p.startswith("latest_published_tag 'v0.0.4' differs") for p in c.check(tmp, TAGS)))

    def test_invalid_maturity_is_caught(self):
        tmp = fixture(self)
        edit(tmp, maturity="stable")
        self.assertTrue(any("maturity 'stable'" in p for p in c.check(tmp, ["v0.0.5"])))

    def test_canonical_url_drift_is_caught(self):
        tmp = fixture(self)
        edit(tmp, canonical_url="https://example.com")
        self.assertTrue(any(p.startswith("canonical_url") for p in c.check(tmp, ["v0.0.5"])))

    def test_readme_without_preview_status_is_caught(self):
        tmp = fixture(self)
        r = tmp / "README.md"
        r.write_text(r.read_text().replace("Cooperative Preview", "Generally Available"))
        self.assertTrue(any("Cooperative Preview" in p for p in c.check(tmp, ["v0.0.5"])))

    def test_no_tags_means_tag_must_be_null(self):
        tmp = fixture(self)
        self.assertTrue(any("newest tag None" in p for p in c.check(tmp, [])))
        edit(tmp, latest_published_tag=None)
        self.assertEqual(c.check(tmp, []), [])

    def test_fenced_heading_is_not_the_title(self):
        tmp = fixture(self)
        r = tmp / "README.md"
        r.write_text("```\n# Fake\n```\n" + r.read_text())
        self.assertEqual(c.check(tmp, ["v0.0.5"]), [])

    def test_wrong_name_is_caught(self):
        tmp = fixture(self)
        edit(tmp, name="Libra")
        self.assertTrue(any(p.startswith("name 'Libra'") for p in c.check(tmp, ["v0.0.5"])))

    def test_wrong_github_url_is_caught(self):
        tmp = fixture(self)
        edit(tmp, github_url="https://github.com/horonomy/other")
        self.assertTrue(any("github_url" in p for p in c.check(tmp, ["v0.0.5"])))

    def test_docs_url_drift_is_caught(self):
        tmp = fixture(self)
        edit(tmp, docs_url="https://libra.horonom.com/guide/")
        self.assertTrue(any("docs_url" in p for p in c.check(tmp, ["v0.0.5"])))

    def test_missing_field_is_caught(self):
        tmp = fixture(self)
        p = tmp / "public-product.json"
        data = json.loads(p.read_text())
        del data["maturity"]
        p.write_text(json.dumps(data))
        self.assertEqual(c.check(tmp, []), ["public-product.json is missing maturity"])


if __name__ == "__main__":
    unittest.main()
