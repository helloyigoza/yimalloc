#!/usr/bin/env python3
"""Write a machine-named Markdown record under results/.

The output file is named from the detected CPU, OS, and crate version, for
example:

    results/intel-xeon-platinum-8559c-windows-server-2022-v0.3.1.md
"""

from __future__ import annotations

import argparse
import datetime as dt
import os
import platform
import re
import subprocess
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
RESULTS = ROOT / "results"


def slug(text: str) -> str:
    text = text.lower()
    text = text.replace("(r)", "").replace("(tm)", "")
    text = re.sub(r"[^a-z0-9]+", "-", text)
    return text.strip("-")


def crate_version() -> str:
    cargo = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
    match = re.search(r'(?m)^version\s*=\s*"([^"]+)"', cargo)
    if not match:
        raise SystemExit("Cargo.toml version not found")
    return match.group(1)


def detect_cpu() -> str:
    if os.name == "nt":
        try:
            out = subprocess.check_output(
                [
                    "powershell",
                    "-NoProfile",
                    "-Command",
                    "(Get-CimInstance Win32_Processor | Select-Object -First 1 -ExpandProperty Name)",
                ],
                text=True,
                stderr=subprocess.DEVNULL,
            ).strip()
            if out:
                return out
        except (OSError, subprocess.CalledProcessError):
            pass
        return platform.processor() or "unknown-cpu"
    cpuinfo = Path("/proc/cpuinfo")
    if cpuinfo.exists():
        for line in cpuinfo.read_text(encoding="utf-8", errors="replace").splitlines():
            if line.lower().startswith("model name"):
                return line.split(":", 1)[1].strip()
    return platform.processor() or "unknown-cpu"


def detect_os() -> str:
    if os.name == "nt":
        try:
            out = subprocess.check_output(
                [
                    "powershell",
                    "-NoProfile",
                    "-Command",
                    "(Get-CimInstance Win32_OperatingSystem | Select-Object -ExpandProperty Caption)",
                ],
                text=True,
                stderr=subprocess.DEVNULL,
            ).strip()
            if out:
                return out
        except (OSError, subprocess.CalledProcessError):
            pass
        return f"Windows {platform.release()}"
    return f"{platform.system()} {platform.release()}"


def machine_filename(version: str) -> str:
    cpu = slug(detect_cpu())
    os_name = slug(detect_os())
    return f"{cpu}-{os_name}-v{version}.md"


def parse_bench_lines(log_dir: Path) -> list[str]:
    lines: list[str] = []
    if not log_dir.exists():
        return lines
    for path in sorted(log_dir.glob("*.log")):
        if path.name == "all.log":
            continue
        for raw in path.read_text(encoding="utf-8", errors="replace").splitlines():
            if raw.startswith("BENCH|"):
                lines.append(raw)
    return lines


def latest_bench_dir() -> Path | None:
    root = ROOT / "target" / "bench-results"
    if not root.exists():
        return None
    dirs = [p for p in root.iterdir() if p.is_dir()]
    if not dirs:
        return None
    return max(dirs, key=lambda p: p.stat().st_mtime)


def render(version: str, bench_lines: list[str], tests_note: str) -> str:
    now = dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    cpu = detect_cpu()
    os_name = detect_os()
    body = [
        f"# {cpu} / {os_name} / v{version}",
        "",
        "Bu sonuçlar verildi. This file is the machine-named measurement record",
        f"for `{cpu}` running `{os_name}` on yimalloc `v{version}`.",
        "",
        "## Host",
        "",
        f"- Captured (UTC): `{now}`",
        f"- CPU: `{cpu}`",
        f"- Logical CPUs: `{os.cpu_count()}`",
        f"- OS: `{os_name}`",
        f"- Python: `{platform.python_version()}`",
        f"- rustc: `{subprocess.check_output(['rustc', '--version'], text=True).strip()}`",
        "",
        "## Tests",
        "",
        tests_note,
        "",
        "## Benchmarks",
        "",
    ]
    if bench_lines:
        body.append("Machine-readable `BENCH|` rows from the latest run:")
        body.append("")
        body.append("```")
        body.extend(bench_lines)
        body.append("```")
    else:
        body.append("No `BENCH|` rows were found for this capture.")
    body.append("")
    return "\n".join(body)


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--bench-dir", type=Path, default=None)
    parser.add_argument(
        "--tests-note",
        default="Windows native test run completed on this host; see TEST_RESULTS.md.",
    )
    args = parser.parse_args()

    version = crate_version()
    bench_dir = args.bench_dir or latest_bench_dir()
    lines = parse_bench_lines(bench_dir) if bench_dir else []
    RESULTS.mkdir(exist_ok=True)
    out = RESULTS / machine_filename(version)
    out.write_text(render(version, lines, args.tests_note), encoding="utf-8", newline="\n")
    print(out)


if __name__ == "__main__":
    main()
