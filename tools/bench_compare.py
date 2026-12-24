#!/usr/bin/env python3
"""Compare yimalloc benchmark results (Platform E standard, stdlib only).

Supported inputs (files, directories, or shell globs):
  1. Text / log files containing yimalloc `BENCH|k=v|...` lines emitted by
     benches/*.rs (alloc_churn, alloc_churn_aligned, micro, large, mixed,
     realloc, multithread, procon, latency, replay, rss).
  2. `APP|...` lines and `BENCH|suite=app|workload=...|impl=...|ns_op=...` lines
     emitted by tools/bench-apps (`bench_apps`).
  3. `RSS|stage=...|impl=...|threads=...|vmrss_kib=...` lines emitted by
     tools/bench-rss.
  4. External TSV or JSON summaries produced by bench-apps / bench-rss.

Canonical external TSV format (header row required, tab-separated):
  suite	metric	impl	median	min	max	unit	higher_is_better
  - `suite`, `metric`, `impl` identify the column/metric (extra columns are
    folded into the metric identity except reserved value columns).
  - `median` is the per-process value; `min`/`max` (optional) bound its range.
  - `higher_is_better`: `true`/`1`/`yes` or `false`/`0`/`no` (default: false).

Canonical external JSON format (any of these shapes):
  [{"suite": "app", "metric": "workload=vec_churn", "impl": "yimalloc",
    "median": 123.4, "min": 120.0, "max": 130.0, "higher_is_better": false}]
  {"impl": "yimalloc", "metrics": [ ...same objects... ]}
  {"results": [ ...same objects... ]}
  Raw measurement objects ({"workload": ..., "ns_op": ...}) are also accepted.

Aggregation & statistics:
  - Each input file is one process run. Within a file we take the process median:
    `stat=median` rows win when present; otherwise round/raw samples are
    medianed per metric.
  - Across multiple files per variant we report the median of per-process
    medians, CV% = sample stdev / mean * 100 (n>=2 else 0), and [min, max] of
    per-process medians.
  - Verdict compares candidate vs reference [min, max] ranges:
      lower-is-better: WIN iff c_max < r_min; LOSE iff r_max < c_min; else TIE.
      higher-is-better: WIN iff c_min > r_max; LOSE iff r_min > c_max; else TIE.
  - Ratio / geomean convention: **speedup > 1.0 always means candidate is
    faster** (reference_value / candidate_value for ns/RSS, candidate/reference
    for mops/ops_per_s). Geomean skips missing pairs and non-positive ratios and
    reports matched count `N/M`.

Usage examples:
  python3 tools/bench_compare.py --baseline runs/base --candidate runs/cand
  python3 tools/bench_compare.py --baseline runs/b1 runs/b2 --candidate 'runs/c*'
  python3 tools/bench_compare.py --variant yimalloc=r1 --variant mimalloc=r2 \
      --variant System=r3 --out report.md
"""

from __future__ import annotations

import argparse
import glob
import json
import math
import os
import re
import statistics
import sys
from dataclasses import dataclass, field
from pathlib import Path
from typing import Dict, Iterable, List, Optional, Sequence, Tuple

# Keys that never discriminate one benchmark case from another.
_NON_ID_KEYS = frozenset({
    "suite", "alloc", "impl", "stat", "round", "value", "value_ns", "value_us",
    "mops", "median_mops", "median_ns_per_op", "ns_op", "ns_per_op", "ops",
    "target_ops", "achieved_ops", "elapsed_ns", "checksum", "verified",
    "truncated", "ops_per_s", "median_ops_per_s", "stats_enabled",
    "write_policy", "peak_rss_delta_bytes", "samples", "handoff",
    "handoff_spins", "min", "max", "median", "mean", "stdev", "cv_pct",
    "unit", "higher_is_better", "metric", "metric_id", "label", "stage_name",
})

# Alloc labels emitted for yimalloc routes in benches/common/mod.rs.
_YI_ROUTES = frozenset({
    "yimalloc", "classical", "x-freelist", "x-transfer", "x-slab", "x-arena",
    "x-bitmap", "hardening",
})

_RSS_VALUE_FIELDS = (
    ("vmrss_kib", False),
    ("vmhwm_kib", False),
    ("lazyfree_kib", False),
    ("anon_kib", False),
    ("allocator_overhead_kib", False),
    ("rss_delta_vs_baseline_kib", False),
    ("purge_freed_pct", True),
    ("rss_over_live_ratio", False),
    ("net_live_kib", False),
    ("retained_live_kib", False),
)


@dataclass
class Sample:
    """One measurement observation from a single process (or summary row)."""
    impl: str
    metric_id: str
    value: float
    higher_is_better: bool = False
    # Optional explicit per-process min/max bounds (from TSV/JSON summaries).
    lo: Optional[float] = None
    hi: Optional[float] = None
    is_summary: bool = False  # True when row already represents a process median


@dataclass
class Stats:
    n: int
    median: float
    mean: float
    cv_pct: float
    lo: float
    hi: float


@dataclass
class VariantData:
    name: str
    # metric_id -> list of per-process observations
    by_metric: Dict[str, List[Sample]] = field(default_factory=dict)
    hib: Dict[str, bool] = field(default_factory=dict)
    # secondary impl columns observed inside the same files (e.g. System)
    extra: Dict[str, Dict[str, List[Sample]]] = field(default_factory=dict)
    extra_hib: Dict[str, Dict[str, bool]] = field(default_factory=dict)

    def add_primary(self, s: Sample) -> None:
        self.by_metric.setdefault(s.metric_id, []).append(s)
        self.hib[s.metric_id] = s.higher_is_better

    def add_extra(self, label: str, s: Sample) -> None:
        cols = self.extra.setdefault(label, {})
        cols.setdefault(s.metric_id, []).append(s)
        self.extra_hib.setdefault(label, {})[s.metric_id] = s.higher_is_better


# ---------------------------------------------------------------------------
# Parsing helpers
# ---------------------------------------------------------------------------

def parse_kv_line(line: str, prefix: str) -> Optional[Dict[str, str]]:
    line = line.strip()
    if not line.startswith(prefix + "|"):
        return None
    out: Dict[str, str] = {}
    for part in line[len(prefix) + 1:].split("|"):
        if "=" not in part:
            continue
        k, v = part.split("=", 1)
        out[k.strip()] = v.strip()
    return out


def _f(val: object, default: Optional[float] = None) -> Optional[float]:
    if val is None:
        return default
    try:
        f = float(str(val).strip())
        if math.isnan(f) or math.isinf(f):
            return default
        return f
    except (ValueError, TypeError):
        return default


def _hib_str(val: object, default: bool = False) -> bool:
    if val is None:
        return default
    return str(val).strip().lower() in ("1", "true", "yes", "y", "t")


def canonical_impl(raw: str) -> str:
    s = (raw or "").strip()
    low = s.lower()
    if low == "system":
        return "System"
    if low == "mimalloc":
        return "mimalloc"
    if low in _YI_ROUTES:
        return "yimalloc"
    return s


def _metric_id_from_fields(suite: str, fields: Dict[str, str],
                          kind: str, extra_exclude: Iterable[str] = ()) -> str:
    exclude = set(_NON_ID_KEYS) | set(extra_exclude) | {"phase", "stage"}
    parts = [f"{k}={fields[k]}" for k in sorted(fields) if k not in exclude]
    return "|".join([suite, kind] + parts) if parts else f"{suite}|{kind}"


def bench_dict_to_samples(rec: Dict[str, str]) -> List[Sample]:
    """Convert one parsed `BENCH|` record into zero or more Samples."""
    suite = rec.get("suite", "unknown")
    alloc_raw = rec.get("alloc") or rec.get("impl") or "yimalloc"
    impl = canonical_impl(alloc_raw)
    # `impl` field in some benches is "yimalloc"/"system" while alloc is route;
    # when alloc is a route keep it, else trust impl for non-system rows.
    if rec.get("alloc") and rec.get("impl") and rec["alloc"] == "system":
        impl = "System"
    is_med = rec.get("stat") == "median"

    def mk(metric_id: str, val: float, hib: bool, lo: Optional[float] = None,
           hi: Optional[float] = None, summary: bool = True) -> Sample:
        return Sample(impl=impl, metric_id=metric_id, value=val,
                      higher_is_better=hib, lo=lo, hi=hi, is_summary=summary)

    # Round rows (stat absent) are raw observations; median rows are summaries.
    summary = is_med or ("round" not in rec)

    # RSS benchmark suite: multiple physical metrics per phase row.
    if suite == "rss" or "phase" in rec and "rss_bytes" in rec:
        phase = rec.get("phase", "")
        base_id = f"rss|phase={phase}"
        th = rec.get("threads")
        if th:
            base_id += f"|threads={th}"
        out = []
        for key in ("rss_bytes", "fragmentation_ratio"):
            v = _f(rec.get(key))
            if v is not None:
                out.append(mk(f"{base_id}|{key}", v, False,
                              summary=is_med or "round" not in rec))
        hwm = _f(rec.get("peak_rss_bytes"))
        if hwm is not None:
            out.append(mk(f"{base_id}|peak_rss_bytes", hwm, False, summary=True))
        return out

    # Explicit metric key (e.g. metric=p50 with value_ns, or metric=ns_per_op with value).
    metric_field = rec.get("metric")
    value = _f(rec.get("value"))
    if value is not None:
        kind = metric_field or "ns_per_op"
        # ns_per_op is the unit, not a case discriminator; latency p50/p99 etc. are.
        if kind == "ns_per_op":
            mid = _metric_id_from_fields(suite, rec, "ns_per_op", ("mode_extra",))
        else:
            # Latency percentiles carry value_ns too; value is already ns for them.
            mid = _metric_id_from_fields(suite, rec, kind)
        hib = kind in ("mops", "ops_per_s", "throughput")
        return [mk(mid, value, hib, summary=summary)]

    vns = _f(rec.get("value_ns"))
    if vns is not None:
        kind = metric_field or "ns"
        mid = _metric_id_from_fields(suite, rec, kind)
        return [mk(mid, vns, False, summary=summary)]

    ns_op = _f(rec.get("ns_op")) or _f(rec.get("ns_per_op"))
    if ns_op is not None:
        kind = "ns_per_op" if suite == "app" else "ns_op"
        mid = _metric_id_from_fields(suite, rec, kind)
        return [mk(mid, ns_op, False, summary=summary)]

    ops_per_s = _f(rec.get("ops_per_s"))
    if ops_per_s is not None:
        mid = _metric_id_from_fields(suite, rec, "ops_per_s")
        return [mk(mid, ops_per_s, True, summary=summary)]

    # procon rows: no `value`, headline throughput is `mops` (stat=median preferred).
    mops_val = _f(rec.get("mops"))
    if mops_val is not None:
        mid = _metric_id_from_fields(suite, rec, "mops")
        return [mk(mid, mops_val, True, summary=summary)]
    return []


def app_dict_to_samples(rec: Dict[str, str]) -> List[Sample]:
    ns = _f(rec.get("ns_per_op")) or _f(rec.get("ns_op"))
    if ns is None:
        return []
    impl = canonical_impl(rec.get("impl", "app"))
    wl = rec.get("workload", "unknown")
    extra = []
    for k in ("size", "threads", "pattern"):
        if k in rec:
            extra.append(f"{k}={rec[k]}")
    mid = "app|ns_per_op|workload=" + wl + (("|" + "|".join(extra)) if extra else "")
    return [Sample(impl=impl, metric_id=mid, value=ns, higher_is_better=False,
                   is_summary=True)]


def rss_dict_to_samples(rec: Dict[str, str]) -> List[Sample]:
    stage = rec.get("stage", "unknown")
    impl = canonical_impl(rec.get("impl", "rss"))
    threads = rec.get("threads", "")
    out = []
    for key, hib in _RSS_VALUE_FIELDS:
        v = _f(rec.get(key))
        if v is not None:
            mid = f"rss_harness|{key}|stage={stage}|threads={threads}"
            out.append(Sample(impl=impl, metric_id=mid, value=v,
                              higher_is_better=hib, is_summary=True))
    return out


def samples_from_text(text: str) -> List[Sample]:
    out: List[Sample] = []
    for line in text.splitlines():
        line = line.strip()
        if not line:
            continue
        if line.startswith("BENCH|"):
            rec = parse_kv_line(line, "BENCH")
            if rec:
                out.extend(bench_dict_to_samples(rec))
        elif line.startswith("APP|"):
            rec = parse_kv_line(line, "APP")
            if rec:
                out.extend(app_dict_to_samples(rec))
        elif line.startswith("RSS|"):
            rec = parse_kv_line(line, "RSS")
            if rec:
                out.extend(rss_dict_to_samples(rec))
    return out


_RESERVED_TSV_COLS = frozenset({
    "suite", "metric", "metric_id", "impl", "label", "median", "min", "max",
    "mean", "value", "ns_op", "ns_per_op", "unit", "higher_is_better",
})


def samples_from_tsv(text: str) -> List[Sample]:
    lines = [ln for ln in text.splitlines() if ln.strip() and not ln.startswith("#")]
    if not lines or "\t" not in lines[0]:
        return []
    header = [h.strip() for h in lines[0].split("\t")]
    hset = set(header)
    if not (hset & {"median", "value", "ns_op", "ns_per_op"}):
        return []
    out: List[Sample] = []
    for ln in lines[1:]:
        cells = ln.split("\t")
        if len(cells) < len(header):
            cells += [""] * (len(header) - len(cells))
        row = dict(zip(header, cells))
        val = None
        for col in ("median", "value", "ns_op", "ns_per_op"):
            if col in row and row[col] != "":
                val = _f(row[col])
                break
        if val is None:
            continue
        suite = row.get("suite") or "external"
        metric_name = row.get("metric_id") or row.get("metric") or "metric"
        impl = canonical_impl(row.get("impl") or row.get("label") or "external")
        extra_parts = [
            f"{k}={row[k]}" for k in sorted(row)
            if k not in _RESERVED_TSV_COLS and row[k] != ""
        ]
        if metric_name.startswith(f"{suite}|"):
            mid = metric_name
        else:
            mid = f"{suite}|{metric_name}" + (("|" + "|".join(extra_parts)) if extra_parts else "")
        lo = _f(row.get("min"))
        hi = _f(row.get("max"))
        hib = _hib_str(row.get("higher_is_better"), False)
        if "higher_is_better" not in row and row.get("unit", "").lower() in ("mops", "ops/s", "ops_per_s"):
            hib = True
        out.append(Sample(impl=impl, metric_id=mid, value=val,
                          higher_is_better=hib, lo=lo, hi=hi, is_summary=True))
    return out


def _sample_from_json_obj(obj: Dict[str, object], default_impl: str) -> List[Sample]:
    impl = canonical_impl(str(obj.get("impl") or obj.get("label") or default_impl))
    hib = _hib_str(obj.get("higher_is_better"), False)
    lo = _f(obj.get("min"))
    hi = _f(obj.get("max"))
    val: Optional[float] = None
    for col in ("median", "value", "ns_op", "ns_per_op", "vmrss_kib"):
        if col in obj:
            val = _f(obj[col])
            if val is not None:
                break
    if val is None:
        # Maybe raw BENCH-style dict
        s = bench_dict_to_samples({k: str(v) for k, v in obj.items() if isinstance(v, (str, int, float))})
        if s:
            return s
        return []
    if "higher_is_better" not in obj and obj.get("unit") in ("mops", "ops_per_s", "ops/s"):
        hib = True
    suite = str(obj.get("suite") or "external")
    if "metric_id" in obj:
        mid = str(obj["metric_id"])
    elif "metric" in obj and ("size" not in obj or "=" in str(obj["metric"])):
        mname = str(obj["metric"])
        mid = mname if mname.startswith(f"{suite}|") else f"{suite}|{mname}"
        extra = [f"{k}={obj[k]}" for k in sorted(obj)
                 if k not in _RESERVED_TSV_COLS and isinstance(obj[k], (str, int))]
        if not mname.startswith(f"{suite}|") and extra:
            mid += "|" + "|".join(extra)
    else:
        extra_exclude = set(_NON_ID_KEYS) | {"min", "max"}
        fields = {k: str(v) for k, v in obj.items() if k not in extra_exclude}
        kind = "ns_op" if ("ns_op" in obj or "ns_per_op" in obj) else ("vmrss_kib" if "vmrss_kib" in obj else "value")
        mid = _metric_id_from_fields(suite, fields, kind)
    return [Sample(impl=impl, metric_id=mid, value=val, higher_is_better=hib,
                   lo=lo, hi=hi, is_summary=True)]


def samples_from_json(text: str) -> List[Sample]:
    try:
        data = json.loads(text)
    except json.JSONDecodeError:
        return []
    out: List[Sample] = []
    if isinstance(data, list):
        for item in data:
            if isinstance(item, dict):
                out.extend(_sample_from_json_obj(item, str(item.get("impl", "external"))))
    elif isinstance(data, dict):
        default_impl = str(data.get("impl") or data.get("label") or "external")
        items = data.get("metrics") or data.get("results") or data.get("rows")
        if isinstance(items, list):
            for item in items:
                if isinstance(item, dict):
                    out.extend(_sample_from_json_obj(item, default_impl))
        elif isinstance(items, dict):
            for k, v in items.items():
                if isinstance(v, dict):
                    rec = dict(v)
                    rec.setdefault("metric", k)
                    out.extend(_sample_from_json_obj(rec, default_impl))
                elif isinstance(v, (int, float)):
                    out.append(Sample(impl=canonical_impl(default_impl),
                                      metric_id=f"json|{k}", value=float(v),
                                      is_summary=True))
        else:
            out.extend(_sample_from_json_obj(data, default_impl))
    return out


# ---------------------------------------------------------------------------
# File / directory ingestion -> per-file observations
# ---------------------------------------------------------------------------

def expand_paths(specs: Sequence[str]) -> List[Path]:
    found: List[Path] = []
    seen = set()
    for spec in specs:
        spec = os.path.expanduser(spec)
        matches = sorted(glob.glob(spec, recursive=True)) if any(ch in spec for ch in "*?[") else [spec]
        for m in matches:
            p = Path(m)
            if p.is_dir():
                subfiles = sorted(
                    f for f in p.rglob("*")
                    if f.is_file() and f.suffix.lower() not in (".md", ".html", ".json.md")
                    and not f.name.startswith(".")
                    and f.name not in ("env.txt", "Cargo.lock")
                )
                for f in subfiles:
                    rf = str(f.resolve())
                    if rf not in seen:
                        seen.add(rf)
                        found.append(f)
            elif p.is_file():
                rp = str(p.resolve())
                if rp not in seen:
                    seen.add(rp)
                    found.append(p)
    return found



# Remaining helpers live beside this file to keep each source file under 500 lines.
from pathlib import Path as _Path
_part = _Path(__file__).with_name("bench_compare_part2.py")
exec(compile(_part.read_text(encoding="utf-8"), str(_part), "exec"), globals())
