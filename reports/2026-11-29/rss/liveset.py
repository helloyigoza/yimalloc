#!/usr/bin/env python3
"""Replicate the harness RNG to compute exact per-category live bytes.

xorshift64: x ^= x<<13; x ^= x>>7; x ^= x<<17  (all u64, wrapping)
Seed per thread: 0x9E3779B97F4A7C15 ^ ((t+1) * 0x2545F4914F6CDD1D)
"""
M = (1 << 64) - 1
NT, NS, NM, NL = 12, 20_000, 2_000, 200
LARGE = 64 * 1024
MED = [1024, 2048, 3072, 4096, 5120, 6144, 7168, 8192]


def mk(seed):
    s = seed

    def nxt():
        nonlocal s
        x = s
        x ^= (x << 13) & M
        x ^= x >> 7
        x ^= (x << 17) & M
        s = x & M
        return s

    return nxt


tot = {"small_live": 0, "small_req": 0, "med_live": 0, "med_req": 0,
       "large_live": 0, "large_req": 0}
for t in range(NT):
    nxt = mk(0x9E3779B97F4A7C15 ^ (((t + 1) * 0x2545F4914F6CDD1D) & M))
    # small: 16 + (rng % 241), align uses one rng draw
    sizes = []
    for _ in range(NS):
        sizes.append(16 + (nxt() % 241))
        nxt()  # align draw
    for i, sz in enumerate(sizes):
        tot["small_req"] += sz
        if i % 2 == 0:
            tot["small_live"] += sz
    # medium: MED[rng % 8], align draw
    msizes = []
    for _ in range(NM):
        msizes.append(MED[nxt() % len(MED)])
        nxt()
    for i, sz in enumerate(msizes):
        tot["med_req"] += sz
        if i % 2 == 0:
            tot["med_live"] += sz
    for i in range(NL):
        tot["large_req"] += LARGE
        if i % 2 == 0:
            tot["large_live"] += LARGE

live = tot["small_live"] + tot["med_live"] + tot["large_live"]
req = tot["small_req"] + tot["med_req"] + tot["large_req"]
print("=== exact request bytes (deterministic RNG) ===")
for k in ("small", "med", "large"):
    print(f"{k:6s} requested={tot[k+'_req']/1048576:8.2f} MiB  "
          f"live_after_half_free={tot[k+'_live']/1048576:8.2f} MiB")
print(f"{'TOTAL':6s} requested={req/1048576:8.2f} MiB  live={live/1048576:8.2f} MiB")
print(f"\nFreed bytes returned to the allocator by free_half = "
      f"{(req-live)/1048576:.2f} MiB")
print(f"Live bytes still held by parked threads = {live/1048576:.2f} MiB")
