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

def render(work_root: Path, resource_work_root: Path | None = None) -> list[str]:
    # Each entry is (label, report path, display path). The resource harness needs
    # a work root that does not exist yet, so it writes outside the shared parent;
    # its report is read from wherever it actually landed rather than assumed to
    # sit beside the others.
    phases: list[tuple[str, Path, str]] = [
        ("gui", work_root / "gui-report.json", "gui-report.json"),
        ("package", work_root / "package/package-report.json", "package/package-report.json"),
    ]
    if resource_work_root is not None:
        report = resource_work_root / "resource-report.json"
        phases.insert(1, ("resource", report, str(report)))

    lines = ["### Linux acceptance", ""]
    for label, path, shown in phases:
        if not path.is_file():
            lines.append(f"**{label}**: no report at `{shown}`")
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
    parser.add_argument("--resource-work-root")
    arguments = parser.parse_args()
    resource = (
        Path(arguments.resource_work_root) if arguments.resource_work_root else None
    )
    for line in render(Path(arguments.work_root), resource):
        print(line)
    return 0


if __name__ == "__main__":
    sys.exit(main())
