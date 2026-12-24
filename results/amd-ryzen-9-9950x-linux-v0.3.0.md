# AMD Ryzen 9 9950X / Linux / v0.3.0

Bu sonuçlar verildi. Historical Platform E record for yimalloc `v0.3.0`.

## Host

- CPU: AMD Ryzen 9 9950X, 8-vCPU VMware guest
- OS: Linux `7.0.0-48-generic`
- libc: glibc `2.43`

## Headline results

| Suite | Geomean vs System |
|---|---:|
| `alloc_churn` | **1.9697x** |
| `micro` | **1.7119x** |
| `mixed` | **1.3729x** |
| `replay` | **3.2997x** |
| `multithread` | **4.6793x** |
| `procon` | **5.0860x** |
| `realloc` | 0.8216x |

Full tables remain in [`BENCHMARKS.md`](../BENCHMARKS.md) Platform E.
