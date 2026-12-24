# Environment record (canonical)

This file is the canonical, verbatim record of the machines and toolchains used for all `yimalloc` development and measurements. `BENCHMARKS.md` quotes the key lines from here; do not restate them from memory. Captured 2026-11-27 UTC by W4; Host C appended 2026-12-14; Host D appended 2026-12-24. All commands were executed on the host unless noted.

## 1. Host, kernel, OS

Exact command and output:

```console
$ uname -a
Linux 153-56-168-85 7.0.0-43-generic #43-Ubuntu SMP PREEMPT_DYNAMIC Fri Oct 23 13:25:25 UTC 2026 x86_64 GNU/Linux

$ nproc
8

$ cat /etc/os-release
PRETTY_NAME="Ubuntu 26.04.1 LTS"
NAME="Ubuntu"
VERSION_ID="26.04"
VERSION="26.04.1 LTS (Resolute Raccoon)"
VERSION_CODENAME=resolute
ID=ubuntu
ID_LIKE=debian
HOME_URL="https://www.ubuntu.com/"
SUPPORT_URL="https://help.ubuntu.com/"
BUG_REPORT_URL="https://bugs.launchpad.net/ubuntu/"
PRIVACY_POLICY_URL="https://www.ubuntu.com/privacy-policy"
UBUNTU_CODENAME=resolute
LOGO=ubuntu-logo
```

`lscpu` (key lines, verbatim):

```console
Architecture:                            x86_64
CPU op-mode(s):                          32-bit, 64-bit
Address sizes:                           43 bits physical, 48 bits virtual
Byte Order:                              Little Endian
CPU(s):                                  8
On-line CPU(s) list:                     0-7
Vendor ID:                               AuthenticAMD
Model name:                              AMD Ryzen 9 9950X 16-Core Processor
CPU family:                              26
Model:                                   68
Thread(s) per core:                      1
Core(s) per socket:                      1
Socket(s):                               8
Stepping:                                0
BogoMIPS:                                8599.99
Hypervisor vendor:                       VMware
Virtualization type:                     full
NUMA node(s):                            1
NUMA node0 CPU(s):                       0-7
```

**Interpretation:** the guest sees 8 logical CPUs, reported as 8 sockets with 1 core and 1 thread each, i.e. 8 usable cores for benchmarking. The host CPU is a 16-core part, but only 8 vCPUs are exposed. Thread-count sweeps must be clamped to `std::thread::available_parallelism()` (8 here), not to the host core count.

`lscpu -C` produced no output and `/sys/devices/system/cpu/cpu0/cache/index*` does not exist in this VM: **cache sizes are unavailable and deliberately not reported**. Do not estimate them.

## 2. Memory and limits

```console
$ free -h
               total        used        free      shared  buff/cache   available
Mem:            15Gi       7.8Gi       3.1Gi        10Mi       4.6Gi       7.3Gi
Swap:          9.9Gi       4.7Gi       5.2Gi

$ grep -E '^(MemTotal|MemAvailable|SwapTotal):' /proc/meminfo
MemTotal:       15846048 kB
MemAvailable:    7702920 kB
SwapTotal:      10355704 kB

$ cat /sys/fs/cgroup/memory.max
cat: /sys/fs/cgroup/memory.max: No such file or directory

$ cat /sys/fs/cgroup/memory/memory.limit_in_bytes
cat: /sys/fs/cgroup/memory/memory.limit_in_bytes: No such file or directory

$ grep cgroup /proc/mounts
cgroup2 /sys/fs/cgroup cgroup2 rw,nosuid,nodev,noexec,relatime,nsdelegate,memory_recursiveprot,memory_hugetlb_accounting 0 0
```

No cgroup memory limit file is present, so no container memory cap was observed; use the ~15.1 GiB physical total (~7.35 GiB available at capture time) as context for RSS numbers.

## 3. Toolchain

```console
$ rustc --version --verbose
rustc 1.100.0 (0ef1bc386 2026-11-09)
binary: rustc
commit-hash: 0ef1bc386059596dada8fb65b50425aab2ea637a
commit-date: 2026-11-09
host: x86_64-unknown-linux-gnu
release: 1.100.0
LLVM version: 23.1.5

$ cargo --version
cargo 1.100.0 (3acc79c0c 2026-11-05)

$ rustup toolchain list
stable-x86_64-unknown-linux-gnu (active, default)
nightly-x86_64-unknown-linux-gnu
1.89.0-x86_64-unknown-linux-gnu

$ rustup component list --installed
cargo-x86_64-unknown-linux-gnu
clippy-x86_64-unknown-linux-gnu
rust-std-x86_64-pc-windows-gnu
rust-std-x86_64-unknown-linux-gnu
rustc-x86_64-unknown-linux-gnu
rustfmt-x86_64-unknown-linux-gnu

$ cargo miri --version
error: the 'miri' component which provides the command 'cargo-miri' is not available for the 'stable-x86_64-unknown-linux-gnu' toolchain

$ cargo clippy --version
clippy 0.1.100 (0ef1bc3860 2026-11-09)

$ cargo fmt --version
rustfmt 1.11.0-stable (0ef1bc3860 2026-11-09)

$ rustup toolchain list | grep nightly
nightly-x86_64-unknown-linux-gnu

$ cargo +nightly miri --version
miri 0.1.0 (6c709eb428 2026-11-25)
```

Note: no 1.80 toolchain is installed; MSRV `1.80` (`Cargo.toml`) uses `offset_of!` (1.77+) and const-repeat expressions (1.79+), and is satisfied by the installed `1.100.0` toolchain. Clippy/rustfmt available on stable; Miri available only on nightly.

## 4. CPU pinning

```console
$ taskset -c 0 echo 'taskset works on cpu0'
taskset works on cpu0

$ taskset --version
taskset from util-linux 2.41.3
```

`taskset` is available; pinning with `taskset -c 0-7 <command>` is possible. The benchmark harness does not pin threads itself — any pinned run must be recorded explicitly as pinned vs unpinned.

---

## 5. Host B — 2-vCPU Intel Xeon @ 2.30 GHz VM (`2026-11-30`, `v0.2.0`)

Captured verbatim on the unloaded VM used for all `v0.2.0` verification gates (`Miri`, `ASan`, `TSan`, 21-config Cargo matrix, `fuzz_diff`, `preload`, `cargo package`) and the second-platform `v0.2.0` benchmark suite against `glibc 2.39` and `libmimalloc 2.1.2`.

```console
$ uname -a
Linux devbox 6.18.57 #1-NixOS SMP PREEMPT_DYNAMIC @1792058300 x86_64 x86_64 x86_64 GNU/Linux

$ nproc
2

$ cat /etc/os-release
PRETTY_NAME="Ubuntu 24.04.5 LTS"
NAME="Ubuntu"
VERSION_ID="24.04"
VERSION="24.04.5 LTS (Noble Numbat)"
VERSION_CODENAME=noble
ID=ubuntu
ID_LIKE=debian
```

`lscpu` (key lines, verbatim):

```console
Architecture:                            x86_64
CPU op-mode(s):                          32-bit, 64-bit
Address sizes:                           46 bits physical, 48 bits virtual
Byte Order:                              Little Endian
CPU(s):                                  2
On-line CPU(s) list:                     0,1
Vendor ID:                               GenuineIntel
Model name:                              Intel(R) Xeon(R) CPU @ 2.30GHz
CPU family:                              6
Model:                                   63
Thread(s) per core:                      1
Core(s) per socket:                      2
Socket(s):                               1
Stepping:                                0
BogoMIPS:                                4599.99
Hypervisor vendor:                       KVM
Virtualization type:                     full
L1d cache:                               32 KiB (1 instance)
L1i cache:                               32 KiB (1 instance)
L2 cache:                                256 KiB (1 instance)
L3 cache:                                45 MiB (1 instance)
NUMA node(s):                            1
NUMA node0 CPU(s):                       0,1
```

Memory, THP, system allocator packages, and Rust/Miri toolchain:

```console
$ free -h
               total        used        free      shared  buff/cache   available
Mem:           7.8Gi       650Mi       2.0Gi       2.7Mi       5.5Gi       7.1Gi
Swap:          8.0Gi       4.0Ki       8.0Gi

$ grep -E '^(MemTotal|MemAvailable|SwapTotal):' /proc/meminfo
MemTotal:        8150016 kB
MemAvailable:    7484064 kB
SwapTotal:       8388604 kB

$ cat /sys/kernel/mm/transparent_hugepage/enabled
always [madvise] never

$ dpkg-query -W -f='${Package}\t${Version}\n' libc6 libmimalloc2.0 libmimalloc-dev
libc6	2.39-0ubuntu8.12
libmimalloc-dev	2.1.2+ds-2
libmimalloc2.0	2.1.2+ds-2

$ rustc --version --verbose
rustc 1.100.0 (0ef1bc386 2026-11-09)
binary: rustc
commit-hash: 0ef1bc386059596dada8fb65b50425aab2ea637a
commit-date: 2026-11-09
host: x86_64-unknown-linux-gnu
release: 1.100.0
LLVM version: 23.1.5

$ rustc +nightly --version
rustc 1.102.0-nightly (2be539647 2026-11-29)

$ cargo +nightly miri --version
miri 0.1.0 (2be539647f 2026-11-29)
```

**Topology note for cross-host reading:** Host A (`Ryzen 9 9950X`) provides 8 vCPUs for multithreaded scaling (`multithread`, `procon`, `threads_reduce`), while Host B provides 2 vCPUs (`available_parallelism() = 2`). Thread-agnostic single-thread loops, C-ABI `LD_PRELOAD`, and the `12`-thread idle-RSS harness (which explicitly spawns 12 workers regardless of CPU count) are directly comparable across hosts alongside each host's own `glibc` and `mimalloc` baselines (`mimalloc v3.2.8`/`v3.7.1` on Host A; `libmimalloc 2.1.2` on Host B).

## 6. Host C — 2-vCPU AMD EPYC 9684X Cloud VM (`2026-12-14`, `v0.2.0`)

Captured on the unloaded cloud VM used for the Platform C default-feature Rust benchmark suite against `std::alloc::System` (`glibc 2.41`).

```console
$ uname -a
Linux 9edf6d64f20cee2912e9bee7e5757f195628f229defe37411366b1106723c8f 6.18.66-cloudflare-microvm-2026.12.2 #1 SMP PREEMPT_DYNAMIC Mon Sep 27 00:00:00 UTC 2010 x86_64 GNU/Linux

$ nproc
2

$ cat /etc/os-release
PRETTY_NAME="Debian GNU/Linux 13 (trixie)"
NAME="Debian GNU/Linux"
VERSION_ID="13"
VERSION="13 (trixie)"
VERSION_CODENAME=trixie
DEBIAN_VERSION_FULL=13.8
ID=debian
```

`lscpu` (key lines, verbatim):

```console
Architecture:                            x86_64
Address sizes:                           46 bits physical, 57 bits virtual
Byte Order:                              Little Endian
CPU(s):                                  2
On-line CPU(s) list:                     0,1
Vendor ID:                               AuthenticAMD
Model name:                              AMD EPYC 9684X 96-Core Processor
CPU family:                              25
Model:                                   17
Thread(s) per core:                      1
Core(s) per socket:                      2
Socket(s):                               1
Stepping:                                2
BogoMIPS:                                5099.99
Virtualization:                          AMD-V
Hypervisor vendor:                       KVM
Virtualization type:                     full
L1d cache:                               32 KiB (1 instance)
L1i cache:                               32 KiB (1 instance)
L2 cache:                                1 MiB (1 instance)
L3 cache:                                96 MiB (1 instance)
NUMA node(s):                            1
NUMA node0 CPU(s):                       0,1
```

Memory, THP, libc, and toolchain:

```console
$ free -h
               total        used        free      shared  buff/cache   available
Mem:           8.3Gi       743Mi       6.1Gi       3.9Mi       1.6Gi       7.6Gi
Swap:             0B          0B          0B

$ grep -E '^(MemTotal|MemAvailable|SwapTotal):' /proc/meminfo
MemTotal:        8688112 kB
MemAvailable:    7926776 kB
SwapTotal:             0 kB

$ cat /sys/kernel/mm/transparent_hugepage/enabled
always madvise [never]

$ ldd --version | head -1
ldd (Debian GLIBC 2.41-12+deb13u6) 2.41

$ rustc --version --verbose
rustc 1.100.1 (20ddd0171 2026-11-25)
binary: rustc
commit-hash: 20ddd01716a87c0fcf06ae4752d85a4abc15bcdf
commit-date: 2026-11-25
host: x86_64-unknown-linux-gnu
release: 1.100.1
LLVM version: 23.1.5

$ cargo --version
cargo 1.100.1 (3acc79c0c 2026-11-05)
```

**Topology note:** Host C exposes 2 vCPUs (`available_parallelism() = 2`), so `multithread`/`procon` thread sweeps run at `1T`/`2T`, matching Host B's scale. The platform-specific baseline is `glibc 2.41`; no `mimalloc`/`jemalloc` comparison was run on Host C.

## 7. Host D — 4-vCPU Intel Xeon Cloud VM (`2026-12-24`, `v0.3.1`)

Captured on the host used for the current rival comparison (`bash benches/run_rivals.sh --full`) against mimalloc `v3.7.3`, jemalloc `5.4.0`, and glibc `2.39`. Tables: [`benchmarks.md`](benchmarks.md).

```console
$ uname -a
Linux cursor 6.12.120+ #1 SMP PREEMPT_DYNAMIC Wed Dec 23 00:59:52 UTC 2026 x86_64 x86_64 x86_64 GNU/Linux

$ nproc
4

$ cat /etc/os-release
PRETTY_NAME="Ubuntu 24.04.5 LTS"
NAME="Ubuntu"
VERSION_ID="24.04"
VERSION="24.04.5 LTS (Noble Numbat)"
VERSION_CODENAME=noble
ID=ubuntu
```

`lscpu` (key lines, verbatim):

```console
Architecture:                            x86_64
CPU(s):                                  4
On-line CPU(s) list:                     0-3
Vendor ID:                               GenuineIntel
Model name:                              Intel(R) Xeon(R) Processor
Thread(s) per core:                      1
Core(s) per socket:                      4
Socket(s):                               1
Hypervisor vendor:                       KVM
Virtualization type:                     full
L1d cache:                               192 KiB (4 instances)
L1i cache:                               128 KiB (4 instances)
L2 cache:                                8 MiB (4 instances)
L3 cache:                                320 MiB (1 instance)
```

```console
$ free -h
Mem:            15Gi

$ cat /sys/kernel/mm/transparent_hugepage/enabled
always [madvise] never

$ ldd --version | head -1
ldd (Ubuntu GLIBC 2.39-0ubuntu8.9) 2.39

$ rustc --version
rustc 1.83.0 (90b35a623 2024-11-26)

$ cargo --version
cargo 1.83.0 (5ffbef321 2024-10-29)
```

**Topology note:** Host D exposes 4 vCPUs, so `multithread`/`procon` thread sweeps run through `4T`. Rival libraries were built from upstream tags: mimalloc `v3.7.3` and jemalloc `5.4.0`.
