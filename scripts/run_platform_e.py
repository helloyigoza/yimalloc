#!/usr/bin/env python3
"""Platform E protocol runner (stdlib-only Python 3).

Orchestrates N-process interleaved runs of allocator variants with Latin-square
rotation across rounds, CPU pinning via `taskset`, and exclusive per-process
locking via `fcntl.flock` on `/tmp/yi-bench-exclusive.lock` (released between
process runs, never held during compilation).

Output layout (default root: `target/bench-results/<run_name>`):
  env.txt                                     machine/git/THP/toolchain metadata
  manifest.json                               variant commands, pinning, timing
  <variant>/proc_<i>.log                      raw stdout+stderr of process i
  <variant>.log -> <variant>/proc_<i>...       (no symlinks needed; logs per dir)
  report.md                                   Markdown summary from tools/bench_compare.py

Usage:
  python3 scripts/run_platform_e.py --name demo \
      --variants yimalloc="./target/release/bench" system="./target/release/bench_sys" \
      --procs 5 --cpu 0

  python3 scripts/run_platform_e.py --name mt_demo --cpus 0-3,4-7 --procs 3 \
      --variant a="cmd1" --variant b="cmd2"

  python3 scripts/run_platform_e.py --config run_plan.json --name from_cfg
  (JSON config keys: name, procs, cpu, cpus (list of strings), rounds_rotate (bool),
   variants: {name: cmd_string} or [{name, cmd}], baseline, extra_env: {K: V})

Note on arguments: `--variants name=cmd` and `--variant name=cmd` both append one
`name=command` pair; command strings are executed via `/bin/sh -c` after `taskset`.
"""

from __future__ import annotations

import argparse
import datetime
import fcntl
import json
import os
import re
import shlex
import subprocess
import sys
import time
from pathlib import Path
from typing import Dict, List, Optional, Sequence, Tuple

REPO_ROOT = Path(__file__).resolve().parent.parent
LOCK_PATH = "/tmp/yi-bench-exclusive.lock"
SAFE_NAME_RE = re.compile(r"[^A-Za-z0-9_.-]+")


def safe_name(s: str) -> str:
    return SAFE_NAME_RE.sub("_", s).strip("_") or "variant"


def _capture(cmd: Sequence[str]) -> str:
    try:
        p = subprocess.run(cmd, capture_output=True, text=True, timeout=20, check=False)
        return (p.stdout or "") + (p.stderr or "")
    except Exception as e:  # pragma: no cover - defensive env capture
        return f"<failed to run {cmd}: {e}>\n"


def collect_env(repo_root: Path) -> str:
    parts: List[str] = []
    parts.append(f"date_utc={datetime.datetime.now(datetime.timezone.utc).isoformat()}")
    parts.append("=== uname -a ===\n" + _capture(["uname", "-a"]))
    parts.append("=== lscpu ===\n" + _capture(["lscpu"]))
    parts.append("=== ldd --version ===\n" + _capture(["ldd", "--version"]))
    parts.append("=== rustc --version ===\n" + _capture(["rustc", "--version"]))
    parts.append("=== cargo --version ===\n" + _capture(["cargo", "--version"]))
    parts.append("=== THP ===\n")
    for f in (
        "/sys/kernel/mm/transparent_hugepage/enabled",
        "/sys/kernel/mm/transparent_hugepage/defrag",
    ):
        try:
            parts.append(f"{f}: {Path(f).read_text().strip()}\n")
        except OSError as e:
            parts.append(f"{f}: <unreadable: {e}>\n")
    parts.append("=== git ===\n")
    parts.append("rev: " + _capture(["git", "-C", str(repo_root), "rev-parse", "HEAD"]))
    parts.append("branch: " + _capture(["git", "-C", str(repo_root), "rev-parse", "--abbrev-ref", "HEAD"]))
    parts.append("status --short:\n" + _capture(["git", "-C", str(repo_root), "status", "--short"]))
    return "\n".join(parts)


def normalize_cpus(cpus: Sequence[str], default_cpu: str) -> List[str]:
    if cpus:
        return list(cpus)
    return [default_cpu]


def run_one_process(
    cmd: str,
    pin: str,
    log_path: Path,
    lock_path: str = LOCK_PATH,
    extra_env: Optional[Dict[str, str]] = None,
    timeout_s: Optional[float] = None,
) -> Tuple[int, float]:
    """Run a single timed process under flock + taskset. Returns (rc, wall_s)."""
    full_cmd = ["taskset", "-c", pin, "/bin/sh", "-c", cmd]
    env = os.environ.copy()
    if extra_env:
        env.update(extra_env)
    log_path.parent.mkdir(parents=True, exist_ok=True)
    start = time.monotonic()
    with open(lock_path, "w") as lock_f:
        fcntl.flock(lock_f.fileno(), fcntl.LOCK_EX)
        try:
            with open(log_path, "w", encoding="utf-8") as lf:
                lf.write(f"# cmd={shlex.join(full_cmd)}\n")
                lf.flush()
                try:
                    proc = subprocess.run(
                        full_cmd,
                        stdout=lf,
                        stderr=subprocess.STDOUT,
                        env=env,
                        cwd=str(REPO_ROOT),
                        timeout=timeout_s,
                        check=False,
                    )
                    rc = proc.returncode
                except subprocess.TimeoutExpired:
                    lf.write(f"\n# TIMEOUT after {timeout_s}s\n")
                    rc = 124
            wall = time.monotonic() - start
        finally:
            fcntl.flock(lock_f.fileno(), fcntl.LOCK_UN)
    with open(log_path, "a", encoding="utf-8") as lf:
        lf.write(f"\n# exit_code={rc} wall_s={wall:.4f}\n")
    return rc, wall


def latin_square_order(n: int, procs: int) -> List[int]:
    """Order of variant indices for one proc round."""
    return [(procs + j) % n for j in range(n)]


def parse_variant_args(items: Sequence[str]) -> Dict[str, str]:
    out: Dict[str, str] = {}
    for item in items:
        if "=" not in item:
            raise SystemExit(f"Expected name=command, got: {item!r}")
        name, cmd = item.split("=", 1)
        name = name.strip()
        if not name or not cmd.strip():
            raise SystemExit(f"Invalid variant spec: {item!r}")
        out[name] = cmd
    return out


def run_plan(
    variants: Dict[str, str],
    procs: int,
    pins: Sequence[str],
    run_name: str,
    out_root: Path,
    baseline: Optional[str] = None,
    extra_env: Optional[Dict[str, str]] = None,
    timeout_s: Optional[float] = None,
    write_report: bool = True,
) -> Path:
    names = list(variants.keys())
    n = len(names)
    run_dir = out_root / safe_name(run_name)
    run_dir.mkdir(parents=True, exist_ok=True)

    (run_dir / "env.txt").write_text(collect_env(REPO_ROOT), encoding="utf-8")
    manifest = {
        "name": run_name,
        "procs": procs,
        "pins": list(pins),
        "variants": variants,
        "baseline": baseline,
        "extra_env": extra_env or {},
        "started_utc": datetime.datetime.now(datetime.timezone.utc).isoformat(),
    }
    (run_dir / "manifest.json").write_text(json.dumps(manifest, indent=2), encoding="utf-8")

    timings: Dict[str, List[float]] = {k: [] for k in names}
    failures: List[Tuple[str, int, int]] = []
    for p in range(procs):
        pin = pins[p % len(pins)]
        order = latin_square_order(n, p)
        for idx in order:
            vname = names[idx]
            vdir = run_dir / safe_name(vname)
            log_path = vdir / f"proc_{p + 1}.log"
            t0 = time.time()
            rc, wall = run_one_process(
                variants[vname], pin, log_path,
                extra_env=extra_env, timeout_s=timeout_s,
            )
            timings[vname].append(wall)
            status = "OK" if rc == 0 else f"FAIL(rc={rc})"
            print(f"[round {p + 1}/{procs}] {vname} pin={pin} {status} {wall:.2f}s -> {log_path}", flush=True)
            if rc != 0:
                failures.append((vname, p + 1, rc))
            _ = t0

    manifest["finished_utc"] = datetime.datetime.now(datetime.timezone.utc).isoformat()
    manifest["wall_seconds_by_variant"] = timings
    manifest["failures"] = failures
    (run_dir / "manifest.json").write_text(json.dumps(manifest, indent=2), encoding="utf-8")

    if write_report:
        report_path = run_dir / "report.md"
        compare_py = REPO_ROOT / "tools" / "bench_compare.py"
        cmd = [sys.executable, str(compare_py)]
        for vname in names:
            cmd += ["--variant", f"{vname}={run_dir / safe_name(vname)}"]
        if baseline:
            cmd += ["--baseline-col", baseline]
        proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
        if proc.returncode == 0:
            report_path.write_text(proc.stdout, encoding="utf-8")
            print(f"Report written to {report_path}")
        else:
            print(f"bench_compare.py failed ({proc.returncode}): {proc.stderr}", file=sys.stderr)

    if failures:
        print(f"WARNING: {len(failures)} process runs failed: {failures}", file=sys.stderr)
    return run_dir


def main(argv: Optional[Sequence[str]] = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--name", default=None, help="Run name (subdir of output root)")
    ap.add_argument("--procs", type=int, default=5, help="Processes per variant (default 5)")
    ap.add_argument("--cpu", default="0", help="Single CPU pin for ST runs (default 0)")
    ap.add_argument("--cpus", action="append", default=[], metavar="CPU_OR_RANGE",
                    help="CPU pin list for multi-process rotation (e.g. --cpus 0 --cpus 1 or --cpus 0-3)")
    ap.add_argument("--variant", "-V", action="append", default=[], metavar="NAME=CMD")
    ap.add_argument("--variants", nargs="+", action="append", default=[], metavar="NAME=CMD")
    ap.add_argument("--config", default=None, help="JSON plan file")
    ap.add_argument("--baseline", default=None, help="Reference variant name for report")
    ap.add_argument("--out-root", default=str(REPO_ROOT / "target" / "bench-results"))
    ap.add_argument("--timeout", type=float, default=None, help="Per-process timeout seconds")
    ap.add_argument("--env", action="append", default=[], metavar="K=V", help="Extra env vars for children")
    ap.add_argument("--no-report", action="store_true", help="Skip bench_compare invocation")
    args = ap.parse_args(argv)

    extra_env: Dict[str, str] = {}
    for kv in args.env:
        if "=" not in kv:
            ap.error(f"--env expects K=V, got {kv!r}")
        k, v = kv.split("=", 1)
        extra_env[k] = v

    variants: Dict[str, str] = {}
    procs = args.procs
    baseline = args.baseline
    pins: List[str] = []
    name = args.name

    if args.config:
        cfg = json.loads(Path(args.config).read_text())
        vcfg = cfg.get("variants", {})
        if isinstance(vcfg, dict):
            variants.update(vcfg)
        elif isinstance(vcfg, list):
            for item in vcfg:
                variants[item["name"]] = item["cmd"]
        procs = cfg.get("procs", procs)
        baseline = cfg.get("baseline", baseline)
        name = name or cfg.get("name")
        if cfg.get("cpus") and not args.cpus:
            pins = [str(c) for c in cfg["cpus"]]
        elif cfg.get("cpu") and not args.cpus:
            pins = [str(cfg["cpu"])]
        cfg_env = cfg.get("extra_env")
        if isinstance(cfg_env, dict):
            for k, v in cfg_env.items():
                extra_env.setdefault(str(k), str(v))

    for grp in args.variants:
        variants.update(parse_variant_args(grp))
    variants.update(parse_variant_args(args.variant))

    if not variants:
        ap.error("Provide at least one --variant name=cmd or --config with variants")

    if not pins:
        pins = normalize_cpus(args.cpus, args.cpu)

    if not name:
        name = datetime.datetime.now().strftime("%Y%m%d_%H%M%S")

    run_dir = run_plan(
        variants=variants,
        procs=procs,
        pins=pins,
        run_name=name,
        out_root=Path(args.out_root),
        baseline=baseline,
        extra_env=extra_env or None,
        timeout_s=args.timeout,
        write_report=not args.no_report,
    )
    return 0 if (run_dir / "manifest.json").exists() else 1


if __name__ == "__main__":
    raise SystemExit(main())
