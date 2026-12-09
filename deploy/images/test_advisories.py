import json
import tempfile
import unittest
from pathlib import Path

from advisories import chrome


class ChromeReleaseTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.evidence = Path(temporary.name)
        self.profile("linux/amd64")
        self.releases("159.0.8154.58")
        self.package = {"google-chrome-stable": {"Arch": "amd64", "Version": "159.0.8154.58"}}

    def profile(self, platform):
        (self.evidence / "identity.json").write_text(json.dumps({"platform": platform}))

    def releases(self, *versions, provider="linux", channel="stable", ended=False):
        releases = []
        for version in versions:
            serving = {"endTime": "2026-01-01T00:00:00Z"} if ended else {}
            releases.append({
                "version": version,
                "name": f"chrome/platforms/{provider}/channels/{channel}/versions/{version}/releases/1",
                "serving": serving,
            })
        (self.evidence / "chrome-stable.json").write_text(json.dumps({"releases": releases}))

    def test_accepts_exact_current_linux_stable(self):
        chrome(self.evidence, self.package)

    def test_rejects_older_active_patch(self):
        self.releases("159.0.8154.58", "159.0.8154.101")
        with self.assertRaisesRegex(ValueError, "current Linux stable release"):
            chrome(self.evidence, self.package)

    def test_does_not_accept_ended_or_other_channel_releases(self):
        for settings in ({"ended": True}, {"provider": "win"}, {"channel": "beta"}):
            with self.subTest(settings=settings):
                self.releases("159.0.8154.58", **settings)
                with self.assertRaisesRegex(ValueError, "release response invalid"):
                    chrome(self.evidence, self.package)

    def test_rejects_a_package_in_an_image_for_another_platform(self):
        self.profile("linux/arm64")
        with self.assertRaisesRegex(ValueError, "image must be linux/amd64"):
            chrome(self.evidence, self.package)


if __name__ == "__main__":
    unittest.main()
