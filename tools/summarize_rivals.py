#!/usr/bin/env python3
"""Summarize benches/run_rivals.sh logs into a Markdown comparison report."""

from __future__ import annotations

import argparse
import math
import re
import statistics
from collections import defaultdict
from pathlib import Path
from typing import Dict, Iterable, List, Optional, Tuple

KV = re.compile(r"([A-Za-z0-9_]+)=([^|]*)")
VARIANTS = ("yimalloc", "yimalloc-preload", "glibc", "mimalloc", "jemalloc")
HEADLINE = (
    ("alloc_churn", "size=64|align=16", "ns/op", False),
    ("alloc_churn_aligned", "size=1024|align=1024", "ns/op", False),
    ("micro", "size=64|align=16", "ns/op", False),
    ("mixed", "mode=mixed", "ns/op", False),
    ("large", "size=65536", "ns/op", False),
    ("large", "size=8388608", "ns/op", False),
    ("multithread", "scenario=scratch|threads=4", "Mops/s", True),
    ("procon", "scenario=procon|threads=4", "Mops/s", True),
    ("replay", "workload=small_churn", "ns/op", False),
    ("realloc", "pattern=grow_shrink", "ns/op", False),
)


def parse_line(line: str) -> Optional[Dict[str, str]]:
    if not line.startswith("BENCH|") and not line.startswith("APP|"):
        return None
    fields = dict(KV.findall(line))
    return fields or None


def metric_key(fields: Dict[str, str]) -> Optional[Tuple[str, str]]:
    suite = fields.get("suite")
    if not suite:
        return None
    ident = (
        "size",
        "align",
        "mode",
        "pattern",
        "scenario",
        "threads",
        "workload",
        "phase",
        "stage",
    )
    parts = [f"{key}={fields[key]}" for key in ident if key in fields]
    return suite, "|".join(parts)


def pick_value(fields: Dict[str, str], higher: bool) -> Optional[float]:
    if higher:
        for key in ("median_mops", "mops", "median_ops_per_s", "ops_per_s"):
            if key in fields:
                value = float(fields[key])
                if key.endswith("ops_per_s"):
                    value /= 1_000_000.0
                return value
        if "value" in fields and fields.get("metric") == "ns_per_op":
            ns = float(fields["value"])
            return 1000.0 / ns if ns > 0 else None
        return None
    for key in ("median_ns_per_op", "value", "ns_op", "ns_per_op"):
        if key in fields:
            return float(fields[key])
    return None


def load_rows(paths: Iterable[Path]) -> List[Dict[str, str]]:
    rows: List[Dict[str, str]] = []
    for path in paths:
        if not path.is_file():
            continue
        for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
            parsed = parse_line(line)
            if parsed:
                rows.append(parsed)
    return rows


def collect(out_dir: Path) -> Dict[Tuple[str, str, str], float]:
    table: Dict[Tuple[str, str, str], float] = {}
    native_samples: Dict[Tuple[str, str], List[float]] = defaultdict(list)
    native_logs = [
        path
        for path in sorted(out_dir.glob("*_*.log"))
        if "rss_system" not in path.name and not path.name.startswith("app_")
    ]
    for fields in load_rows(native_logs):
        if fields.get("stat") not in (None, "median") and "stat" in fields:
            continue
        if fields.get("round"):
            continue
        if fields.get("alloc") not in ("classical", "yimalloc") and fields.get("impl") != "yimalloc":
            continue
        key = metric_key(fields)
        if not key:
            continue
        suite, metric = key
        if suite == "rss":
            continue
        higher = suite in ("multithread", "procon")
        value = pick_value(fields, higher)
        if value is not None:
            native_samples[(suite, metric)].append(value)
    for (suite, metric), values in native_samples.items():
        table[("yimalloc", suite, metric)] = float(statistics.median(values))

    # Native RSS must come from the un-preloaded process: LD_PRELOAD maps the
    # rival .so into the address space and inflates VmRSS.
    for fields in load_rows([out_dir / "glibc_rss.log"]):
        if fields.get("alloc") != "classical":
            continue
        key = metric_key(fields)
        rss = fields.get("rss_bytes")
        if key and rss is not None:
            table[("yimalloc", key[0], key[1])] = float(rss)

    variant_files = {
        "glibc": list(out_dir.glob("glibc_*.log")) + [out_dir / "glibc_rss_system.log"],
        "mimalloc": list(out_dir.glob("mimalloc_*.log")) + [out_dir / "mimalloc_rss_system.log"],
        "jemalloc": list(out_dir.glob("jemalloc_*.log")) + [out_dir / "jemalloc_rss_system.log"],
        "yimalloc-preload": list(out_dir.glob("yimalloc-preload_*.log"))
        + [out_dir / "yimalloc-preload_rss_system.log"],
    }
    for variant, paths in variant_files.items():
        for fields in load_rows(paths):
            if fields.get("round"):
                continue
            if fields.get("alloc") != "system" and fields.get("impl") != "system":
                if fields.get("suite") != "rss":
                    continue
                if fields.get("alloc") != "system":
                    continue
            if "stat" in fields and fields.get("stat") != "median":
                continue
            key = metric_key(fields)
            if not key:
                continue
            suite, metric = key
            if suite == "rss":
                rss = fields.get("rss_bytes")
                if rss is None:
                    continue
                table[(variant, suite, metric)] = float(rss)
                continue
            higher = suite in ("multithread", "procon")
            value = pick_value(fields, higher)
            if value is not None:
                table[(variant, suite, metric)] = value

    app_map = {
        "yimalloc": out_dir / "app_yimalloc.log",
        "glibc": out_dir / "app_glibc.log",
        "mimalloc": out_dir / "app_mimalloc.log",
        "jemalloc": out_dir / "app_jemalloc.log",
        "yimalloc-preload": out_dir / "app_yimalloc-preload.log",
    }
    for variant, path in app_map.items():
        for fields in load_rows([path]):
            workload = fields.get("workload")
            value = fields.get("ns_per_op") or fields.get("value")
            if workload and value:
                table[(variant, "app", f"workload={workload}")] = float(value)
    return table


def fmt(value: Optional[float], unit: str) -> str:
    if value is None or (isinstance(value, float) and math.isnan(value)):
        return "—"
    if unit == "MiB":
        return f"{value / (1024 * 1024):.2f}"
    if unit == "Mops/s":
        return f"{value:.2f}"
    return f"{value:.3f}"


def speedup(candidate: Optional[float], rival: Optional[float], higher: bool) -> str:
    if candidate is None or rival is None or candidate <= 0 or rival <= 0:
        return "—"
    ratio = (candidate / rival) if higher else (rival / candidate)
    return f"{ratio:.3f}x"


def lookup(table: Dict[Tuple[str, str, str], float], variant: str, suite: str, metric: str) -> Optional[float]:
    if (variant, suite, metric) in table:
        return table[(variant, suite, metric)]
    # Some rows omit align=16 on large/realloc; accept a unique prefix match.
    matches = [
        value
        for (var, su, met), value in table.items()
        if var == variant and su == suite and (met == metric or met.startswith(metric))
    ]
    if len(matches) == 1:
        return matches[0]
    return table.get((variant, suite, metric))


def geomean(values: List[float]) -> Optional[float]:
    good = [v for v in values if v > 0]
    if not good:
        return None
    return math.exp(sum(math.log(v) for v in good) / len(good))


def render(table: Dict[Tuple[str, str, str], float], out_dir: Path) -> str:
    lines = [
        f"# Rival comparison `{out_dir.name}`",
        "",
        "Native yimalloc is the `alloc=classical` route. glibc / mimalloc / jemalloc /",
        "yimalloc-preload are the `alloc=system` route, with `LD_PRELOAD` selecting the malloc.",
        "Speedup above `1.0x` means yimalloc is faster (or uses less RSS).",
        "",
        "## Headline",
        "",
        "| Suite | yimalloc | glibc | mimalloc | jemalloc | vs mimalloc | vs jemalloc | vs glibc |",
        "|---|---:|---:|---:|---:|---:|---:|---:|",
    ]
    ratios: Dict[str, List[float]] = defaultdict(list)
    for suite, metric, unit, higher in HEADLINE:
        yi = lookup(table, "yimalloc", suite, metric)
        glibc = lookup(table, "glibc", suite, metric)
        mi = lookup(table, "mimalloc", suite, metric)
        je = lookup(table, "jemalloc", suite, metric)
        label = f"`{suite}` {metric.replace('|', ' ')}"
        lines.append(
            "| "
            + " | ".join(
                [
                    label,
                    fmt(yi, unit),
                    fmt(glibc, unit),
                    fmt(mi, unit),
                    fmt(je, unit),
                    speedup(yi, mi, higher),
                    speedup(yi, je, higher),
                    speedup(yi, glibc, higher),
                ]
            )
            + " |"
        )
        for rival_name, rival in (("mimalloc", mi), ("jemalloc", je), ("glibc", glibc)):
            if yi and rival and yi > 0 and rival > 0:
                ratios[rival_name].append((yi / rival) if higher else (rival / yi))

    lines.extend(["", "## Geomean of headline speedups", ""])
    for rival_name in ("mimalloc", "jemalloc", "glibc"):
        g = geomean(ratios[rival_name])
        lines.append(f"- vs {rival_name}: **{g:.3f}x**" if g else f"- vs {rival_name}: —")

    lines.extend(
        [
            "",
            "## ABI-fair preload (`LD_PRELOAD` yimalloc vs rivals)",
            "",
            "| Suite | yimalloc-preload | mimalloc | jemalloc | glibc | vs mimalloc |",
            "|---|---:|---:|---:|---:|---:|",
        ]
    )
    preload_ratios: List[float] = []
    for suite, metric, unit, higher in HEADLINE:
        yp = lookup(table, "yimalloc-preload", suite, metric)
        mi = lookup(table, "mimalloc", suite, metric)
        je = lookup(table, "jemalloc", suite, metric)
        glibc = lookup(table, "glibc", suite, metric)
        label = f"`{suite}` {metric.replace('|', ' ')}"
        lines.append(
            "| "
            + " | ".join(
                [
                    label,
                    fmt(yp, unit),
                    fmt(mi, unit),
                    fmt(je, unit),
                    fmt(glibc, unit),
                    speedup(yp, mi, higher),
                ]
            )
            + " |"
        )
        if yp and mi and yp > 0 and mi > 0:
            preload_ratios.append((yp / mi) if higher else (mi / yp))
    g = geomean(preload_ratios)
    lines.append("")
    lines.append(f"Preload geomean vs mimalloc: **{g:.3f}x**" if g else "Preload geomean vs mimalloc: —")

    lines.extend(
        [
            "",
            "## RSS after free",
            "",
            "| Phase | yimalloc | yimalloc-preload | glibc | mimalloc | jemalloc |",
            "|---|---:|---:|---:|---:|---:|",
        ]
    )
    for phase, threads in (
        ("allocate", "1"),
        ("free_all", "1"),
        ("post_blowout_purge", "1"),
    ):
        metric = f"threads={threads}|phase={phase}"
        cells = [f"`{phase}`"]
        for variant in VARIANTS:
            cells.append(fmt(lookup(table, variant, "rss", metric), "MiB") + " MiB")
        lines.append("| " + " | ".join(cells) + " |")

    lines.extend(
        [
            "",
            "## Rust apps (`#[global_allocator]` / `LD_PRELOAD`)",
            "",
            "| Workload | yimalloc | glibc | mimalloc | jemalloc | vs mimalloc |",
            "|---|---:|---:|---:|---:|---:|",
        ]
    )
    app_ratios: List[float] = []
    workloads = sorted({metric for (variant, suite, metric) in table if suite == "app"})
    for metric in workloads:
        yi = lookup(table, "yimalloc", "app", metric)
        glibc = lookup(table, "glibc", "app", metric)
        mi = lookup(table, "mimalloc", "app", metric)
        je = lookup(table, "jemalloc", "app", metric)
        lines.append(
            "| "
            + " | ".join(
                [
                    f"`{metric.split('=')[1]}`",
                    fmt(yi, "ns/op"),
                    fmt(glibc, "ns/op"),
                    fmt(mi, "ns/op"),
                    fmt(je, "ns/op"),
                    speedup(yi, mi, False),
                ]
            )
            + " |"
        )
        if yi and mi and yi > 0 and mi > 0:
            app_ratios.append(mi / yi)
    g = geomean(app_ratios)
    lines.append("")
    lines.append(f"App geomean vs mimalloc: **{g:.3f}x**" if g else "App geomean vs mimalloc: —")
    lines.append("")
    return "\n".join(lines) + "\n"


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("out_dir")
    args = parser.parse_args()
    out_dir = Path(args.out_dir)
    table = collect(out_dir)
    report = render(table, out_dir)
    (out_dir / "report.md").write_text(report, encoding="utf-8")
    print(report, end="")


if __name__ == "__main__":
    main()
