# yimalloc Test Sonuçları

Tüm doğrulamalar **2026-11-28** tarihinde denetim sonrası düzeltilmiş kod durumu üzerinde çalıştırılmış ve **0 hata** ile geçmiştir (`rustc 1.100.0`, `nightly 1.102.0-nightly`, Linux x86_64).

## 1. Birim, Entegrasyon, Release, Cross-Target ve Lint Doğrulamaları

| Komut | Kapsam | Sonuç |
|---|---|---|
| `cargo clippy --all-targets --all-features -- -D warnings` | Tüm crate, testler, örnekler, benchmark'lar | **PASS (0 uyarı)** |
| `cargo clippy --no-default-features --all-targets -- -D warnings` | Varsayılan (`classical`, `stats` OFF) tüm hedefler | **PASS (0 uyarı)** |
| `cargo check --target x86_64-pc-windows-gnu` | Windows GNU çapraz derleme + `exit_guard` doğrulaması | **PASS** |
| `cargo test --no-default-features` | Çekirdek (`classical`) — 22 lib + 20 entegrasyon (`alignment`: 3, `basic`: 5, `global_alloc`: 4, `regressions`: 4, `stats`: 3, `stress`: 1) | **42/42 PASS** |
| `cargo test --release --test global_alloc` | Gerçek `#[global_allocator]` kurulu `std` koleksiyonları, cross-thread drop, `realloc`, erken/geç TLS yıkım tahsisi | **4/4 PASS** |
| `cargo test --features stats` | Sayım (`LIVE_BYTES`/`LIVE_ALLOCS`/`note_realloc`, size-0 realloc + chaos testi) doğrulaması | **42/42 PASS** |
| `cargo test --all-features` | Tüm deneysel özellikler + tüm entegrasyon testleri | **PASS** |
| `cargo test --no-default-features --features x-freelist / x-slab / x-arena / x-bitmap / x-transfer` | Her deneysel özellik tek tek izole | **PASS** |
| `cargo run --release --example global_smoke` | Tam release global allocator duman testi | **PASS (`RSS=35.48 MB`, `peak_RSS=51.39 MB`)** |
| `cargo test --doc` | Doküman testleri | **0/0 PASS** |

## 2. Miri Bellek Güvenliği & Veri Yarışı Doğrulaması

Ortak bayraklar: `MIRIFLAGS="-Zmiri-disable-isolation -Zmiri-ignore-leaks"` (`cargo +nightly miri test`, `/proc/self/status` okuma, sınıf başına hysteresis `empty_page` ve deneysel modüllerde geri verilmeyen sayfalar için).

| Hedef | Kapsam | Sonuç |
|---|---|---|
| `--lib --no-default-features` | Çekirdek (`class`, `classical` + 2-list `Tcache` + `TRANSFER` + `unmap_pages` + TLS teardown testleri, `stats`, `lib`) | **22/22 PASS (145.00 s)** |
| `--test regressions --features stats` | `realloc_same_class_keeps_live_bytes_exact`, `concurrent_alloc_and_free_same_class`, `all_routed_classes_round_trip`, `boundary_and_chaos_alloc_realloc_dealloc_preserves_contents_and_stats` | **4/4 PASS (323.93 s)** |
| `--test global_alloc` | `std_collections_and_threads_under_global_allocator`, `global_realloc_across_all_boundaries_and_alignments`, `allocation_during_tls_teardown_is_safe`, `allocation_during_tls_teardown_with_early_dropper_is_safe` | **4/4 PASS (10.12 s)** |
| `--lib --no-default-features --features x-arena -- experimental::arena --skip churn_10k` | `x-arena` Miri alt kümesi | **4/4 PASS (14.75 s)** |
| `--lib --no-default-features --features x-bitmap -- experimental::bitmap --skip churn_10k --skip stress_like` | `x-bitmap` Miri alt kümesi | **6/6 PASS (30.47 s)** |
| `--lib --no-default-features --features x-freelist -- experimental::freelist --skip churn_10k` | `x-freelist` Miri alt kümesi | **2/2 PASS (89.15 s)** |
| `--lib --no-default-features --features x-slab -- experimental::slab --skip churn_10k` | `x-slab` Miri alt kümesi | **3/3 PASS (2.64 s)** |

## 3. Sanitizer Doğrulamaları (ASan & TSan)

| Araç | Komut / Kapsam | Sonuç |
|---|---|---|
| **AddressSanitizer** (`-Z sanitizer=address`) | `tests/regressions` (`--features stats`, 4/4), `benches/mixed` (`ops=10000`), `benches/procon` (`procon`, `larson`, `vec_grow`, `ops=20000`) | **PASS (0 hata)** |
| **ThreadSanitizer** (`-Z sanitizer=thread -Z build-std`) | `benches/procon` (`procon`, `larson`, `vec_grow`, `ops=20000`), `tests/regressions` (`--features stats`, 4/4), `tests/stress` (8 thread × 30.000 rastgele işlem) | **PASS (0 veri yarışı)** |
