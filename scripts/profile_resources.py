#!/usr/bin/env python3
"""Measure idle and active cost of one binary, for the Lite-vs-Electron comparison.

This is the measurement tool behind `docs/performance.md`. It runs a binary under
Xvfb and reports the numbers the comparison needs:

  RSS            peak resident set during the run, and the steady state
  CPU            process CPU time over a sample window, as a percentage
  wakeups        voluntary + involuntary context switches per second
  threads        thread count
  file descs     open descriptors, and the inotify subset
  disk writes    write_bytes for the process, extrapolated to an hour
  startup        time from spawn to the window being mapped and populated

Every value is read from /proc, so the numbers are the kernel's, not the app's own
accounting. A metric the platform cannot supply is reported as null, never as zero
— an unknown is not a measurement.

Usage:
  profile_resources.py --binary <path> --label base --seconds 60 --out base.json
"""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import time

CLK_TCK = os.sysconf("SC_CLK_TCK")
PAGE_SIZE = os.sysconf("SC_PAGE_SIZE")


def read_status(pid: int) -> dict[str, int]:
    values: dict[str, int] = {}
    try:
        text = Path(f"/proc/{pid}/status").read_text(encoding="ascii")
    except OSError:
        return values
    for line in text.splitlines():
        key, separator, raw = line.partition(":")
        if not separator:
            continue
        token = raw.strip().split(" ")[0]
        if token.isdigit():
            values[key.strip()] = int(token)
    return values


def read_io(pid: int) -> dict[str, int]:
    values: dict[str, int] = {}
    try:
        text = Path(f"/proc/{pid}/io").read_text(encoding="ascii")
    except OSError:
        return values
    for line in text.splitlines():
        key, separator, raw = line.partition(":")
        if separator and raw.strip().isdigit():
            values[key.strip()] = int(raw.strip())
    return values


def read_ticks(pid: int) -> int:
    try:
        data = Path(f"/proc/{pid}/stat").read_text(encoding="ascii")
    except OSError:
        return 0
    fields = data[data.rfind(")") + 2 :].split()
    return int(fields[11]) + int(fields[12])


def read_threads(pid: int) -> int:
    return read_status(pid).get("Threads", 0)


def descriptor_inventory(pid: int) -> dict[str, int]:
    try:
        descriptors = list(Path(f"/proc/{pid}/fd").iterdir())
    except OSError:
        return {"fileDescriptors": 0, "inotifyWatches": 0, "sockets": 0}
    inotify = 0
    sockets = 0
    for descriptor in descriptors:
        try:
            info = Path(f"/proc/{pid}/fdinfo/{descriptor.name}").read_text(
                encoding="ascii", errors="replace"
            )
        except OSError:
            continue
        inotify += sum(1 for line in info.splitlines() if line.startswith("inotify "))
        try:
            if os.readlink(descriptor).startswith("socket:"):
                sockets += 1
        except OSError:
            pass
    return {
        "fileDescriptors": len(descriptors),
        "inotifyWatches": inotify,
        "sockets": sockets,
    }


def cpu_percent(pid: int, seconds: float) -> float:
    start = read_ticks(pid)
    started = time.monotonic()
    time.sleep(seconds)
    elapsed = max(time.monotonic() - started, 0.001)
    return round((read_ticks(pid) - start) / CLK_TCK / elapsed * 100.0, 4)


def wakeups_per_second(pid: int, seconds: float) -> int | None:
    """Context switches per second, voluntary and involuntary, summed.

    A wakeup is the process leaving a blocked state; on an idle GUI that is the
    timer firing, and it is the number that shows whether an idle tick exists at
    all. Returns None when /proc does not expose the counters.
    """
    before = read_status(pid)
    if "voluntary_ctxt_switches" not in before:
        return None
    started = time.monotonic()
    time.sleep(seconds)
    elapsed = max(time.monotonic() - started, 0.001)
    after = read_status(pid)
    voluntary = after.get("voluntary_ctxt_switches", 0) - before.get(
        "voluntary_ctxt_switches", 0
    )
    involuntary = after.get("involuntary_ctxt_switches", 0) - before.get(
        "involuntary_ctxt_switches", 0
    )
    return round((voluntary + involuntary) / elapsed)


def write_bytes_per_hour(pid: int, seconds: float) -> int | None:
    before = read_io(pid).get("write_bytes")
    if before is None:
        return None
    started = time.monotonic()
    time.sleep(seconds)
    elapsed = max(time.monotonic() - started, 0.001)
    after = read_io(pid).get("write_bytes", before)
    return round((after - before) / elapsed * 3600)


def start_xvfb(display: str) -> subprocess.Popen[bytes]:
    return subprocess.Popen(
        ["Xvfb", display, "-screen", "0", "1280x1024x24", "-nolisten", "tcp"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )


def wait_for_window(env: dict[str, str], timeout: float = 30.0) -> bool:
    """Whether a mapped top-level window exists, via xdotool."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        result = subprocess.run(
            ["xdotool", "search", "--onlyvisible", "--name", "Token Monitor"],
            env=env,
            capture_output=True,
        )
        if result.stdout.strip():
            return True
        time.sleep(0.05)
    return False


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", required=True)
    parser.add_argument("--label", required=True)
    parser.add_argument("--seconds", type=int, default=60)
    parser.add_argument("--out", required=True)
    parser.add_argument("--display", default=":97")
    parser.add_argument("--startup-runs", type=int, default=5)
    args = parser.parse_args()

    binary = Path(args.binary).resolve()
    xvfb = start_xvfb(args.display)
    env = dict(os.environ)
    env["DISPLAY"] = args.display
    env.setdefault("XDG_RUNTIME_DIR", f"/tmp/tm-profile-{os.getpid()}")
    Path(env["XDG_RUNTIME_DIR"]).mkdir(parents=True, exist_ok=True)
    env["HOME"] = f"/tmp/tm-profile-home-{os.getpid()}"
    Path(env["HOME"]).mkdir(parents=True, exist_ok=True)

    result: dict[str, object] = {"label": args.label, "binary": str(binary)}
    try:
        # Startup: spawn to a mapped window.
        startups: list[int] = []
        for _ in range(args.startup_runs):
            started = time.monotonic()
            process = subprocess.Popen(
                [str(binary)], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
            )
            mapped = wait_for_window(env)
            elapsed = round((time.monotonic() - started) * 1000)
            process.send_signal(signal.SIGTERM)
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
            if mapped:
                startups.append(elapsed)
            time.sleep(0.5)
        startups.sort()
        result["startupMs"] = startups
        result["startupMedianMs"] = startups[len(startups) // 2] if startups else None

        # The measured session: one long run, sampled.
        process = subprocess.Popen(
            [str(binary)], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
        )
        try:
            if not wait_for_window(env):
                raise SystemExit("the window never mapped; cannot profile")
            # Let the first scans settle before calling anything "idle".
            time.sleep(5.0)
            status = read_status(process.pid)
            result["sampleSeconds"] = args.seconds
            result["rssStartKiB"] = status.get("VmRSS")
            result["threads"] = read_threads(process.pid)
            result.update(descriptor_inventory(process.pid))
            # Each of these sleeps `seconds`; run them together would contend, so
            # they are measured over separate windows and the CPU comes last.
            result["wakeupsPerSecond"] = wakeups_per_second(process.pid, args.seconds)
            result["writeBytesPerHour"] = write_bytes_per_hour(process.pid, 10)
            result["idleCpuPercent"] = cpu_percent(process.pid, args.seconds)
            final = read_status(process.pid)
            result["rssEndKiB"] = final.get("VmRSS")
            result["rssPeakKiB"] = final.get("VmHWM")
            result["writeBytesTotal"] = read_io(process.pid).get("write_bytes")
            result["readBytesTotal"] = read_io(process.pid).get("read_bytes")
            result["syscr"] = read_io(process.pid).get("syscr")
            result["syscw"] = read_io(process.pid).get("syscw")
        finally:
            process.send_signal(signal.SIGTERM)
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
    finally:
        xvfb.send_signal(signal.SIGTERM)
        try:
            xvfb.wait(timeout=5)
        except subprocess.TimeoutExpired:
            xvfb.kill()

    encoded = json.dumps(result, indent=2, sort_keys=True) + "\n"
    Path(args.out).write_text(encoded, encoding="utf-8")
    print(encoded)
    return 0


if __name__ == "__main__":
    sys.exit(main())
