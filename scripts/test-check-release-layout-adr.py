"""Exercise the release gate through the CLI used by the workflow."""

from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest


SCRIPT = Path(__file__).resolve().with_name("check-release-layout-adr.py")
REPO_ADRS = SCRIPT.parents[1] / "docs" / "adr"
DECISION = "9999-layout-before-first-release.md"


class ReleaseGateTests(unittest.TestCase):
    def setUp(self):
        tmp = TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.adrs = Path(tmp.name)

    def gate(self, tag, directory, code, message):
        result = subprocess.run(
            [sys.executable, str(SCRIPT), tag, str(directory)],
            capture_output=True, text=True, check=False,
        )
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, code, output)
        self.assertIn(message, output)

    def decision(self, status="Accepted", outcome="freeze", supersedes="ADR-0055", name=DECISION):
        (self.adrs / name).write_text(
            f"---\nstatus: {status}\nsupersedes: {supersedes}\nlayout-decision: {outcome}\n---\n"
            "# ADR-9999: Layout before first release\n", encoding="utf-8",
        )

    def test_current_repository_stable_releases_are_blocked(self):
        # Change this live expectation to the successor ADR's name when it is accepted.
        for tag in ("v0.1.0", "v1.0.0"):
            with self.subTest(tag=tag):
                self.gate(tag, REPO_ADRS, 1, "requires an accepted layout decision")

    def test_prereleases(self):
        for tag in ("v0.1.0-rc.2", "refs/tags/v1.0.0-rc.1", "v1.2.3-beta.1+build"):
            with self.subTest(tag=tag):
                self.gate(tag, REPO_ADRS, 0, "applies only to non-prerelease tags")

    def test_stable_build_metadata_is_still_gated(self):
        self.gate("refs/tags/v1.0.0+build-rc.1", self.adrs, 1, "requires an accepted layout decision")

    def test_accepted_migration_and_freeze(self):
        for outcome in ("migrate", "freeze"):
            with self.subTest(outcome=outcome):
                self.decision(status="accepted", outcome=outcome)
                self.gate("refs/tags/v1.0.0", self.adrs, 0, DECISION)

    def test_unaccepted_decisions(self):
        for status in ("Proposed", "Draft", "Rejected", "Superseded"):
            with self.subTest(status=status):
                self.decision(status=status)
                self.gate("v1.0.0", self.adrs, 1, "requires an accepted layout decision")

    def test_accepted_deferral_or_unrelated_decision_is_insufficient(self):
        for outcome, source in (("defer", "ADR-0055"), ("freeze", "ADR-0056")):
            with self.subTest(outcome=outcome, source=source):
                self.decision(outcome=outcome, supersedes=source)
                self.gate("v1.0.0", self.adrs, 1, "requires an accepted layout decision")

    def test_adr_0055_cannot_close_itself(self):
        self.decision(name="0055-decide-the-on-disk-layout-before-the-first-release.md")
        self.gate("v1.0.0", self.adrs, 1, "requires an accepted layout decision")

    def test_markdown_body_cannot_supply_status(self):
        self.decision(status="Proposed")
        with (self.adrs / DECISION).open("a", encoding="utf-8") as adr:
            adr.write("\n```yaml\nstatus: accepted\n```\n")
        self.gate("v1.0.0", self.adrs, 1, "requires an accepted layout decision")

    def test_malformed_v_tags_do_not_bypass_the_gate(self):
        for tag in ("v-rc", "v1.0.0-", "v1.0.0-rc..2", "refs/heads/v1.0.0-rc.1"):
            with self.subTest(tag=tag):
                self.gate(tag, self.adrs, 1, "Invalid release tag")


if __name__ == "__main__":
    unittest.main()
