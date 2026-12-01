#!/usr/bin/env python3
"""Render the Linux acceptance reports as a GitHub step summary.

Kept as a script rather than an inline heredoc because a nested heredoc inside a
YAML block scalar is indentation-sensitive: an earlier version of the macOS job
lost its closing marker that way, and the failure only surfaced after every check
had passed.

Reports are named explicitly rather than inferred from one work root, because the
Linux phases deliberately use different roots: the GUI phase owns the fixture and
the populated home, the resource phase needs a work root that does not yet exist,
and the package phase writes under its own directory.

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


def render(
    gui: Path | None,
    resource: Path | None,
    package: Path | None,
    credential: Path | None,
) -> list[str]:
    lines = ["### Linux acceptance", ""]
    for label, path in (("gui", gui), ("resource", resource), ("package", package)):
        if path is None:
            lines.append(f"**{label}**: no report path given")
            continue
        if not path.is_file():
            lines.append(f"**{label}**: no report at `{path}`")
            continue
        try:
            data = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as error:
            lines.append(f"**{label}**: unreadable report ({error.__class__.__name__})")
            continue

        checks = data.get("checks", []) or []
        status = data.get("status", "unknown")
        failed = [check for check in checks if check.get("status") == "failed"]
        lines.append(
            f"**{label}**: status={status} checks={len(checks)} failed={len(failed)}"
        )
        for check in failed:
            lines.append(f"  - FAIL {check.get('name')}: {check.get('measurement', '')}")

    if credential is not None and credential.is_file():
        lines.append(f"**credential**: {credential.read_text(encoding='utf-8').strip()}")
    else:
        lines.append("**credential**: no status recorded")

    return lines


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--gui-report")
    parser.add_argument("--resource-report")
    parser.add_argument("--package-report")
    parser.add_argument("--credential-status")
    arguments = parser.parse_args()

    def optional(raw: str | None) -> Path | None:
        return Path(raw) if raw else None

    for line in render(
        optional(arguments.gui_report),
        optional(arguments.resource_report),
        optional(arguments.package_report),
        optional(arguments.credential_status),
    ):
        print(line)
    return 0


if __name__ == "__main__":
    sys.exit(main())
