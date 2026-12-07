"""Gate stable releases on the accepted migrate-or-freeze successor to ADR-0055."""

import argparse
from pathlib import Path
import re
import sys


NUMBER = r"(?:0|[1-9][0-9]*)"
PRERELEASE_ID = rf"(?:{NUMBER}|[0-9A-Za-z-]*[A-Za-z-][0-9A-Za-z-]*)"
VERSION = re.compile(
    rf"v{NUMBER}\.{NUMBER}\.{NUMBER}"
    rf"(?:-(?P<prerelease>{PRERELEASE_ID}(?:\.{PRERELEASE_ID})*))?"
    r"(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?"
)


def layout_decision(adr: Path) -> str | None:
    """Read the repo's plain top-level front matter fields, ignoring Markdown prose."""
    lines = adr.read_text(encoding="utf-8-sig").splitlines()
    if not lines or lines[0] != "---" or "---" not in lines[1:]:
        return None

    fields = {}
    for line in lines[1:lines.index("---", 1)]:
        key, separator, value = line.partition(":")
        if separator and key in ("status", "supersedes", "layout-decision"):
            if key in fields:
                return None
            fields[key] = value.strip().lower()

    if fields.get("status") == "accepted" and fields.get("supersedes") == "adr-0055":
        outcome = fields.get("layout-decision")
        if outcome in ("migrate", "freeze"):
            return outcome
    return None


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tag", help="release tag or refs/tags/ ref")
    parser.add_argument("adr_dir", type=Path, help="directory containing the numbered ADRs")
    args = parser.parse_args()

    tag = args.tag.removeprefix("refs/tags/")
    version = VERSION.fullmatch(tag)
    if not version:
        print(f"Invalid release tag {args.tag!r}. Expected vMAJOR.MINOR.PATCH "
              "with optional SemVer suffixes.", file=sys.stderr)
        return 1
    if version["prerelease"]:
        print(f"{tag}: the layout ADR gate applies only to non-prerelease tags.")
        return 0

    for adr in sorted(args.adr_dir.glob("[0-9][0-9][0-9][0-9]-*.md")):
        if adr.name.startswith("0055-"):
            continue
        decision = layout_decision(adr)
        if decision:
            print(f"{tag}: {adr.name} records the accepted layout decision ({decision}).")
            return 0
    print(
        f"{tag} requires an accepted layout decision in {args.adr_dir} superseding ADR-0055. "
        "See docs/STORAGE.md for the migrate-or-freeze ADR fields.", file=sys.stderr,
    )
    return 1


if __name__ == "__main__":
    sys.exit(main())
