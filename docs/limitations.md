# Known limitations / threat model

Each bullet is one factual statement plus the code that proves it.

- **`hardening` detects corrupted links and double frees, not use-after-free writes.** The XOR masks are validated only when a link is decoded (`src/classical.rs`, `next_of`/`chain_link`/`mix_mask`) and the `alloc_bits` bitmap only catches a second free while the bit is clear (`src/classical.rs`, `hardening_alloc_bit`/`dealloc_small`); a write through a freed pointer after the allocator reuses it is not detected.
- **There is no quarantine.** `dealloc_small` pushes the freed block onto the thread's LIFO `bin.head` immediately (`src/classical.rs`), so the next same-class allocation usually returns the just-freed address.
- **Guard pages exist only on the `standalone_mmap` path and only under `hardening`.** `standalone_mmap` brackets the mapping with `PROT_NONE` pages under `#[cfg(feature = "hardening")]` (`src/os.rs`), while pooled 64 KiB pages and `LargeBins` pages have no guards.
- **`purge()` is partial, by design.** It drains, in this order: (1) every retained `classical::Central::empty_page` (one page per class), (2) the 12 global `LARGE_BINS_GLOBAL` buckets (8 MiB warm cap), (3) `MADV_DONTNEED` over the small-pool dirty free slices and the large-pool dirty free granules (documented on `purge` at `src/lib.rs:34-76`). It deliberately does **not** drain: per-thread `Tcache` bins/spares and the 8-slot / 4 MiB `Tcache.large`, the lock-free `TRANSFER` rings, any `x-*` experimental state, one fully-empty hysteresis segment per OS pool plus the resident segment tables, or standalone huge `mmap`s (already returned at `free`). The return value is an upper bound: stage 2's blocks are advised again by stage 3, so their bytes can be counted twice.
- **No per-thread Tcache byte budget.** A live thread may retain ~**6.02 MiB** (0.67 MiB of `bins` + 1.35 MiB of `spares` + 4.0 MiB large cache) until it exits; the intended ≤256 KiB/thread budget was **not** implemented in 0.1.1. Measured: with 12 worker threads parked and 143.21 MiB of mandatory live blocks, VmRSS stays ~230 MB after `purge()`; after the threads exit another 13.48 MiB is returned and RSS falls 48.86 -> 23.11 MB (`reports/2026-11-29/rss/REPORT.md`).
- **THP policy is a hint and unexercised here.** The host runs THP in `[madvise]` mode. Pool segments and `c-abi` `LARGE_MAP` chunks call `MADV_NOHUGEPAGE` behind the compile-time `ADVISE_NOHUGEPAGE = true` switch (`src/os.rs:439-458`; call sites `:964`, `:1329`, `:1816`), but no test on this host runs with THP `always`, so the idle-RSS effect of that advice is unmeasured.
- **No `__libc_malloc`/`__libc_free`/`__libc_memalign` interposition.** The preload shim deliberately omits them because glibc-internal callers can mismatch with interposed ones, which is riskier than omitting the symbols (`preload/src/lib.rs`, "Export-surface policy notes").
- **Experimental modules are not fork-safe.** `x-freelist`, `x-slab`, `x-arena`, and `x-bitmap` use `std::sync::Mutex` (`src/experimental/freelist.rs`, `slab.rs`, `arena.rs`, `bitmap.rs`), are absent from `atfork_prepare` (`src/lib.rs` -> `classical::atfork_prepare` + `os::atfork_prepare` only), and never return pages to the OS in steady state.
- **`preload/` is not published, so the C-only convenience symbols are absent from the crates.io tarball.** `preload/Cargo.toml` sets `publish = false`, and `cargo package --list --allow-dirty` shows no `preload/` entries (the only C path in the tarball is `src/cabi.rs`, compiled under `c-abi`). Enabling `c-abi` from crates.io gives Rust-callable `yimalloc::cabi::yi_c_*` functions but no `#[no_mangle]` symbols; the standard C names (`malloc`, `free`, `cfree`, `calloc`, `realloc`, `reallocarray`, `posix_memalign`, `aligned_alloc`, `memalign`, `valloc`, `pvalloc`, `malloc_usable_size`) and the convenience exports `free_sized`, `free_aligned_sized`, `_ZdlPv`, `_ZdaPv`, `_ZdlPvm`, `_ZdaPvm`, `malloc_trim` exist only when `preload/` is built from a git checkout via `cargo build --release --manifest-path preload/Cargo.toml` (`preload/src/lib.rs`, `#[no_mangle]` exports at `:77-264`).
- **No macOS/Windows backend.** Non-Linux targets take the `std::alloc::System` fallback `mod imp` (`src/os.rs`), which delegates every operation straight to `System`.
- **Interior page size is fixed at 64 KiB, while OS page arithmetic uses a runtime-detected page size.** The small page is the compile-time `PAGE_SIZE = 64 KiB` (`src/os.rs`); C-ABI `valloc`/`pvalloc` use `os::page_size()` (detected from `AT_PAGESZ` with a 4096 fallback) for OS page rounding (`src/cabi.rs`).
- **`SEG_BITMAP` is `c-abi`-only and reserves 16 MiB of VA.** `SEG_BITMAP_BYTES` covers 2^27 2 MiB segments (48-bit VA) and is lazily faulted (`src/os.rs`), so it costs no RSS until touched.
- **`MAX_CHAINS` caps central retention at 2 chains per class.** `refill`/return paths keep at most `MAX_CHAINS[c].min(2)` chains on `CENTRAL[c]` (`src/classical.rs`), so a burst larger than that spills to pages and page reclaim rather than being cached centrally.

- **Benchmarks are single-host, 8-vCPU VM, no turbo/frequency control.** `cpufreq` governor, turbo and
  `/sys/fs/cgroup/cpu.max` were unreadable in the measurement VM, so frequency scaling could not be
  pinned. The measured noise floor is **CV 14.5 %** on glibc's own hot-path row; differences below that
  are reported as ties. Proof and method: `reports/2026-11-28/bench-v2/protocol.txt` and `scorecard.md`.
- **Benchmarks use 5 process reps, not a long multi-hour campaign.** Each (bench, variant) is 5
  independent processes at `YIMALLOC_BENCH_OPS=100000` (harness default is 200000); higher rep counts
  would narrow the confidence interval but not change the verdicts reported.
- **No aarch64 / 16 KiB / 64 KiB-page kernel measurements.** All benchmark numbers are x86_64 with 4 KiB
  pages, so the large-page behaviour fixed in this cycle remains unmeasured on real hardware.
- **`x-*` feature routes are not benchmarked.** The measured build is the default (classical) route;
  `x-freelist`, `x-transfer`, `x-slab`, `x-arena`, `x-bitmap` have no performance numbers.
- **RSS is not comparable across allocators in this harness.** `rss` emits only `alloc=classical` rows,
  with no interposable `system` path, so no cross-allocator RSS comparison is claimed.
- **8 MiB+ objects are a known architectural weakness.** `LARGE_POOL_MAX` is 1 MiB, so larger objects pay
  an `mmap`+`munmap` pair per operation; measured at 665x slower than glibc for 8 MiB churn
  (`reports/2026-11-28/bench-v2/proof/syscall-counts.txt`). This is a deliberate speed-vs-RSS trade-off.

- **Application-level benchmarks are synthetic-realistic, not production traces.** The 7 apps in
  `reports/2026-11-28/rust-app/` use `HashMap`/`Vec`/`BTreeMap`/`String`/`sort`/threads/`Box<[u8]>` with fixed
  seeds; there is no network, file I/O, or server-style arena churn. The measured **3-22 % allocation-time
  share** is therefore a property of these workloads, not a universal constant: a program that allocates more
  per unit of useful work will show a larger allocator effect, one that allocates less a smaller one.
- **Allocator-choice conclusions are single-host and single-architecture.** x86_64, 8 vCPU, 4 KiB pages,
  glibc 2.43, Linux 7.0.0-44; no aarch64 and no 16/64 KiB-page kernel was tested. The aarch64 page-size fix is
  verified by code inspection and tests, not by running on aarch64.
- **The `mimalloc`-crate comparison includes a Rust->C FFI call.** `libmimalloc-sys` compiles C with `cc` to
  plain object files, so no LTO can inline `mi_malloc_aligned`/`mi_free` (23/88 indirect call sites observed).
  Those numbers are "mimalloc used from Rust through this crate", not the mimalloc core in isolation; the
  `LD_PRELOAD` numbers in `reports/2026-11-28/rust-vs/` are the separate C-boundary framing.
- **The optional C-ABI/preload fast-path optimisation was deferred, not implemented and not measured.** No
  optimisation is claimed. Nothing was edited, so nothing needed reverting.
- **Allocation-time share is an ESTIMATE, not a measurement.** It multiplies allocation counts by the
  7.6-10.1 ns/op band from `reports/2026-11-28/bench-v2/`; it is an upper bound. For the 8-thread
  `threads_reduce` app it is invalid outright (single-threaded ns/op vs parallel app) and is reported as such.
