# AMD Ryzen 9 9950X / Ubuntu 26.04 / 0.1.x

Bu sonuçlar verildi. Historical Platform A record for yimalloc `0.1.x`.

## Host

- CPU: AMD Ryzen 9 9950X, 8 vCPUs online `0-7`
- OS: Ubuntu 26.04, Linux `7.0.0-43-generic`
- libc: glibc `2.43`
- rustc: `1.100.0`

## Headline results

| Benchmark | yimalloc (`0.1.x`) | glibc | mimalloc v3.2.8 | jemalloc 5.3 |
|---|---:|---:|---:|---:|
| `alloc_churn` 16 B | 3.89 ns | 5.97 ns | 5.63 ns | 9.27 ns |
| `multithread` scratch 8T | 924.42 Mops/s | 221.34 Mops/s | 569.66 Mops/s | 450.23 Mops/s |
| `procon` 8T | 204.45 Mops/s | 17.51 Mops/s | 87.57 Mops/s | 83.42 Mops/s |

Full tables remain in [`BENCHMARKS.md`](../BENCHMARKS.md) Platform A.
