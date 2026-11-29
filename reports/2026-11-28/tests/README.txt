# Test gate index
# Each entry: log file -> what it proves
matrix-11configs.log -> 11 feature configs, cargo test, all 'test result: ok', 0 failed (tkt_684)
check-default.log -> cargo check --offline default, exit 0, 0 errors/warnings (tkt_673)
metavec-bisect.log -> /tmp bisection proving HEAD/os-only/classical-only pass, combination fails (tkt_679)
stress-8runs.log -> tests/stress.rs 8 consecutive passes after the MetaVec split-copy fix (tkt_680)

# aarch64 / 16 KiB / 64 KiB-page kernels were NOT executed (no cross-compile, no qemu).
