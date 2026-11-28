# Environment record (canonical)

This file is the canonical, verbatim record of the machine and toolchain used for all `yimalloc` development and measurements. `BENCHMARKS.md` quotes the key lines from here; do not restate them from memory. Captured 2026-11-27 UTC by W4. All commands were executed on the host unless noted.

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

## 4. Criterion availability probe

Probe performed **outside the repository** (`/tmp/probe-criterion`), then deleted. Exact commands:

```console
$ rm -rf /tmp/probe-criterion
$ mkdir -p /tmp/probe-criterion
$ cd /tmp/probe-criterion
$ cargo init --lib --quiet
$ printf '\ncriterion = "0.5"\n' >> Cargo.toml
$ cat Cargo.toml
[package]
name = "probe-criterion"
version = "0.1.0"
edition = "2024"

[dependencies]

criterion = "0.5"

$ timeout 120 cargo fetch --quiet
$ echo $?
0

$ timeout 120 cargo build --release --quiet
warning: unused dependency `criterion`
 --> Cargo.toml:8:1
  |
8 | criterion = "0.5"
  | ^^^^^^^^^^^^^^^^^
  |
  = note: `cargo::unused_dependencies` is set to `warn` by default
help: consider removing the dependency on `criterion`

$ grep -A1 'name = "criterion"' Cargo.lock | head -3
name = "criterion"
version = "0.5.1"

$ ls ~/.cargo/registry/src/*/ 2>/dev/null | grep -i -E 'criterion|plotters|tinytemplate'
criterion-0.5.1
criterion-plot-0.5.0
plotters-0.3.7
plotters-backend-0.3.7
plotters-svg-0.3.7
tinytemplate-1.2.1

$ rm -rf /tmp/probe-criterion
$ test -e /tmp/probe-criterion && echo yes || echo no
no
```

(`~/.cargo/registry/cache/*/` was also listed; it contains criterion-0.5.1.crate among many pre-cached crates.)

**VERDICT: CRITERION AVAILABLE** — `cargo fetch` and `cargo build --release` both succeed with criterion 0.5.1 (0.5.x resolves to 0.5.1), and the dependency tree is present in the local registry cache, so the bench harness can use criterion without a network dependency.

## 5. CPU pinning

```console
$ taskset -c 0 echo 'taskset works on cpu0'
taskset works on cpu0

$ taskset --version
taskset from util-linux 2.41.3
```

`taskset` is available; pinning with `taskset -c 0-7 <command>` is possible. Criterion itself does not pin threads automatically — any pinned run must be recorded explicitly as pinned vs unpinned.
