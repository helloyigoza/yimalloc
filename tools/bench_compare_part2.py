def read_samples_from_file(path: Path) -> List[Sample]:
    try:
        text = path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return []
    suffix = path.suffix.lower()
    out: List[Sample] = []
    if suffix == ".json":
        out.extend(samples_from_json(text))
    if suffix == ".tsv":
        out.extend(samples_from_tsv(text))
    # Always also scan pipe-delimited lines (logs may live in any extension).
    out.extend(samples_from_text(text))
    return out


def aggregate_process_samples(per_file_samples: List[Sample]) -> List[Sample]:
    """Collapse one process's observations to one observation per metric."""
    groups: Dict[Tuple[str, str], List[Sample]] = {}
    for s in per_file_samples:
        groups.setdefault((s.impl, s.metric_id), []).append(s)
    out: List[Sample] = []
    for (_impl, _mid), items in sorted(groups.items()):
        hib = items[0].higher_is_better
        summaries = [s for s in items if s.is_summary]
        if summaries:
            # Summary rows (stat=median or single-shot metrics): median across
            # duplicate summary rows within the same file if any exist.
            # Deduplicate identical summary lines emitted twice (e.g. APP| and BENCH|suite=app).
            uniq = sorted({round(s.value, 9) for s in summaries})
            vals = [s.value for s in summaries] if len(uniq) > 1 else [summaries[0].value]
            med = statistics.median(vals)
            lo = min([s.lo for s in summaries if s.lo is not None], default=min(vals))
            hi = max([s.hi for s in summaries if s.hi is not None], default=max(vals))
            # If multiple stat=median rows disagree inside a single process log,
            # collapse their range; otherwise use process min/max of raw samples.
            raws = [s.value for s in items if not s.is_summary]
            if len(summaries) == 1 and raws:
                lo = min(raws + [s.lo for s in summaries if s.lo is not None] + [med])
                hi = max(raws + [s.hi for s in summaries if s.hi is not None] + [med])
                # Prefer per-process median point value; use raw spread ONLY as
                # fallback range when min/max come solely from same-process rounds?
                # No: keep process bounds tight to summary row so cross-process
                # [min,max] reflects process-to-process variance.
                lo = min([s.lo for s in summaries if s.lo is not None] + [med])
                hi = max([s.hi for s in summaries if s.hi is not None] + [med])
            out.append(Sample(impl=_impl, metric_id=_mid, value=med,
                              higher_is_better=hib, lo=lo, hi=hi, is_summary=True))
        else:
            vals = [s.value for s in items]
            med = statistics.median(vals)
            out.append(Sample(impl=_impl, metric_id=_mid, value=med,
                              higher_is_better=hib, lo=min(vals), hi=max(vals),
                              is_summary=True))
    return out


def compute_stats(samples: List[Sample]) -> Optional[Stats]:
    if not samples:
        return None
    vals = [s.value for s in samples]
    n = len(vals)
    mean = statistics.fmean(vals)
    stdev = statistics.stdev(vals) if n >= 2 else 0.0
    cv = (stdev / mean * 100.0) if mean != 0.0 else 0.0
    # Range across per-process medians (each summary row can also contribute
    # explicit external min/max bounds only if a single process produced it).
    los = [s.lo for s in samples if s.lo is not None and n == 1]
    his = [s.hi for s in samples if s.hi is not None and n == 1]
    lo = min(los) if (n == 1 and los) else min(vals)
    hi = max(his) if (n == 1 and his) else max(vals)
    return Stats(n=n, median=statistics.median(vals), mean=mean,
                 cv_pct=cv, lo=lo, hi=hi)


def ranges_overlap(a_lo: float, a_hi: float, b_lo: float, b_hi: float) -> bool:
    return max(a_lo, b_lo) <= min(a_hi, b_hi)


def verdict(cand: Stats, ref: Stats, higher_is_better: bool) -> str:
    if not ranges_overlap(cand.lo, cand.hi, ref.lo, ref.hi):
        if higher_is_better:
            return "WIN" if cand.lo > ref.hi else "LOSE"
        return "WIN" if cand.hi < ref.lo else "LOSE"
    return "TIE"


def speedup_ratio(cand_val: float, ref_val: float, higher_is_better: bool) -> Optional[float]:
    if cand_val <= 0 or ref_val <= 0:
        return None
    return (cand_val / ref_val) if higher_is_better else (ref_val / cand_val)


def geomean(ratios: Sequence[float]) -> Optional[float]:
    valid = [r for r in ratios if r is not None and r > 0 and math.isfinite(r)]
    if not valid:
        return None
    return math.exp(statistics.fmean(math.log(r) for r in valid))


# ---------------------------------------------------------------------------
# Variant assembly
# ---------------------------------------------------------------------------

def build_variant(name: str, paths_spec: Sequence[str]) -> VariantData:
    vd = VariantData(name=name)
    files = expand_paths(paths_spec)
    # Group per-process observations by impl label.
    by_impl_process: Dict[str, List[List[Sample]]] = {}
    for f in files:
        samples = aggregate_process_samples(read_samples_from_file(f))
        per_impl: Dict[str, List[Sample]] = {}
        for s in samples:
            per_impl.setdefault(s.impl, []).append(s)
        for impl, ss in per_impl.items():
            by_impl_process.setdefault(impl, []).append(ss)

    impls = sorted(by_impl_process.keys())
    # Choose primary impl column for this variant:
    # 1. Exact / canonical match with the variant name.
    target = name.lower()
    chosen: Optional[str] = None
    for impl in impls:
        if impl.lower() == target or canonical_impl(impl).lower() == target:
            chosen = impl
            break
    if chosen is None and target in ("system", "glibc"):
        chosen = "System" if "System" in by_impl_process else None
    if chosen is None:
        # Prefer non-System impl if present, else the sole impl.
        non_sys = [i for i in impls if i != "System"]
        if len(non_sys) == 1:
            chosen = non_sys[0]
        elif non_sys:
            # Prefer yimalloc-family impl as primary, expose other routes as extras.
            chosen = non_sys[0]
        else:
            chosen = "System" if "System" in by_impl_process else (impls[0] if impls else None)

    if chosen is not None:
        merged: List[Sample] = []
        for run_samples in by_impl_process[chosen]:
            merged.extend(run_samples)
        for s in merged:
            vd.add_primary(s)

    # Expose other impls as extra reference columns (System / mimalloc / other route).
    for impl, runs in by_impl_process.items():
        if impl == chosen:
            continue
        label = canonical_impl(impl)
        if label == vd.name:
            label = f"{vd.name}:{label}"
        merged = [s for run_samples in runs for s in run_samples]
        for s in merged:
            vd.add_extra(label, s)
    return vd


@dataclass
class MetricRow:
    metric_id: str
    hib: bool
    stats: Dict[str, Stats]


def collect_columns(variants: Sequence[VariantData]) -> Dict[str, Dict[str, Tuple[List[Sample], bool]]]:
    """Return column_name -> {metric_id: (samples, hib)}."""
    cols: Dict[str, Dict[str, Tuple[List[Sample], bool]]] = {}
    multi = len(variants) > 1
    for vd in variants:
        # Name primary column after variant (or canonical impl if single variant
        # that clearly represents one allocator and variant is generic).
        pname = vd.name
        cols.setdefault(pname, {})
        for mid, ss in vd.by_metric.items():
            hib = vd.hib[mid]
            cols[pname].setdefault(mid, ([], hib))[0].extend(ss)
        for label, mmap in vd.extra.items():
            lname = label
            if multi and lname in cols and cols[lname] is not cols[pname]:
                # Keep shared anchor column names unique per variant if distinct
                # and already claimed by another variant's primary name.
                lname = f"{vd.name}:{label}"
            cols.setdefault(lname, {})
            for mid, ss in mmap.items():
                hib = vd.extra_hib[label][mid]
                cols[lname].setdefault(mid, ([], hib))[0].extend(ss)
    return cols


def compute_rows(cols: Dict[str, Dict[str, Tuple[List[Sample], bool]]]) -> List[MetricRow]:
    all_mids = sorted({mid for cmap in cols.values() for mid in cmap})
    rows: List[MetricRow] = []
    for mid in all_mids:
        stats_map: Dict[str, Stats] = {}
        hib = False
        for cname, cmap in cols.items():
            if mid in cmap:
                ss, h = cmap[mid]
                hib = h
                st = compute_stats(ss)
                if st is not None:
                    stats_map[cname] = st
        if stats_map:
            rows.append(MetricRow(metric_id=mid, hib=hib, stats=stats_map))
    return rows


# ---------------------------------------------------------------------------
# Markdown / TSV / JSON rendering
# ---------------------------------------------------------------------------

def _fmt_num(x: float) -> str:
    if abs(x) >= 10000:
        return f"{x:.0f}"
    if abs(x) >= 100:
        return f"{x:.2f}"
    if abs(x) >= 10:
        return f"{x:.3f}"
    return f"{x:.4f}"


def render_markdown(rows: Sequence[MetricRow], col_order: Sequence[str],
                    baseline_col: str, candidate_cols: Sequence[str]) -> str:
    lines: List[str] = []
    lines.append("# Platform E Benchmark Comparison")
    lines.append("")
    lines.append("Speedup > 1.0x = candidate faster than reference. Verdict compares "
                 "per-process-median `[min,max]` ranges: **WIN** = non-overlapping and faster, "
                 "**LOSE** = non-overlapping and slower, **TIE** = ranges overlap.")
    lines.append("")

    # Summary of W/T/L and geomeans per candidate vs baseline.
    lines.append("## Summary")
    lines.append("")
    summary_cols = [c for c in candidate_cols if c != baseline_col]
    if not summary_cols:
        summary_cols = [c for c in col_order if c != baseline_col][:1]
    lines.append("| comparison | W / T / L | geomean speedup | matched |")
    lines.append("|---|---|---|---|")
    for cc in summary_cols:
        if cc not in col_order:
            continue
        w = t = l = 0
        ratios: List[float] = []
        matched = total = 0
        for r in rows:
            if cc not in r.stats or baseline_col not in r.stats:
                continue
            total += 1
            st_c = r.stats[cc]
            st_r = r.stats[baseline_col]
            v = verdict(st_c, st_r, r.hib)
            if v == "WIN":
                w += 1
            elif v == "LOSE":
                l += 1
            else:
                t += 1
            sp = speedup_ratio(st_c.median, st_r.median, r.hib)
            if sp is not None:
                ratios.append(sp)
                matched += 1
        gm = geomean(ratios)
        gm_s = f"{gm:.4f}x" if gm is not None else "n/a"
        lines.append(f"| `{cc}` vs `{baseline_col}` | {w}W / {t}T / {l}L | {gm_s} | {matched}/{total} |")

    # Geomeans against System and mimalloc anchor columns whenever present.
    for anchor in ("System", "mimalloc"):
        if anchor not in col_order:
            continue
        cand_cols = [c for c in col_order if c != anchor]
        lines.append("")
        lines.append(f"### Geomean vs `{anchor}`")
        lines.append("")
        lines.append(f"| variant | geomean vs {anchor} | W / T / L | matched |")
        lines.append("|---|---|---|---|")
        for cc in cand_cols:
            ratios = []
            w = t = l = matched = total = 0
            for r in rows:
                if cc not in r.stats or anchor not in r.stats:
                    continue
                total += 1
                sp = speedup_ratio(r.stats[cc].median, r.stats[anchor].median, r.hib)
                if sp is not None:
                    ratios.append(sp)
                    matched += 1
                v = verdict(r.stats[cc], r.stats[anchor], r.hib)
                if v == "WIN":
                    w += 1
                elif v == "LOSE":
                    l += 1
                else:
                    t += 1
            gm = geomean(ratios)
            gm_s = f"**{gm:.4f}x**" if gm is not None else "n/a"
            lines.append(f"| `{cc}` | {gm_s} | {w}W / {t}T / {l}L | {matched}/{total} |")

    # Detail table: baseline vs each candidate (or all columns when many).
    lines.append("")
    lines.append("## Per-metric detail")
    lines.append("")
    ref_label = baseline_col
    headers = [f"{ref_label} (median [min,max], CV%)"]
    for cc in summary_cols:
        if cc in col_order:
            headers += [f"{cc} (median [min,max], CV%)", f"{cc} speedup", f"{cc} verdict"]
    lines.append("| metric | " + " | ".join(headers) + " |")
    lines.append("|---|" + "---|" * len(headers))
    counts = {c: [0, 0, 0] for c in summary_cols}
    for r in rows:
        if ref_label not in r.stats:
            continue
        rb = r.stats[ref_label]
        ref_cell = f"{_fmt_num(rb.median)} [{_fmt_num(rb.lo)},{_fmt_num(rb.hi)}] ({rb.cv_pct:.1f}%)"
        cells = []
        for cc in summary_cols:
            if cc not in col_order:
                continue
            if cc not in r.stats:
                cells += ["—", "—", "MISSING"]
                continue
            cs = r.stats[cc]
            ccell = f"{_fmt_num(cs.median)} [{_fmt_num(cs.lo)},{_fmt_num(cs.hi)}] ({cs.cv_pct:.1f}%)"
            sp = speedup_ratio(cs.median, rb.median, r.hib)
            v = verdict(cs, rb, r.hib)
            if v == "WIN":
                counts[cc][0] += 1
            elif v == "TIE":
                counts[cc][1] += 1
            else:
                counts[cc][2] += 1
            cells += [ccell, f"{sp:.4f}x" if sp is not None else "n/a", v]
        lines.append(f"| `{r.metric_id}` | {ref_cell} | " + " | ".join(cells) + " |")
    if summary_cols:
        tot = counts[summary_cols[0]]
        lines.append("")
        lines.append(f"**Verdict totals ({ref_label} reference):** " +
                     "; ".join(f"`{c}`: {counts[c][0]}W / {counts[c][1]}T / {counts[c][2]}L"
                               for c in summary_cols if c in col_order))
    return "\n".join(lines) + "\n"


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------

def _split_name_spec(spec: str, default_name: str) -> Tuple[str, List[str]]:
    if "=" in spec and not os.path.exists(spec):
        name, val = spec.split("=", 1)
        if name and "/" not in name and name not in ("", ".", ".."):
            return name, [val]
    return default_name, [spec]


def _flatten(specs: Optional[Sequence[Sequence[str]]]) -> List[str]:
    out: List[str] = []
    for grp in specs or []:
        out.extend(grp)
    return out


def run_cli(argv: Optional[Sequence[str]] = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--baseline", "-b", action="append", nargs="+",
                    metavar="DIR_OR_GLOB", help="Baseline run dirs/files/globs (repeatable)")
    ap.add_argument("--candidate", "-c", action="append", nargs="+",
                    metavar="[NAME=]DIR_OR_GLOB", help="Candidate run dir(s) (repeatable)")
    ap.add_argument("--label", "-l", action="append", default=None,
                    help="Label for candidate(s), in order (or single label prefix)")
    ap.add_argument("--variant", "-V", action="append", default=[],
                    metavar="NAME=DIR_OR_GLOB", help="Named variant for N-way tables")
    ap.add_argument("--dirs", nargs="*", default=[], help="Positional run dirs (variant name = basename)")
    ap.add_argument("--suite", action="append", default=None, help="Filter to suite prefix(es)")
    ap.add_argument("--baseline-col", default=None, help="Explicit reference column name")
    ap.add_argument("--out", "-o", default=None, help="Write Markdown report to this file")
    ap.add_argument("--format", choices=("md", "tsv", "json"), default="md")
    args = ap.parse_args(argv)

    variants: List[VariantData] = []
    cand_names: List[str] = []

    bspecs = _flatten(args.baseline)
    baseline_name = "baseline"
    if bspecs:
        if len(bspecs) == 1 and "=" in bspecs[0] and not os.path.exists(bspecs[0]):
            baseline_name, val = bspecs[0].split("=", 1)
            bspecs = [val]
        variants.append(build_variant(baseline_name, bspecs))

    flat_cands = _flatten(args.candidate)
    for idx, spec in enumerate(flat_cands):
        default = f"candidate{idx + 1}" if len(flat_cands) > 1 or variants and args.candidate and idx > 0 else "candidate"
        if args.label and len(flat_cands) == 1 and not ("=" in spec and not os.path.exists(spec)):
            default = args.label[0]
        elif args.label and idx < len(args.label):
            default = args.label[idx]
        name, paths = _split_name_spec(spec, default)
        variants.append(build_variant(name, paths))
        cand_names.append(name)

    for spec in args.variant:
        if "=" not in spec:
            ap.error(f"--variant expects NAME=PATH, got {spec!r}")
        name, paths = spec.split("=", 1)
        variants.append(build_variant(name, [paths]))
        cand_names.append(name)

    for d in args.dirs:
        name = Path(d.rstrip("/")).name or d
        variants.append(build_variant(name, [d]))

    variants = [v for v in variants if v.by_metric or v.extra]
    if not variants:
        ap.error("No benchmark samples found in supplied paths")

    cols_map = collect_columns(variants)
    col_order = [v.name for v in variants] + [c for c in sorted(cols_map) if c not in {v.name for v in variants}]

    rows = compute_rows(cols_map)
    if args.suite:
        prefixes = tuple(args.suite)
        rows = [r for r in rows if r.metric_id.startswith(prefixes)]

    baseline_col = args.baseline_col
    if baseline_col is None:
        baseline_col = variants[0].name if variants else col_order[0]
    if baseline_col not in col_order:
        # Fall back to first matching column with prefix
        matches = [c for c in col_order if c.startswith(baseline_col)]
        baseline_col = matches[0] if matches else col_order[0]

    cand_cols = [n for n in cand_names if n in col_order and n != baseline_col]
    if not cand_cols:
        cand_cols = [c for c in col_order if c != baseline_col]

    if args.format == "json":
        payload = {
            "baseline": baseline_col,
            "columns": col_order,
            "metrics": [
                {
                    "metric_id": r.metric_id,
                    "higher_is_better": r.hib,
                    "stats": {c: vars(s) for c, s in r.stats.items()},
                    "verdicts": {cc: verdict(r.stats[cc], r.stats[baseline_col], r.hib)
                                 for cc in cand_cols if cc in r.stats and baseline_col in r.stats},
                }
                for r in rows
            ],
        }
        out_text = json.dumps(payload, indent=2) + "\n"
    elif args.format == "tsv":
        lines = ["metric_id\tcolumn\tmedian\tmin\tmax\tcv_pct\tunit"]
        for r in rows:
            for c in col_order:
                if c in r.stats:
                    s = r.stats[c]
                    lines.append(f"{r.metric_id}\t{c}\t{s.median:.6f}\t{s.lo:.6f}\t{s.hi:.6f}\t{s.cv_pct:.3f}\t{'hib' if r.hib else 'lib'}")
        out_text = "\n".join(lines) + "\n"
    else:
        out_text = render_markdown(rows, col_order, baseline_col, cand_cols)

    if args.out:
        Path(args.out).parent.mkdir(parents=True, exist_ok=True)
        Path(args.out).write_text(out_text, encoding="utf-8")
    sys.stdout.write(out_text)
    return 0


if __name__ == "__main__":
    raise SystemExit(run_cli())
