# yimalloc-preload

`yimalloc-preload` packages the allocator as a `cdylib` + `staticlib` for
`LD_PRELOAD` / static linking, so unmodified C and C++17 programs get yimalloc's
`malloc` / `free` / `operator new` / `operator delete` family.

Build helper (offline by default, never runs timed workloads, never takes the
bench lock):

```sh
bash scripts/build_preload.sh            # -> preload/target/release/libyimalloc_preload.{so,a}
bash scripts/build_preload.sh --online   # allow network index access
bash scripts/build_preload.sh --no-smoke # skip the LD_PRELOAD smoke check
CARGO_TARGET_DIR=/var/tmp/yi-preload bash scripts/build_preload.sh   # redirect build root
```

`preload/smoke.c` and `preload/smoke_cpp17.cpp` are the C / C++17 smoke programs;
CI builds and runs them statically and via `LD_PRELOAD`, and asserts that
`nm -D --defined-only ... | grep -c ' T '` is `29`. The build helper prints the
same export count plus the `__tls_get_addr` call-site count after every build.

## Optional nightly TLS build

The default build uses global-dynamic TLS, so every `malloc` / `free` pays a
`__tls_get_addr` PLT call for the thread-local tcache (58 call sites in the
`.so`). Switching to **initial-exec** TLS removes that call from the hot paths
(58 -> 12 call sites, all of them libstd panicking/cleanup TLS) and measured
19-32% faster single-threaded `LD_PRELOAD` benchmarks (`reports/e5-cabi.md`).

On the `v0.3.1` Xeon host, default preload `alloc_churn` 64 B is 13.749 ns
against mimalloc `v3.7.3` at 6.415 ns. Native yimalloc on the same host is
6.254 ns. Protocol and tables: [`docs/benchmarks.md`](../docs/benchmarks.md).

This is **opt-in only** - it is not part of the default build, `Cargo.toml`, or
the stable CI jobs - because it needs a nightly rustc and has a real
deployment constraint:

```sh
# opt-in build (env var, nightly toolchain; RUSTC_BOOTSTRAP=1 is set by the script)
IE_TLS=1 bash scripts/build_preload.sh

# equivalent raw recipe
RUSTC_BOOTSTRAP=1 RUSTFLAGS="-Z tls-model=initial-exec" \
  cargo build --release --manifest-path preload/Cargo.toml
```

Limits (do not ship this as a general-purpose allocator override):

1. **Nightly only.** `-Z tls-model=initial-exec` has no stable `-C` equivalent
   (`-C tls-model` does not exist), so the recipe cannot be enabled from
   `Cargo.toml` / `RUSTFLAGS` in stable or MSRV builds.
2. **Process-start `LD_PRELOAD` / static `.a` link only.** `dlopen`ing a single
   IE `libyimalloc_preload.so` works while glibc's static TLS surplus lasts, but
   loading **multiple IE copies via `dlopen`** fails immediately with
   `cannot allocate memory in static TLS block`.
3. Mixing is safe (`thread_local!` follows the compiling crate's TLS model), but
   an IE `.so` still consumes static TLS block space, so keep it to dedicated
   `LD_PRELOAD` deployments and verify the export/TLS counts the helper prints.
