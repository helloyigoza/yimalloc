# yimalloc — yol haritası (`v0.3.1`)

Bu belge güncel `0.3.1` ağacına göredir. Eski `0.1.x` / `0.2.x` maddeleri tarihsel kayıttır; açık işler aşağıdadır.

## Mevcut durum

- Kaynak ağacı dosya başına en fazla 500 satır olacak şekilde bölündü: `src/dispatch/`, `src/classical/`, `src/os/`, `src/cabi/`, `src/profile/`, `src/stats/`, `src/buffer/`, `src/profiles/`.
- Linux doğrudan syscall VM arka ucu ve Windows `VirtualAlloc` arka ucu var. macOS hâlâ `std::alloc::System` kullanıyor.
- Güncel rakip ölçümü: [`docs/benchmarks.md`](docs/benchmarks.md) ve [`results/intel-xeon-ubuntu-24.04-linux-v0.3.1.md`](results/intel-xeon-ubuntu-24.04-linux-v0.3.1.md).
- Bu 4 vCPU Xeon konakta native yimalloc headline geomean: mimalloc `v3.7.3` karşısında **1.265x**, glibc karşısında **2.035x**.
- Aynı konakta mimalloc'a karşı kayıplar: `multithread` scratch 4T (**0.905x**) ve `procon` 4T (**0.616x**).
- `realloc grow_shrink` glibc'ye karşı **0.663x**.
- `LD_PRELOAD` yolu varsayılan global-dynamic TLS yüzünden küçük nesne churn'ünde mimalloc'tan yavaş (preload geomean **0.850x**).

## Açık işler

1. **`procon` ve 4 iş parçacıklı scratch.** Cross-thread free / üretici-tüketici yolunu mimalloc ve jemalloc ile aynı konakta yeniden ölçüp darboğazı `TRANSFER` / uzak free tarafında ayırmak.
2. **`realloc grow_shrink`.** glibc `mremap` / yerinde büyüme ile farkı kapatmak; mimalloc'a karşı kazanılan satırı glibc'ye karşı da korumak.
3. **`LD_PRELOAD` TLS.** Stable derlemede initial-exec benzeri bir TLS maliyeti düşürme yolu aramak; nightly `-Z tls-model=initial-exec` genel dağıtım yolu değil.
4. **macOS VM arka ucu.** `mmap` / `mach_vm` + `MADV_FREE`.
5. **aarch64 16 KiB / 64 KiB sayfa.** `os::page_size()` yolunu gerçek çekirdekte doğrulamak.
6. **Rakip RSS ayarları.** Varsayılan mimalloc / jemalloc satırlarının yanında `MIMALLOC_PURGE_DELAY=0` ve jemalloc `dirty_decay_ms:0` ölçmek.

## Sürüm kapısı

```sh
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --offline
cargo test --offline --features hardening
cargo test --offline --features c-abi,hardening
cargo build --release --manifest-path preload/Cargo.toml
bash benches/run_rivals.sh --full
```
