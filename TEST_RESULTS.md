# yimalloc Test Sonuçları

Tüm doğrulamalar **2026-11-28** tarihinde son kod durumu üzerinde çalıştırılmış ve **0 hata** ile geçmiştir (`rustc 1.100.0`, Linux x86_64).

## 1. Birim, Entegrasyon, Release ve Lint Doğrulamaları

| Komut | Kapsam | Sonuç |
|---|---|---|
| `cargo clippy --all-targets --all-features -- -D warnings` | Tüm crate, testler, örnekler, benchmark'lar | **PASS (0 uyarı)** |
| `cargo test --no-default-features` | Çekirdek (`classical`) — 20 lib + 18 entegrasyon (`alignment`: 3, `basic`: 5, `global_alloc`: 3, `regressions`: 3, `stats`: 3, `stress`: 1) | **38/38 PASS** |
| `cargo test --release --test global_alloc` | Gerçek `#[global_allocator]` kurulu `std` koleksiyonları, cross-thread drop, `realloc`, TLS yıkım tahsisi | **3/3 PASS** |
| `cargo test --features stats` | Sayım (`LIVE_BYTES`/`LIVE_ALLOCS`/`note_realloc`) doğrulaması | **38/38 PASS** |
| `cargo test --all-features` | Tüm deneysel özellikler + tüm entegrasyon testleri | **60/60 PASS** |
| `cargo test --no-default-features --features x-freelist / x-slab / x-arena / x-bitmap` | Her deneysel özellik tek tek izole (`task-220`) | **PASS** |
| `cargo run --release --example global_smoke` | Tam release global allocator duman testi | **PASS (`RSS=21.96 MB`, `peak_RSS=53.84 MB`)** |
| `cargo test --doc` | Doküman testleri | **0/0 PASS** |

## 2. Miri Bellek Güvenliği & Veri Yarışı Doğrulaması

Ortak bayraklar: `MIRIFLAGS="-Zmiri-disable-isolation -Zmiri-ignore-leaks"` (`cargo +nightly miri test`, `/proc/self/status` okuma ve deneysel modüllerde bilerek geri verilmeyen sayfalar için).

| Hedef | Kapsam | Sonuç |
|---|---|---|
| `--lib --no-default-features` | Çekirdek (`class`, `classical` + `TRANSFER` sharded cache, `stats`, `lib`) | **20/20 PASS** |
| `--test regressions --features stats` | `realloc_same_class_keeps_live_bytes_exact`, `concurrent_alloc_and_free_same_class` (`transfer_push`/`transfer_pop` dahil), `all_routed_classes_round_trip` | **3/3 PASS (3.89 s)** |
| `--lib --no-default-features --features x-slab -- experimental::slab --skip churn_10k` | `x-slab` Miri alt kümesi | **3/3 PASS (2.47 s)** |
| `--lib --no-default-features --features x-bitmap -- experimental::bitmap --skip churn_10k --skip stress_like` | `x-bitmap` Miri alt kümesi | **6/6 PASS (24.28 s)** |
| `--lib --no-default-features --features x-arena -- experimental::arena --skip churn_10k` | `x-arena` Miri alt kümesi | **4/4 PASS (14.74 s)** |
| `--lib --no-default-features --features x-freelist -- experimental::freelist --skip churn_10k` | `x-freelist` Miri alt kümesi | **2/2 PASS (81.27 s)** |

## 3. Hâlâ Yapılabilecek İleri Testler

- **Yayın-kalitesi `mimalloc-bench` / gerçek C/Rust program yükleri:** `cfrac`, `larsonN`, `xmalloc-testN`, `sh6bench`/`sh8bench` gibi gerçekçi üretici/tüketici ve nesne-göçü benchmark'ları (CPU sabitlemeli `taskset -c 0-7` ve çoklu süreç medyanıyla).
- **`cargo-fuzz` / proptest:** Rastgele `(alloc, realloc, dealloc)` dizileriyle uzun süreli bulanıklaştırma.
- **Loom / TSan (`-Z sanitizer=thread`):** Özellikle yüksek çekişmeli çapraz-thread serbest bırakma senaryolarında olası tüm interleaving'lerin sistematik testi.
- **Miri içindeki atlanan uzun testler (`churn_10k`, `stress_like`):** Daha küçük iterasyon sayısıyla (ör. 500 iterasyon) Miri altında ayrıca çalıştırılabilir.
