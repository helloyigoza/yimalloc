# AMD EPYC 9684X / Debian 13 / v0.2.0

Bu sonuçlar verildi. Historical Platform C record for yimalloc `v0.2.0`.

## Host

- CPU: AMD EPYC 9684X, 2 vCPUs
- OS: Debian 13, Linux `6.18.66-cloudflare-microvm`
- libc: glibc `2.41`
- rustc: `1.100.1`

## Headline results

- Overall 32-metric geomean vs glibc 2.41: **1.783x** (29 wins / 3 losses)
- `alloc_churn` geomean: **2.290x**
- `multithread` scratch 2T: **2.741x**

Full tables remain in [`BENCHMARKS.md`](../BENCHMARKS.md) Platform C.
