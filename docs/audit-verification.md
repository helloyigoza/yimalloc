# Audit verification — claim-by-claim (read-only phase, 2026-11-28)

This document records the **read-only** verification of a prior audit report
against the tree at commit `c961951`. Line numbers here are **PRE-FIX**: they
describe the code as audited, before the remediation recorded in
[`remediation-report.md`](remediation-report.md). Post-fix locations live in
that report, not here.

The `v0.3.1` tree later split those monoliths into `src/classical/`,
`src/os/`, `src/cabi/`, `src/stats/`, and `src/profile/`. Paths below are the
audited `0.1.0` layout. Current design notes: [`internals.md`](internals.md).

## Methodology

* Four disjoint scopes, one `explore` worker each, in a single parallel wave,
  with a strictly read-only brief (no edits, no cargo, no network):
  * **W1** `src/classical.rs`, `src/class.rs`, `src/experimental/*` —
    session `ses_ddca26907524jPMMwP2Hsy7cpU`
  * **W2** `src/os.rs`, `src/sync.rs`, `src/stats.rs` —
    session `ses_ddca24a8b315T1L9lRTs9kaoZV`
  * **W3** `src/lib.rs`, `src/cabi.rs`, `preload/**`, `Cargo.toml` —
    session `ses_ddca231bf0a4xWDQcxqaLxNZkN`
  * **W4** `tests/**`, `benches/**`, `docs/**`, `README.md`,
    `BENCHMARKS.md`, `TEST_RESULTS.md` —
    session `ses_ddca216b3db4OkmhPX6Q3TBbRp`
* Every claim was required to return `VERDICT | file:line | quoted source |
  correction`, with `VERIFIED / PARTLY / FALSE / NOT FOUND / UNCLEAR`.
* The three P0 items were re-read independently by the coordinator and were not
  accepted on a worker's word; one worker finding (a production "undersized
  block from bin reuse") was **retracted** after tracing
  `src/lib.rs:311-324` `big_sys_layout`, which canonicalises every production
  large layout.
* No second wave was needed: nothing remained `UNCLEAR` except one sub-fact
  (the `% 88` test indexing inside C13), reported as unconfirmed.
* Attestation: no file was created, modified or deleted during this phase; no
  `cargo`/test/miri/benchmark run; no network.

## Tallies

**52 VERIFIED, 9 PARTLY, 2 FALSE, 0 NOT FOUND** (plus one identifier inside a
VERIFIED claim, `dirty_hint`, that never existed).

## W1 — `classical.rs` / `class.rs` / `experimental/*`

| # | Verdict | Pre-fix evidence | Correction / note |
|---|---|---|---|
| C1 | VERIFIED (hardening cfg) | `classical.rs:219-224` `(((block >> 4) ^ hardening_cookie()) & !0xF) \| 1`; `:273`, `:294` `raw ^ freelist_mask(block ^ 0x10)` | `^0x10` flips block bit 4 → `>>4` maps it to bit 0 → `& !0xF` clears it, so both domains get the same mask and address bits 0..7 contribute nothing |
| C2 | **PARTLY** | `:145-147` formula exact; `:130-136`; `:138` `assert!(size_of::<PageHdr>() == 16)`; `PageMeta` 48 B `:118-128` | **PageFull is 64 B, not ~72**; hardening adds 64×`AtomicU64` ⇒ 576 B. All numeric consequences correct: 16384→3 blocks (25 %), 8192→7, 4096→15, 14336→4 blocks with ~8 KiB unused |
| C3 | VERIFIED | `:69`; `:1212` `if central.num_chains < MAX_CHAINS[c].min(2)` | Clamp range 4..=64 ⇒ `.min(2)==2`; `MAX_CHAINS` also feeds `transfer_push` `:661` `(MAX_CHAINS[c]/TRANSFER_SHARDS).clamp(1,8)` |
| C4 | VERIFIED (dead branch) | `:1265` `space = if head == 0 { b } else { b - 1 }`; `:1257` sets `DEAD` first; `:1145-1149` | `FRESH` ⇒ every `space==0` (`:854`), first free underflows, `flush_slow` zeroes `head` before `try_arm`; nothing restores `FRESH` |
| C5 | VERIFIED (nuance) | `:739-759`; `:748` `for _ in 1..need`; `:753` `if tail != 0` | Step 3 reachable only with `want==1` ⇒ `need==1`; loop and tail branch dead |
| C6 | VERIFIED (hardening cfg) | `:1048-1051` `if bsize > 16 { write_bytes(ptr.add(16), 0xDF, bsize - 16) }` | No `0xDF` reader in `src/`; class 0 unpoisoned |
| C7 | VERIFIED | `:1021-1024`; `:797-801` `let b = start + i * stride`; `os.rs:1146-1147` | grep quarantine/redzone/canary = 0; no slot randomisation; `mprotect` only in `standalone_mmap` |
| C8 | VERIFIED | `:1424-1541` | No `loose`, `TRANSFER` or `Tcache` coverage; `#[cfg(test)]` only |
| C9 | VERIFIED; ring correct | `:550-554` two `AtomicUsize`; `:567-571` nibble swap | 16 B per slot; index <16 for any `pos`; push `seq=pos+1`, pop stores `pos+16`; no bug found |
| C10 | VERIFIED | `:815-820`; `:842`; `:72-73`; `:101` | 16 B/bin ⇒ 1280 B = 20 cache lines; `batch` max 64; large cache 8 slots / 4 MiB |
| C11 | **PARTLY** | `os.rs:51,53`; `classical.rs:546-548,661` | TRANSFER 4.89 MiB, `empty_page` 5 MiB, chains 1.34 MiB, warm dirty 4 MiB ⇒ **15.2 MiB, not 22.5**; 22.5 is a measured `free_all` RSS |
| C12 | VERIFIED | `experimental/transfer.rs:1-22` | 22-line alias forwarding to `classical`; `Cargo.toml:44` `x-transfer = []` |
| C13 | **PARTLY** | `bitmap.rs:46` std `Mutex<[usize;88]>`; `:338-369`; `:189-194` | std Mutex ✓, full page consumes a 32-slot budget ✓, idx 87 ⇒ 0 blocks ✓; **leak mechanism wrong** (no `Drop`, real leak is post-drain destructor allocations); `% 88` test indexing **not reproducible** |
| C14 | VERIFIED | `slab.rs:238-273`; `:230`; `:19-20` | `free_map` never cleared, `nfree` never incremented; MAX_CLASSES 96, MAX_SLABS 4096 |
| C15 | VERIFIED (wording fix) | `freelist.rs:19`, `:125` `for step in 1..=8`, `:21`, `:164-168` | 64 shards, 8 probed, no exit drain; magic *mismatch* forwards to classical |
| C16 | **PARTLY** | `arena.rs:73`; `:312-320`; `:95-188` | Global mutex + `partition_point` ✓; macro has **88 entries in 94 lines**, not 88 lines |
| C17 | VERIFIED | `bitmap.rs:24,46`; `slab.rs:15,52-57`; `freelist.rs:14,51-54`; `arena.rs:23,73,189`; `cabi.rs:88-93` | All std Mutex; none in `atfork_prepare`; no steady-state `munmap`/`madvise` |

## W2 — `os.rs` / `sync.rs` / `stats.rs`

| # | Verdict | Pre-fix evidence | Correction / note |
|---|---|---|---|
| O1 | **VERIFIED (P0)** | `os.rs:38` `const OS_PAGE: usize = 4096;`; cfg `:23-28` includes aarch64; `:1026`, `:1086`, `:1169`, `:1146` | No `sysconf`/`AT_PAGESZ` anywhere. Granule runs are 4 KiB-aligned ⇒ on 16/64 KiB kernels `madvise` is EINVAL or rounds up over live neighbours (corruption); `munmap` EINVAL ⇒ VA leak; `mprotect(guard, 4096, PROT_NONE)` rounds over the user area ⇒ SIGSEGV under hardening |
| O2 | **PARTLY** | `:58-63` 16 MiB; `:362-364` `if idx >= SEG_BITMAP_BITS { return false }`; `:229-231` | Bits/bytes/cfg/absent `MAP_NORESERVE` all correct; "**permanent** OOM" overstates — failure is per call, and Linux 5-level keeps default `mmap_base` below 2^47 |
| O3 | VERIFIED | `:736-750`; `:1182`, `:1201`, `:1225` | No canonical-size validation; `total_bytes` can underflow. Production callers always canonicalise, so this is an unenforced contract |
| O4 | **VERIFIED (P0)** | `:1655-1677` `[20,64,200,400,900]`, `Layout::from_size_align(layout.size()/2, 16)`, then `big_dealloc(p, layout)`; `:1363-1448` | No `big_realloc` between halves ⇒ granules leaked (200 KiB: 50 claimed, 25 freed) and raw 20480/102400/460800 enter `LARGE_BINS_GLOBAL`; `check_pools` never audits `total_bytes` |
| O5 | VERIFIED | `:416-420`; `:487-514`; `:768-774` | `LargeSeg` 144 B exact; 4096×144 = 589,824 B = 576 KiB (590 kB) — "~590 KiB" is a 2.4 % unit slip |
| O6 | VERIFIED | `:592-606`; `:1062-1112` | Warm path ignores `avail_hint`; realloc never writes it. `dirty_hint` **does not exist** |
| O7 | **FALSE** (not a defect) | `:697-731`, `:1025-1059`, `:1082-1093` | `madvise` runs while the range is still marked allocated; bits return only afterwards under the lock ⇒ no race. Cost is an extra lock round-trip |
| O8 | VERIFIED | `:47-48`, `:53`, `:758-766` | One `ForkMutex` over all 12 bins; 1 MiB / 8 MiB / 16 MiB exact |
| O9 | VERIFIED; **no inversion** | `lib.rs:128-155`; `os.rs:1307-1337`; `cabi.rs:88-120` | `INSTALLING => return false` with no wait and no TLS flag; atfork order SMALL_POOL→SEG_BITMAP_INIT_LOCK→LARGE_BINS_GLOBAL→LARGE_POOL exactly reversed on release; runtime nesting acyclic |
| O10 | VERIFIED sound | `sync.rs:84-105` | Swap-loop re-checks after EINTR; lost wakeup impossible |
| O11 | **VERIFIED** (2 modifiers) | `stats.rs:176-185` | Single `read`, `n` discarded so the zero tail is parsed; short read can silently yield 0; units unvalidated. Not cfg-gated — "Linux-only" is behavioural |
| O12 | **FALSE** (not reachable) | `:1097-1111`; `:979-982`; `:1207-1208` | Grow path only reached from `realloc` (indeterminate new bytes); `alloc_zeroed` uses `large_pool_alloc(..., true)` and zeroes `had_dirty` spans |

## W3 — `lib.rs` / `cabi.rs` / `preload/**` / `Cargo.toml`

| # | Verdict | Pre-fix evidence | Correction / note |
|---|---|---|---|
| L1 | VERIFIED | `lib.rs:332` vs `:351-370` | `big_alloc_zeroed` had no `maybe_install` |
| L2 | VERIFIED | `lib.rs:128-155`, `:163-167`, `:175-182` | `INSTALLING` returns false without waiting, no TLS distinction; recursion safe, competing thread proceeds unregistered |
| L3 | VERIFIED | `lib.rs:420-448` | `big_realloc_system` calls `os::big_realloc` directly; no cache pop/push |
| L4 | VERIFIED | `cabi.rs:317-319`, `:287-292` | `size.max(1)` / `align.max(1)` / `Layout::from_size_align` per call |
| L5 | **PARTLY** | `preload/src/lib.rs:64..174` vs `:73-75,78-80,183-185` | 9 of 12 exports call `ensure_atfork`; **`free`, `cfree`, `malloc_usable_size` do not**, and `free` takes LARGE_MAP/LARGE_POOL locks. The call is a cached relaxed load after success, not a registration attempt |
| L6 | VERIFIED | 12 `#[no_mangle]` fns; `nm -D` | `free_sized`, `free_aligned_sized`, `_ZdlPvm`, `malloc_trim`, `mallinfo*`, `__libc_*` all absent. This glibc's `free_sized`/`_ZdlPvm` are weak thunks to `free@plt` |
| L7 | VERIFIED | `cabi.rs:410`, `:420-427`, `:439-445`, `:536`, `:548-552` | `posix_memalign(4096,100)`→classical→`realloc(32)` at align 16 (alignment dropped); `posix_memalign(32768,100)`→big→keeps 32768 (over-allocation) |
| L8 | VERIFIED | `classical.rs:1336-1346`; `:1041-1042` | Magic + class only; no interior/stride validation; `debug_check` free-only |
| L9 | VERIFIED | `Cargo.toml:38-39`, `:14-23`; `lib.rs:17,19` | Dead features, stale excludes, crate-wide clippy allows |
| L10 | VERIFIED | `preload/Cargo.toml`; `.cargo/config.toml`; disasm | Default global-dynamic TLS ⇒ `__tls_get_addr@plt` inside `malloc`; thin LTO exists, no TLS-model, no PGO |
| L11 | **PARTLY** | `cabi.rs:411-417`, `:487-491`; `preload:66-112` | **`realloc(NULL,0)` returns a non-null 1-byte block**, not free+NULL; non-null→0 frees and returns NULL ✓; `reallocarray(ptr,0,10)` frees+NULL ✓; ENOMEM on huge sizes ✓ |
| L12 | VERIFIED | `lib.rs:45,55`; grep 0 | No `purge`/`trim`/`collect`; no `Allocator` impl |
| L13 | VERIFIED | `lib.rs:356-361`, `:365`; `os.rs:1197-1204`, `:979-982` | Cache pop zeroes requested bytes; `had_dirty` spans zeroed; small path always memsets |
| L14 | VERIFIED absence; risk narrow | 12 symbols; libc disasm | No `__libc_*`; this glibc's hidden `__libc_realloc`→`__libc_malloc`/`__libc_free` and `__libc_memalign` bypass interposition |

## W4 — docs / tests / benches

| # | Verdict | Pre-fix evidence | Correction / note |
|---|---|---|---|
| D1 | VERIFIED | `README.md:29` "46" tests; `:151` "pre-change"; `TEST_RESULTS.md:125`; `:127` "48"; `:57` | Counts and labels both stale-consistent |
| D2 | VERIFIED | `TEST_RESULTS.md:12` "47 files"; `:77` "50 files"; `Cargo.toml:14-23` | No `research.md` entry; no such file |
| D3 | VERIFIED | `docs/internals.md:21` vs `bitmap.rs:24,46` | Doc says `ForkMutex`; code uses std Mutex; `internals.md:23` self-contradicts |
| D4 | VERIFIED | `docs/internals.md:32` "8 B"; `classical.rs:550-554` | 16 B actual |
| D5 | **PARTLY** | `docs/internals.md:40`; `classical.rs:1048-1051` | Code always starts at 16; doc's first alternative (`size_of::<usize>()` = 8) is wrong, parenthetical `[16..bsize]` right |
| D6 | VERIFIED | `docs/internals.md:33`; `README.md:137`; `benches/large.rs:79`; `os.rs:1451-1500`; `classical.rs:72-73` | System fallback has no `LargeCache`; TLS large cache 8 slots / 4 MiB |
| D7 | VERIFIED | `BENCHMARKS.md:87`; `os.rs:47-48`; `lib.rs:323` | No 16 B wrapper; pooled per-object cap 1 MiB; 8 MiB is the bin byte cap |
| D8 | VERIFIED | `BENCHMARKS.md:129`, `:132` | 22.5 MiB vs 4.44 MiB exact |
| D9 | VERIFIED | `BENCHMARKS.md:70`, `:73`, `:83`; `procon.rs:222`; `mixed.rs:105-106` | Unequal op counts explicit; no warmup in timed paths |
| D10 | VERIFIED | `mixed.rs:36`, `:124-127`, `:130-131` | `live_limit=4096` grow-then-free-all; no churn |
| D11 | VERIFIED | `multithread.rs:64-65`, `:284-285`, `:316,323` | No warmup, one round; one global `Arc<Mutex<Vec<_>>>` inside the measured region |
| D12 | **PARTLY** | `latency.rs:71`, `:50` | Single alloc/free and quantization note ✓; "Tcache-only" false — `raw_alloc` can reach CENTRAL/refill |
| D13 | VERIFIED | `rss.rs:62`, `:11`, `:126` | Helper `Vec`s are System; main thread only, 16..4096 B |
| D14 | VERIFIED | `realloc.rs:136`, `:108-113`, `:175` | One byte per step; no multi-live-block scenario |
| D15 | VERIFIED | `alloc_failure.rs:85,110,133`, `:78` | Giant/overflow OOM only |
| D16 | VERIFIED | `docs/environment.md:131,184`; `run_matrix.sh:21` | Stale Criterion probe; hardcoded target dir |
| D17 | VERIFIED | `tests/basic.rs:5-6` vs `lib.rs:202-204` | Header stale; `no-global` only in Cargo.toml/README/that comment |
| D18 | VERIFIED | `micro.rs:17,63`; `common/mod.rs:234`; no `#[global_allocator]` in `benches/*` | std alloc is System, so LD_PRELOAD comparisons are valid |
| D19 | VERIFIED | `common/mod.rs:131,156,188,208,310`; `:11` | All five helpers had zero external call sites |
| D20 | VERIFIED | `concurrency_model.rs:1`, `:175`, `:273`, `:294` | Bounded DFS (~80 000), not exhaustive |
| D21 | VERIFIED | `Cargo.toml:44`; `README.md:138`; `run_matrix.sh:42,44`; `transfer.rs:1` | `x-transfer` is a classical alias ⇒ duplicated matrix row |

## Corrections list (what the audit got wrong)

1. **C2** — `PageFull` is **64 B** (16 + 48), not ~72 B; under hardening **576 B**.
2. **C11** — the four listed caches total **15.2 MiB**, not 22.5 MiB; 22.5 MiB is
   a *measured* `free_all` RSS which also includes the 16 MiB
   `MAX_WARM_LARGE_GRANULES` reservoir and page-table overhead.
3. **C13** — leak mechanism is wrong: `SHARDS` has no `Drop`, so the teardown
   `Err` is unreachable; the real leak is destructor allocations issued after
   the one-shot `ThreadExitGuard` drain. `% 88` test indexing unconfirmed.
4. **C16** — the macro has **88 entries but spans 94 lines**, not 88 lines.
5. **O2** — "permanent small-allocation OOM" overstates; failure is per call and
   unhinted mmaps normally stay below 2^47.
6. **O7** — **FALSE as a defect**: `madvise` runs before bits are published.
7. **O12** — **FALSE as a defect**: grow path is `realloc`-only.
8. **L5** — not "all exported functions": `free`/`cfree`/`malloc_usable_size`
   omit `ensure_atfork`.
9. **L11** — `realloc(NULL, 0)` returns a non-null 1-byte block.
10. **D5 / D12** — doc's first poisoning range is wrong (8, not 16); latency
    bench is not Tcache-only.

## Confirmed P0s

* **P0-1** `freelist_mask(b ^ 0x10) == freelist_mask(b)` — hardening's link
  domain separation was a no-op and address bits 0..7 carried no entropy.
* **P0-2** `OS_PAGE = 4096` used as the kernel page size on aarch64 — decommit
  could zero live neighbours, `munmap` could leak VA, hardening guard pages
  could fault the user area on 16/64 KiB-page kernels.
* **P0-3** `pool_invariants_hold_for_large_granules` corrupted the global
  large-bin invariant, and `check_pools` never audited it.

## Retracted

A worker reported a production "undersized block from bin reuse" (bin 0 holding
20480 B blocks while 24576 was requested). Tracing `src/lib.rs:311-324`
`big_sys_layout` shows every production `os::big_alloc/big_dealloc` receives a
**canonicalised** bucket size, so all blocks in a bin share one size. The
production overflow is not reachable; the invariant is merely unenforced at the
`os` layer — which is precisely why P0-3 (a *test* injecting raw layouts) was
real.
