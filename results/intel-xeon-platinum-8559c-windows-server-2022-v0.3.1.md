# Intel Xeon Platinum 8559C / Windows Server 2022 / v0.3.1

Bu sonuçlar verildi. This file is the machine-named measurement record for
`INTEL(R) XEON(R) PLATINUM 8559C` running Windows Server 2022 Datacenter on
yimalloc `v0.3.1`.

## Host

| Item | Value |
|---|---|
| CPU | Intel Xeon Platinum 8559C, 4 cores / 4 logical processors, 2400 MHz |
| RAM | 16 GiB (`17175719936` bytes physical) |
| OS | Microsoft Windows Server 2022 Datacenter, `10.0.20348`, 64-bit |
| rustc | `1.100.1 (20ddd0171 2026-11-25)` |
| Backend | native Windows `VirtualAlloc` (`src/os/windows/`) |
| Protocol | `powershell -File benches/run_all.ps1 -Full -RssCompare`, default features, release profile |
| Captured | `2026-12-24T10:30:05Z` |

## Tests

Bu sonuçlar verildi. Native Windows `cargo test` default, `hardening`, `c-abi`,
`hardening-quarantine`, `system-backing`, and the stable full feature list all
passed. Clippy `-D warnings` passed for default and the stable full list.

## Benchmarks vs `std::alloc::System`

Values are medians. Speedup above `1.0x` means yimalloc is faster.

| Suite | yimalloc | System | Speedup |
|---|---:|---:|---:|
| `alloc_churn` 16 B | 7.225 ns | 39.676 ns | **5.491x** |
| `alloc_churn` 64 B | 7.266 ns | 40.378 ns | **5.557x** |
| `alloc_churn` 1024 B | 7.191 ns | 39.458 ns | **5.487x** |
| `alloc_churn_aligned` 1024/1024 | 7.191 ns | 46.001 ns | **6.397x** |
| `micro` 64 B | 6.593 ns | 38.109 ns | **5.780x** |
| `mixed` mixed | 47.559 ns | 319.760 ns | **6.723x** |
| `large` 64 KiB | 63.710 ns | 176.260 ns | **2.767x** |
| `large` 1 MiB | 921.300 ns | 209556.490 ns | **227.46x** |
| `large` 8 MiB | 10995.000 ns | 1460425.750 ns | **132.83x** |
| `multithread` scratch 4T | 345.86 Mops/s | 28.09 Mops/s | **12.312x** |
| `procon` 4T | 68.009 Mops/s | 11.076 Mops/s | **6.140x** |
| `replay` small_churn | 5.908 ns | 28.494 ns | **4.823x** |
| `realloc` grow_shrink | 25024.210 ns | 3271.574 ns | 0.131x |
| `realloc` fragmented_rotate | 10829.072 ns | 610.488 ns | 0.056x |

`realloc` is the measured lose on this host: Windows `realloc` currently copies
except for same-size and standalone shrink-in-place.

## RSS

| Phase | yimalloc RSS | System RSS |
|---|---:|---:|
| allocate | 228540416 B | 223404032 B |
| free_all | 12877824 B | 9580544 B |
| post_blowout_purge | 5996544 B | 13684736 B |

Raw `BENCH|` rows are preserved in the local
`target/bench-results/20261224T102824Z_full/` run directory.
