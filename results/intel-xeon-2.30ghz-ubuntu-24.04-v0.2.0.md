# Intel Xeon @ 2.30 GHz / Ubuntu 24.04 / v0.2.0

Bu sonuçlar verildi. Historical Platform B record for yimalloc `v0.2.0`.

## Host

- CPU: Intel Xeon @ 2.30 GHz, 2 vCPUs
- OS: Ubuntu 24.04, Linux `6.18.57`
- libc: glibc `2.39`
- Rival: libmimalloc `2.1.2`

## Headline results

- Overall 32-metric geomean: **1.257x vs mimalloc / 1.766x vs glibc**
- `alloc_churn` geomean: **1.016x vs mimalloc / 1.996x vs glibc**
- 12-thread idle RSS final: **2.14 MiB**

Full tables remain in [`BENCHMARKS.md`](../BENCHMARKS.md) Platform B.
