#!/usr/bin/env python3
"""Render the Linux acceptance reports as a GitHub step summary.

Kept as a script rather than an inline heredoc because a nested heredoc inside a
YAML block scalar is indentation-sensitive: an earlier version of the macOS job
lost its closing marker that way, and the failure only surfaced after every check
had passed.

Every phase is reported, including one whose report is missing, so an absent
phase is visible in the summary instead of silently shrinking it. The command
always exits 0: producing the summary must never be what fails a job whose
acceptance already ran.
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import sys

# (label, path relative to --work-root)
PHASES = (
    ("gui", "gui-report.json"),
    ("resource", "resource/resource-report.json"),
    ("package", "package/package-report.json"),
)


def render(work_root: Path) -> list[str]:
    lines = ["### Linux acceptance", ""]
    for label, relative in PHASES:
        path = work_root / relative
        if not path.is_file():
            lines.append(f"**{label}**: no report at `{relative}`")
            continue
        try:
            data = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as error:
            lines.append(f"**{label}**: unreadable report ({error.__class__.__name__})")
            continue

        checks = data.get("checks", []) or []
        status = data.get("status", "unknown")
        failed = [c for c in checks if c.get("status") == "failed"]
        lines.append(
            f"**{label}**: status={status} checks={len(checks)} failed={len(failed)}"
        )
        for check in failed:
            measurement = check.get("measurement", "")
            lines.append(f"  - FAIL {check.get('name')}: {measurement}")

    credential = work_root / "credential-status.txt"
    if credential.is_file():
        lines.append(f"**credential**: {credential.read_text(encoding='utf-8').strip()}")
    else:
        lines.append("**credential**: no status recorded")

    return lines


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--work-root", required=True)
    arguments = parser.parse_args()
    for line in render(Path(arguments.work_root)):
        print(line)
    return 0


if __name__ == "__main__":
    sys.exit(main())
