# yimalloc — Geliştirme Yol Haritası (`0.1.2` → `0.3.0`)

Bu belge, `yimalloc v0.1.1` (`59b9ce4`) kod tabanı, `BENCHMARKS.md` / `rust-app` / `escape-agent` (`oc-bench`) ölçümleri ve `docs/limitations.md` / `docs/remediation-report.md` kayıtlarına dayanarak sırada yapılabilecek somut işleri öncelik sırasıyla listeler.

---

## Mevcut Durum Özeti (`v0.1.1`)

- **Güçlü yanlar:** `[dependencies]` boş, pure-Rust `GlobalAlloc`, zero-`unsafe` entegrasyon; `escape-agent` `oc-bench` cold startup `82.07 ms` (vs `mimalloc` `100.10 ms`, `-%18.0`); 7 pür-Rust uygulamada `mimalloc` crate'ine göre `+%30.8` duvar saati kazancı (`reports/2026-11-28/rust-app/REPORT.md`).
- **Çözülen P0'lar (`0.1.0` → `0.1.1`):** `purge()` sırası (`central` → `large bins` → `warm pools`), `TCACHE_BIN_BUDGET = 256 KiB` ve `TCACHE_LARGE_BUDGET = 256 KiB` (`src/classical.rs:82,88`), `os::free_run` `warm_dirty` muhasebesi, runtime `AT_PAGESZ` sayfa boyutu, `bitmap` 3-durumlu CAS yarışı, tüm `clippy -D warnings` kapıları.
- **Kalan gap:** `oc-bench idle_rss.vmrss` `0.1.0`'daki `68.88–75.13 MB` düzeyinden `0.1.1`'de `59.96 MB` (tek koşuda `PASS`) / `60.84 MB` medyana (`60.14–60.99 MB`, `reports/2026-11-29/escape-agent/REPORT-final.md`) indi — fakat `60 MB` bütçesinin tam sınırında ve `mimalloc`'ın (`54.58–57.30 MB`) hâlâ `~4–5 MB` üzerinde.

---

## Faz 1 — `v0.1.2`: `<= 56 MB` Idle RSS Marjı ve Belge / Hijyen Temizliği

### 1.1 Kalan `~4–5 MB` Idle RSS Farkının Kaynağını Ölçmek ve İndirmek
- **Sorun:** `0.1.1` bütçe sınırını çok dar marjla yakalıyor; kalan fazlalığın per-thread `Tcache` mi yoksa havuz histerezisinden mi geldiği henüz ayrıştırılmadı.
- **Önerilen adımlar:**
  1. **`pool_stats()` / kategori atribüsyon ölçümü (`src/os.rs`, `src/classical.rs`):** `stats` özelliği veya test-only sayaçla 12–18 thread park halindeyken `TCACHE`, `TRANSFER` (~`4.89 MiB` tavan), `CENTRAL[c].empty_page` (`80 × 64 KiB = 5 MiB`), `LARGE_BINS_GLOBAL` (`LARGE_BIN_MAX_BYTES = 8 MiB`, `src/os.rs:56`), `SMALL_POOL` (`MAX_WARM_SMALL_SLICES = 4 MiB`, `src/os.rs:60`) ve `LARGE_POOL` (`MAX_WARM_LARGE_GRANULES = 16 MiB`, `src/os.rs:62`) paylarını ölçmek.
  2. **Havuz tavanlarını A/B denemek:** Özellikle `MAX_WARM_LARGE_GRANULES` (`16 MiB` → `4–8 MiB`), `LARGE_BIN_MAX_BYTES` (`8 MiB` → `2–4 MiB`) ve `CENTRAL[c].empty_page` tutulumunu `oc-bench` altında deneyerek `idle_rss` düşüşünü throughput kaybı olmadan kalibre etmek.
  3. **Canlı idle thread `Tcache` temizliği:** Uzun süre boşta kalan worker thread'lerde (`purge()` veya epoch/idle eşiğiyle) yalnızca boşaltılabilir blokların güvenli geri dönüşüm mekanizmasını değerlendirmek.
- **Hedef:** `oc-bench all` `idle_rss.vmrss` değerinin çoklu tekrarda tutarlı biçimde **`<= 56–57 MB`** bandına inmesi.

### 1.2 `tests/idle_rss.rs` Regresyon Testini Sıkılaştırmak
- **Sorun:** `tests/idle_rss.rs:77-83` ardışık tek-slot 64 KiB tahsis/serbest bırakma yapıyor ve `tests/idle_rss.rs:110` üst sınırı **`baseline + 96 MiB`** olduğu için üretimdeki `+4–18 MB` farkları yakalamıyor.
- **Önerilen adım:** Cross-thread serbest bırakma, çoklu sınıf ve çok-slotlu büyük nesne patlaması (burst → `purge()` → bekleme) içeren gerçekçi bir senaryoda sıkılaştırılmış (`~baseline + 12–16 MiB` gibi gerçek bütçe doğrulamalı) test eklemek.

### 1.3 Yayınlanan Dokümantasyon Tutarsızlıklarını Senkronize Etmek
Aşağıdaki dosyalarda `0.1.1` içine giren `256 KiB` `Tcache` bütçesi ve güncel paket içeriğiyle çelişen eski ifadeler bulunuyor:
- `docs/limitations.md:8-9`: Hâlâ `4 MiB Tcache.large` ve *"the intended <=256 KiB/thread budget was not implemented in 0.1.1"* yazıyor (`src/classical.rs:82,88` ve `src/lib.rs:62-64` ile çelişiyor).
- `docs/remediation-report.md:50-51,62` (ve `:7`): Hâlâ `Tcache` bütçesinin `0.1.1`'de uygulanmadığını ve paket dosya sayısının `60` olduğunu yazıyor (`0.1.1` crates.io paketinde gerçek sayı `62`).
- `docs/internals.md:32,36` ve `README.md:34,83-84`: `Tcache.large` sınırını hâlâ `4 MiB` olarak anlatıyor (`256 KiB` olmalı).
- `TEST_RESULTS.md:224`: `cargo package --list` sonucu `60 files` yerine güncel sayıyla (`62`) güncellenmeli.

### 1.4 Crate Geneli `clippy` Allow Pragmalarını Temizlemek
- **Sorun:** `src/lib.rs:16-19` içinde tüm crate'i kapsayan `#![allow(clippy::needless_range_loop)]` ve `#![allow(clippy::unnecessary_cast)]` bulunuyor.
- **Önerilen adım:** Döngü ve cast'leri düzeltip global `#![allow(...)]` direktiflerini `src/lib.rs`'ten kaldırmak (veya en fazla ilgili tek fonksiyon/modül içine indirmek).

---

## Faz 2 — `v0.2.0`: Mimari Performans & Kapsam Eksiklerini Kapatma

### 2.1 `> 1 MiB` Büyük Nesne Yavaş Yolunu Çözmek (`src/os.rs:57`)
- **Sorun:** `LARGE_POOL_MAX = 1 MiB` olduğu için `8 MiB` ayırmalar ve yüksek churn'lü büyük buffer iş yükleri (`mixed_live_32`) her seferinde `mmap`+`munmap` ödüyor (`8 MiB`: `10,091 ns` vs `mimalloc v3.2.8` `337.8 ns`, `glibc` `13.85 ns` — `BENCHMARKS.md:103-104`, `docs/limitations.md:32-34`).
- **Önerilen adım:** Dinamik veya yapılandırılabilir büyük havuz eşiği (`LARGE_POOL_MAX` artırımı veya `MADV_FREE` + kısa decay/purge penceresi) ekleyip `idle_rss` patlatmadan büyük nesne hızını `mimalloc`/`jemalloc` düzeyine yaklaştırmak.

### 2.2 İsteğe Bağlı C-Tarafı (`override`) ve `crates.io` C-ABI Paketlemesi
- **Sorun:** `preload/` `publish = false` olduğu için `crates.io` paketinden `c-abi` açılsa bile `rusqlite` / gömülü C kütüphanelerinin `malloc`/`free` çağrıları glibc'de kalıyor (`docs/limitations.md:13`). `mimalloc` (`features=["override"]`) bu katmanı da kapsadığı için C-yoğun süreçlerde toplam RSS avantajı sağlıyor.
- **Önerilen adım:** İstek halinde Rust `#[global_allocator]` + C sembollerini (`malloc`, `free`, `calloc`, `realloc`, `posix_memalign`, `aligned_alloc`, `malloc_usable_size`, `malloc_trim`) güvenli şekilde sağlayabilecek ayrı `yimalloc-override` veya feature-gated katmanı değerlendirmek (`__libc_*` riskleri izole edilerek).

### 2.3 Sınıf Tablosu Optimizasyonu (`src/class.rs`) ve Footprint Azaltımı
- **Sorun:** Şu an 80 küçük sınıf var (`src/classical.rs`); bu da `CENTRAL[c].empty_page` (`80 × 64 KiB = 5 MiB`), `TRANSFER` (`80 × 4 shard ≈ 4.89 MiB`) ve `Tcache` satır sayısını büyütüyor (`docs/internals.md:33`).
- **Önerilen adım:** Geometrik sınıf tablosu (`80` → daha kompakt sınıf sayısı) + daha düşük `Tcache` / metadata ayak izini `rust-app` ve `oc-bench` ile A/B ölçmek; yalnızca net kazanç kanıtlanırsa benimsemek.

### 2.4 Deneysel Modüller (`src/experimental/*`) Hakkında Karar ve İyileştirme
Şu an `x-*` modülleri `std::sync::Mutex` kullanıyor, `atfork_prepare` zincirine dahil değil ve OS'e sayfa iade etmiyor (`docs/limitations.md:12`):
- **`x-arena` (`src/experimental/arena.rs:73,312-320`):** Her `dealloc`'ta global `ARENA` kilidi + `O(log n)` binary search darboğazını gidermek (thread-local son-chunk önbelleği + boş chunk iadesi) veya deneyi arşivlemek.
- **`x-slab` (`src/experimental/slab.rs:32-38`):** `free_map` tek yönlü bit haritası yerine geri dönüşümlü bitmap ve boş slab OS iadesi eklemek (veya kaldırmak).
- **`x-transfer`:** `classical` alias'ı olan boş placeholder'ı ya gerçek adaptif-batch deneyine dönüştürmek ya temizlemek.
- **`x-bitmap` (`src/experimental/bitmap.rs`):** `registry::MAX_ENTRIES = 8192` hard limitini (`docs/remediation-report.md:187`) thread çıkışında temizleyebilecek epoch/unregister mekanizması ve `ForkMutex` eklemek.

### 2.5 `hardening` Maliyeti Ölçümü ve OOM Testi
- `benches/` altına `--features hardening` karşılaştırma profili eklemek.
- `tests/alloc_failure.rs` içinde ertelenen (`docs/remediation-report.md:185`) aşamalı OOM (`mmap` fault-injection) testini tamamlamak.

---

## Faz 3 — `v0.3.0` sonrası: Platform Taşınabilirliği & İleri Doğrulama

`v0.3.0` Linux x86_64 üzerinde yayınlandı. Aşağıdaki maddeler `0.3.0` kapsamına alınmadı ve açık kaldı:

1. **Gerçek ARM64 (`aarch64`) ve 16 KiB / 64 KiB Sayfa Çekirdeği Doğrulaması:**
   - Mevcut `page_size()` (`AT_PAGESZ`) çözümü `x86_64` 4 KiB çekirdekte test edildi (`docs/limitations.md:26-27,41-43`). `qemu-aarch64-static` / ARM64 runner ile 16 KiB ve 64 KiB sayfa boyutlu ortamda doğrudan test + CI adımı eklemek.
2. **macOS ve Windows Yerel Backend'leri (`src/os.rs`):**
   - Şu an Linux dışındaki tüm işletim sistemleri doğrudan `std::alloc::System` kullanıyor (`docs/limitations.md:14`). macOS (`mmap`/`mach_vm` + `MADV_FREE`) ve Windows (`VirtualAlloc`/`MEM_RESET` + `FLS` thread teardown) desteği olmadan cross-platform Rust uygulamalarında gerçek `yimalloc` kazanımı sağlanamıyor.
3. **Ağır `LD_PRELOAD` ve Fuzz / Sanitizer Otomasyonu:**
   - `sqlite3`, `redis-server` ve `rustc` gibi C/karma ikililer altında `libyimalloc_preload.so` regresyon koşuları.
   - CI (`.github/workflows/ci.yml`) içine Miri, ASan/TSan ve stateful/differential fuzzer hedeflerinin periyodik koşularını eklemek.

---

## Sürüm Çıkışı Öncesi Standart Doğrulama Kapısı

Her yeni sürüm (`0.1.2`, `0.2.0`, ...) `crates.io`'ya gönderilmeden önce doğrulanması gereken komutlar:

```sh
cargo fmt --all --check
cargo clippy --offline --all-targets -- -D warnings
cargo clippy --offline --all-targets --all-features -- -D warnings
cargo test --offline
cargo test --offline --all-features
cargo test --offline --no-default-features --features hardening
cargo test --offline --no-default-features --features c-abi,hardening
cargo build --offline --release --manifest-path preload/Cargo.toml
cargo package --list --allow-dirty
```

Ek olarak tüketici kapısı (`escape-agent` üzerinden gerçekçi çok-thread sunucu doğrulaması):

```sh
oc-bench all --iterations 20 --idle-seconds 60 --messages 5000
```
