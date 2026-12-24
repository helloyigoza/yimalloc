#!/usr/bin/env python3
"""Unit tests for tools/bench_compare.py (stdlib unittest only)."""

from __future__ import annotations

import json
import math
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

TOOLS_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(TOOLS_DIR))

import bench_compare as bc  # noqa: E402


def bench_line(suite: str, alloc: str, **fields: str) -> str:
    parts = [f"suite={suite}", f"alloc={alloc}"]
    parts += [f"{k}={v}" for k, v in fields.items()]
    return "BENCH|" + "|".join(parts)


class TestBenchParsing(unittest.TestCase):
    def test_parse_alloc_churn_median_and_rounds(self):
        with tempfile.TemporaryDirectory() as td:
            d = Path(td)
            for p in range(5):
                # Keep 5 separate process logs in 5 subdirectories.
                sub = d / f"proc{p}"
                sub.mkdir()
                block = [
                    bench_line("alloc_churn", "classical", size="64", align="16",
                               round="1", metric="ns_per_op", value=str([9.0, 10.0, 10.5, 9.5, 10.2][p] * 0.9)),
                    bench_line("alloc_churn", "classical", size="64", align="16",
                               metric="ns_per_op", value=str([9.0, 10.0, 10.5, 9.5, 10.2][p]), mops="100",
                               stat="median"),
                    bench_line("alloc_churn", "system", size="64", align="16",
                               round="1", metric="ns_per_op", value="12.0"),
                    bench_line("alloc_churn", "system", size="64", align="16",
                               metric="ns_per_op", value="12.0", stat="median"),
                ]
                (sub / f"run_{p}.log").write_text("\n".join(block) + "\n")
            cand = bc.build_variant("yimalloc", [str(d)])
            st = bc.compute_stats(cand.by_metric["alloc_churn|ns_per_op|align=16|size=64"])
            self.assertIsNotNone(st)
            assert st is not None
            self.assertEqual(st.n, 5)
            self.assertAlmostEqual(st.median, 10.0)
            self.assertAlmostEqual(st.lo, 9.0)
            self.assertAlmostEqual(st.hi, 10.5)
            self.assertIn("System", cand.extra)
            sys_st = bc.compute_stats(cand.extra["System"]["alloc_churn|ns_per_op|align=16|size=64"])
            assert sys_st is not None
            self.assertAlmostEqual(sys_st.median, 12.0)

    def test_parse_latency_percentiles_realloc_multithread_procon_replay_rss(self):
        text = "\n".join([
            bench_line("latency", "classical", size="64", mode="batch", metric="p99", value_ns="1234"),
            bench_line("latency", "system", size="64", mode="batch", metric="p99", value_ns="1500"),
            bench_line("realloc", "classical", pattern="grow_shrink", metric="ns_per_op", value="42.5", stat="median"),
            bench_line("multithread", "classical", scenario="scratch", threads="8", ops_per_s="123456.0", stat="median"),
            bench_line("procon", "classical", scenario="spsc", threads="4", mops="50.5", stat="median"),
            bench_line("replay", "classical", workload="small_churn", metric="ns_per_op", value="80.0"),
            bench_line("rss", "classical", phase="peak", threads="4", rss_bytes="10485760", fragmentation_ratio="1.2"),
            "APP|workload=vec_churn|impl=yimalloc|ns_per_op=321.5|checksum=99",
            "BENCH|suite=app|workload=vec_churn|impl=yimalloc|ns_op=321.5",
            "RSS|stage=after_global_purge|impl=yimalloc|threads=12|vmrss_kib=20480|vmhwm_kib=25000|lazyfree_kib=0|anon_kib=19000",
        ])
        samples = bc.samples_from_text(text)
        by_mid = {}
        for s in samples:
            by_mid.setdefault(s.metric_id, []).append(s)
        self.assertIn("latency|p99|mode=batch|size=64", by_mid)
        self.assertIn("realloc|ns_per_op|pattern=grow_shrink", by_mid)
        self.assertIn("multithread|ops_per_s|scenario=scratch|threads=8", by_mid)
        self.assertTrue(by_mid["multithread|ops_per_s|scenario=scratch|threads=8"][0].higher_is_better)
        self.assertIn("procon|mops|scenario=spsc|threads=4", by_mid)
        self.assertIn("replay|ns_per_op|workload=small_churn", by_mid)
        self.assertIn("rss_harness|vmrss_kib|stage=after_global_purge|threads=12", by_mid)
        app = [s for s in samples if s.metric_id.startswith("app|")]
        # Both APP| and BENCH|suite=app describe the same metric -> 2 observations.
        self.assertEqual(len(app), 2)


class TestStatisticsAndVerdicts(unittest.TestCase):
    def _stats(self, vals):
        samples = [bc.Sample(impl="x", metric_id="m", value=v, is_summary=True) for v in vals]
        st = bc.compute_stats(samples)
        assert st is not None
        return st

    def test_non_overlapping_win_lose_and_overlap_tie(self):
        ref = self._stats([10.0, 10.5, 11.0])
        win = self._stats([7.0, 7.5, 8.0])
        lose = self._stats([13.0, 13.5, 14.0])
        tie = self._stats([10.2, 11.5, 12.0])  # overlaps [10.0, 11.0]
        touch = self._stats([11.0, 11.5, 12.0])  # touches at 11.0 -> overlap
        self.assertEqual(bc.verdict(win, ref, False), "WIN")
        self.assertEqual(bc.verdict(lose, ref, False), "LOSE")
        self.assertEqual(bc.verdict(tie, ref, False), "TIE")
        self.assertEqual(bc.verdict(touch, ref, False), "TIE")
        # Higher-is-better (ops/s) flips direction.
        href = self._stats([100.0, 105.0, 110.0])
        hwin = self._stats([120.0, 125.0, 130.0])
        hlose = self._stats([80.0, 85.0, 90.0])
        self.assertEqual(bc.verdict(hwin, href, True), "WIN")
        self.assertEqual(bc.verdict(hlose, href, True), "LOSE")

    def test_cv_and_median_of_process_medians(self):
        st = self._stats([10.0, 20.0, 30.0])
        self.assertAlmostEqual(st.median, 20.0)
        self.assertAlmostEqual(st.mean, 20.0)
        # sample stdev = 10, cv = 50%
        self.assertAlmostEqual(st.cv_pct, 50.0)

    def test_geomean_math_and_ratio_direction(self):
        # 32 metrics, candidate 2x faster on each (ns ref=20, cand=10 -> ratio 2.0)
        ratios = [bc.speedup_ratio(10.0, 20.0, False) for _ in range(32)]
        assert all(r is not None for r in ratios)
        self.assertAlmostEqual(bc.geomean(ratios), 2.0, places=9)
        # Mixed 2.0 and 0.5 -> geomean 1.0
        mixed = [2.0, 0.5, 4.0, 0.25]
        self.assertAlmostEqual(bc.geomean(mixed), 1.0, places=9)
        # Higher-is-better: 200 vs 100 ops/s -> 2.0x
        self.assertAlmostEqual(bc.speedup_ratio(200.0, 100.0, True), 2.0)
        self.assertIsNone(bc.geomean([]))

    def test_missing_metric_handling_and_geomean_count(self):
        with tempfile.TemporaryDirectory() as td:
            d = Path(td)
            (d / "base.log").write_text("\n".join([
                bench_line("micro", "classical", size="16", align="8", value="10", metric="ns_per_op", stat="median"),
                bench_line("micro", "classical", size="32", align="8", value="20", metric="ns_per_op", stat="median"),
            ]) + "\n")
            (d / "cand.log").write_text("\n".join([
                bench_line("micro", "classical", size="16", align="8", value="8", metric="ns_per_op", stat="median"),
                # size=32 missing in candidate
            ]) + "\n")
            vb = bc.build_variant("baseline", [str(d / "base.log")])
            vc = bc.build_variant("candidate", [str(d / "cand.log")])
            cols = bc.collect_columns([vb, vc])
            rows = bc.compute_rows(cols)
            self.assertEqual(len(rows), 2)
            matched = [r for r in rows if "baseline" in r.stats and "candidate" in r.stats]
            self.assertEqual(len(matched), 1)
            md = bc.render_markdown(rows, [v.name for v in [vb, vc]], "baseline", ["candidate"])
            self.assertIn("MISSING", md)
            self.assertIn("1/1", md)


class TestExternalFormatsAndCli(unittest.TestCase):
    def test_tsv_and_json_formats(self):
        tsv = (
            "suite\tmetric\timpl\tmedian\tmin\tmax\tunit\thigher_is_better\n"
            "app\tworkload=vec_churn\tyimalloc\t100.0\t95.0\t105.0\tns\tfalse\n"
            "app\tworkload=vec_churn\tmimalloc\t90.0\t88.0\t92.0\tns\tfalse\n"
        )
        s = bc.samples_from_tsv(tsv)
        self.assertEqual(len(s), 2)
        self.assertEqual(s[0].lo, 95.0)
        self.assertEqual(s[0].hi, 105.0)
        self.assertFalse(s[0].higher_is_better)

        j = json.dumps({
            "impl": "yimalloc",
            "metrics": [
                {"suite": "app", "metric": "workload=box_tree", "median": 50.0, "min": 48, "max": 53},
            ],
        })
        js = bc.samples_from_json(j)
        self.assertEqual(len(js), 1)
        self.assertEqual(js[0].impl, "yimalloc")
        self.assertAlmostEqual(js[0].value, 50.0)

    def test_cli_end_to_end_out_file(self):
        with tempfile.TemporaryDirectory() as td:
            d = Path(td)
            bdir = d / "base"
            cdir = d / "cand"
            bdir.mkdir()
            cdir.mkdir()
            (bdir / "p0.log").write_text(
                bench_line("alloc_churn", "classical", size="64", align="16", metric="ns_per_op", value="12.0", stat="median") + "\n"
                + bench_line("alloc_churn", "system", size="64", align="16", metric="ns_per_op", value="15.0", stat="median") + "\n"
            )
            (cdir / "p0.log").write_text(
                bench_line("alloc_churn", "classical", size="64", align="16", metric="ns_per_op", value="9.0", stat="median") + "\n"
            )
            out = d / "report.md"
            import contextlib, io
            with contextlib.redirect_stdout(io.StringIO()):
                rc = bc.run_cli(["--baseline", str(bdir), "--candidate", f"cand={cdir}",
                                 "--label", "cand", "--out", str(out)])
            self.assertEqual(rc, 0)
            text = out.read_text()
            self.assertIn("WIN", text)
            self.assertIn("Geomean vs `System`", text)

    def test_bench_dict_latency_and_hib(self):
        # Direct helper coverage for speedup ratios with 32-metric geomean N/M.
        ratios = [bc.speedup_ratio(20.0, 10.0, False) for _ in range(32)]
        self.assertAlmostEqual(bc.geomean(ratios), 0.5, places=9)


if __name__ == "__main__":
    unittest.main()
