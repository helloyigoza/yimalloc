#!/usr/bin/env python3
"""Summarise /root/yimalloc/reports/2026-11-29/rss/*.log -> summary.tsv + medians."""
import glob
import os
import re
import statistics
from collections import defaultdict

OUT = "/root/yimalloc/reports/2026-11-29/rss"
CONFIG_LABEL = {
    "010": "0.1.0-c961951-nopurge",
    "fec": "0.1.0-fec54ff-prefix",
    "sys": "glibc-System",
    "wip": "0.1.1-wip-snapshot",
    "wiproot": "0.1.1-wip-live",
}
ORDER = ["010", "fec", "sys", "wip", "wiproot"]
STAGES = ["start", "pre_purge", "post_purge", "after_join", "final"]
CATS = ["small", "medium", "large"]

rows = []
purge = defaultdict(list)
delta = defaultdict(list)


def parse(path):
    text = open(path).read()
    stage_rows = []
    for line in text.splitlines():
        if not line.startswith("config="):
            continue
        kv = dict(re.findall(r"(\w+)=(\S+)", line))
        st = kv.get("stage")
        if st in STAGES and "vmrss_kb" in kv:
            stage_rows.append((st, int(kv["vmrss_kb"]), int(kv["vmhwm_kb"])))
    d = None
    m = re.search(r"stage=delta delta_kb=(-?\d+)", text)
    if m:
        d = int(m.group(1))
    p = []
    for i in (1, 2, 3):
        m = re.search(rf"stage=purge{i} bytes=(\d+)", text)
        p.append(int(m.group(1)) if m else 0)
    m = re.search(r"stage=purge_total bytes=(\d+)", text)
    pt = int(m.group(1)) if m else 0
    fp = []
    for i in (1, 2, 3):
        m = re.search(rf"stage=final_purge{i} bytes=(\d+)", text)
        fp.append(int(m.group(1)) if m else 0)
    m = re.search(r"stage=final_purge_total bytes=(\d+)", text)
    fpt = int(m.group(1)) if m else 0
    return stage_rows, d, p, pt, fp, fpt


# ---- main mixed runs ----
for cfg in ORDER:
    for rep in range(1, 6):
        path = os.path.join(OUT, f"{cfg}.r{rep}.log")
        if not os.path.exists(path):
            print(f"MISSING {path}")
            continue
        sr, d, p, pt, fp, fpt = parse(path)
        for st, rss, hwm in sr:
            rows.append((cfg, st, rep, rss, hwm))
        if d is not None:
            delta[cfg].append(d)
        purge[cfg].append((*p, pt, *fp, fpt))

tsv = os.path.join(OUT, "summary.tsv")
with open(tsv, "w") as f:
    f.write("config\tstage\trep\tvmrss_kb\tvmhwm_kb\n")
    for cfg, st, rep, rss, hwm in sorted(rows, key=lambda r: (ORDER.index(r[0]), STAGES.index(r[1]), r[2])):
        f.write(f"{cfg}\t{st}\t{rep}\t{rss}\t{hwm}\n")
print(f"wrote {tsv} ({len(rows)} rows)")

def med(vals):
    return statistics.median(vals) if vals else float("nan")

print("\n=== MEDIAN VmRSS per config/stage ===")
print(f"{'config':22s} " + " ".join(f"{s:>17s}" for s in STAGES))
for cfg in ORDER:
    cells = []
    for st in STAGES:
        v = [r[3] for r in rows if r[0] == cfg and r[1] == st]
        cells.append(f"{med(v)/1024:10.2f}MB" if v else f"{'-':>17s}")
    print(f"{CONFIG_LABEL[cfg]:22s} " + " ".join(cells))

print("\n=== DETAIL: min/median/max VmRSS (MB) ===")
for cfg in ORDER:
    print(f"-- {CONFIG_LABEL[cfg]}")
    for st in STAGES:
        v = [r[3] for r in rows if r[0] == cfg and r[1] == st]
        if not v:
            continue
        print(f"   {st:11s} min={min(v)/1024:8.2f}  med={med(v)/1024:8.2f}  max={max(v)/1024:8.2f}  (n={len(v)})")

print("\n=== pre -> post purge DELTA (VmRSS) ===")
print(f"{'config':22s} {'pre_MB':>9s} {'post_MB':>9s} {'d_MB':>8s} {'d_kb_med':>9s} {'range':>16s} {'ret_MiB':>8s} {'final_MB':>9s}")
for cfg in ORDER:
    pre = [r[3] for r in rows if r[0] == cfg and r[1] == "pre_purge"]
    post = [r[3] for r in rows if r[0] == cfg and r[1] == "post_purge"]
    fin = [r[3] for r in rows if r[0] == cfg and r[1] == "final"]
    if not pre:
        continue
    dv = delta.get(cfg, [])
    pv = [t[3] for t in purge[cfg]]
    print(f"{CONFIG_LABEL[cfg]:22s} {med(pre)/1024:9.2f} {med(post)/1024:9.2f} "
          f"{(med(post)-med(pre))/1024:8.2f} {med(dv):9.0f} "
          f"{f'{min(dv)}..{max(dv)}':>16s} {med(pv)/1048576:8.2f} {med(fin)/1024:9.2f}")

print("\n=== PURGE byte returns per rep (MiB): purge1/2/3 | final_purge1/2/3 ===")
for cfg in ORDER:
    if not purge.get(cfg):
        continue
    print(f"-- {CONFIG_LABEL[cfg]}")
    for i, t in enumerate(purge[cfg], 1):
        print(f"   r{i}: {t[0]/1048576:7.2f} {t[1]/1048576:5.2f} {t[2]/1048576:5.2f} "
              f"total={t[3]/1048576:7.2f} | {t[4]/1048576:7.2f} {t[5]/1048576:5.2f} {t[6]/1048576:5.2f} "
              f"total={t[7]/1048576:7.2f}")
    tt = [x[3] for x in purge[cfg]]
    ff = [x[7] for x in purge[cfg]]
    print(f"   median: parked-purge={med(tt)/1048576:.2f} MiB  final-purge={med(ff)/1048576:.2f} MiB")

# ---- per-category runs ----
print("\n=== PER-CATEGORY attribution (median of 3 reps, VmRSS MB) ===")
print(f"{'config':22s} {'cat':8s} {'pre':>8s} {'post':>8s} {'join':>8s} {'final':>8s} "
      f"{'d_purge_MB':>10s} {'purge1_MiB':>10s}")
for cfg in ("fec", "wiproot"):
    for cat in CATS:
        vals = defaultdict(list)
        p1 = []
        for r in range(1, 4):
            path = os.path.join(OUT, f"cat-{cfg}-{cat}.r{r}.log")
            if not os.path.exists(path):
                continue
            sr, d, p, pt, fp, fpt = parse(path)
            for st, rss, hwm in sr:
                vals[st].append(rss)
            p1.append(p[0])
        if not vals:
            continue
        g = lambda s: med(vals.get(s, [])) / 1024
        print(f"{CONFIG_LABEL[cfg]:22s} {cat:8s} {g('pre_purge'):8.2f} {g('post_purge'):8.2f} "
              f"{g('after_join'):8.2f} {g('final'):8.2f} {g('post_purge')-g('pre_purge'):10.2f} "
              f"{med(p1)/1048576:10.2f}")
