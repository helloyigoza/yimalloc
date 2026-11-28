# yimalloc: Saf Rust Genel Amaçlı Bellek Ayırıcı için Derinlemesine Araştırma ve Mimari Öneri

> **Sürüm:** 1.0 (wave 1 taslağı) · **Tarih:** 2026-11-27 · **Kapsam:** microsoft/mimalloc, daanx/mimalloc-bench, js2xxx/ferroc, moggedhedien/rimalloc, SFBdragon/talc, microsoft/snmalloc, google/tcmalloc, glibc malloc; yimalloc için klasik taban + deneysel adaylar + ölçüm planı.
>
> **Yöntem notu:** Bu rapordaki dışsal teknik iddialar, 27 Kasım 2026 tarihinde fiilen indirilen kaynak dosyalara, depo README'lerine ve resmî dokümantasyona dayanır. Her bölümde kullanılan kaynaklar metin içinde bağlantı olarak, tam liste ise §12'de verilmiştir. Doğrulanamayan veya proje sözleşmesinde adı geçip kaynakta karşılığı bulunmayan noktalar icat edilmemiş, açıkça "doğrulanmadı" olarak işaretlenmiştir.

## Yönetici Özeti

yimalloc, hiçbir C kaynağı, `build.rs` içinde C derlemesi ve `libc` crate'i kullanmadan, yalnızca `std::alloc::System` üzerinden işletim sisteminden bellek alan bir genel amaçlı bellek ayırıcıdır. Hedef, Rust ekosisteminde `#[global_allocator]` olarak takılabilen, ölçülebilir biçimde hızlı ve dürüstçe belgelenmiş bir ayırıcı üretmektir; iddiaların tamamı gerçek ölçümlere dayanacaktır.

Araştırmanın ana bulgusu şudur: olgun ayırıcıların performansı tek bir "sihirli veri yapısından" değil, birbirini tamamlayan dört katmandan gelir: (i) boyut sınıfları ve sayfa (page/span) düzeyinde ayrıklaştırma, (ii) thread-local veya per-CPU ön cache, (iii) kilitlenmesiz/az kilitlenen merkezî free list ve transfer cache, (iv) OS sayfa yönetimi (purge, eager commit, huge page). mimalloc bu katmanlara *page-local free list sharding* ve üç listeli page modelini ekler ([mimalloc/readme](https://github.com/microsoft/mimalloc#readme), [types.h](https://github.com/microsoft/mimalloc/blob/master/include/mimalloc/types.h)); tcmalloc ölçeği per-CPU `rseq` cache'leri ve transfer cache ile çözer ([tcmalloc/design](https://google.github.io/tcmalloc/design.html), [tcmalloc/rseq](https://google.github.io/tcmalloc/rseq.html)); snmalloc ise uzak thread'e iadeyi mesaj kuyruğu ile tek atomik işleme indirger ([snmalloc/readme](https://github.com/microsoft/snmalloc), [AddressSpace.md](https://github.com/microsoft/snmalloc/blob/main/docs/AddressSpace.md)).

yimalloc'un kısıtları, bu tekniklerin bir kısmını doğrudan kullanılamaz kılar. `libc` yokluğu `mmap`, `madvise`, `MADV_HUGEPAGE`, `MADV_DONTNEED`, `MAP_HUGETLB` ve `malloc_trim` benzeri tüm OS müdahalelerini devre dışı bırakır; yalnızca `System`'in kendi davranışı miras alınır ([Rust/System](https://doc.rust-lang.org/std/alloc/struct.System.html)). Buna karşılık Rust'ın `GlobalAlloc` sözleşmesi, `dealloc` çağrısında `Layout`'u zorunlu kılar ([Rust/GlobalAlloc](https://doc.rust-lang.org/std/alloc/trait.GlobalAlloc.html)); bu, C `free(ptr)` modelinde sayfa haritası (pagemap) gerektiren boyut/konum keşfini büyük ölçüde gereksizleştiren yapısal bir avantajdır.

Önerilen klasik taban: 88 boyut sınıfı (16,32,…,1024 arası 16'şar artışla 64 sınıf ve 1280,1536,…,65.536 arası 24 sınıf; `NUM_CLASSES = 88`), 64 KiB hizalı sayfalar, sayfa başına bitmap + intrusive free list, sınıf başına merkezî free list, thread başına 64 elemanlık thread cache ve ≥1 MiB isteklerde `System`'e doğrudan passthrough. Deneysel adaylardan `x-freelist` (mimalloc tarzı sharded free list), `x-slab` (snmalloc tarzı slab + sınıf başına mesaj kuyruğu), `x-bitmap` (thread başına bitmap shard, `trailing_zeros` + CAS) ve `x-arena` (talc tarzı extendable arena) feature flag arkasında uygulanmıştır; `x-transfer` (tcmalloc tarzı transfer cache) uygulanmamış, klasik yola belgelenmiş bir alias olarak bırakılmış ve kazanan kararından çıkarılmıştır. Her aday için ön-kayıtlı (pre-registered) bir go/no-go ölçütü §10.2'de tanımlanmıştır; hiçbir aday "muhtemelen hızlıdır" gerekçesiyle varsayılan yapılmayacaktır.

Bu raporun ölçülen sonuçlar bölümü (§11), 27 Kasım 2026'daki gerçek `BENCH|` koşu çıktılarından doldurulmuştur: hiçbir deney tek-thread küçük churn'de klasik tabanı geçmediği için varsayılan feature seti boş bırakılmış, hiçbir aday varsayılan yapılmamıştır; klasik taban 1→8 thread'de negatif ölçeklenmektedir ve bu, büyük ölçüde her tahsiste yapılan dört global atomik istatistik güncellemesine bağlanmaktadır (hipotez; §11.5).

## Giriş, Kapsam ve Yöntem

### Problemin tanımı

Bellek ayırıcı, bir programın hemen her soyutlamasının altında durur; bu nedenle ölçüm hatasına en açık optimizasyon alanlarından biridir. Genel amaçlı bir ayırıcı için tek bir optimal algoritma yoktur: her ayırıcı için kötü performans gösterdiği bir iş yükü inşa edilebilir ([mimalloc/readme](https://github.com/microsoft/mimalloc#readme)). Bu raporun amacı "en hızlı" olduğunu iddia etmek değil; hangi mekanizmanın hangi ölçülebilir koşulda kazandığını, saf Rust kısıtları altında neyin uygulanabilir olduğunu ve yimalloc'un hangi deneyi hangi ölçütle kabul edeceğini netleştirmektir.

### Proje kısıtları (yimalloc sözleşmesi)

Rapor boyunca "saf Rust" şu somut anlama gelir:

1. `Cargo.toml` bağımlılığı yok; `dev-dependencies` yalnızca `criterion`.
2. `build.rs` yok, C kaynağı yok, `libc` crate'i yok.
3. Arka bellek yalnızca `std::alloc::System`'in `GlobalAlloc` metotlarıyla alınır: `std::alloc::System.alloc/dealloc/alloc_zeroed/realloc` + `Layout`. **`std::alloc::{alloc, dealloc, ...}` serbest fonksiyonları kullanılmaz**, çünkü bu fonksiyonlar kayıtlı `#[global_allocator]`'a (yani yimalloc'un kendisine) yönlendirir ve sonsuz özyinelemeye yol açar; ayırıcı içinden arka belleğe erişmek için `System` örneğinin metotları açıkça çağrılmalıdır ([Rust/System](https://doc.rust-lang.org/std/alloc/struct.System.html), [Rust/GlobalAlloc](https://doc.rust-lang.org/std/alloc/trait.GlobalAlloc.html)).
4. `#[global_allocator]` olarak kurulduğunda ayırıcının kendisi heap'e bağımlı olamaz: `Vec`, `Box`, `String`, `HashMap`, `format!` yasak; sabit diziler, intrusive listeler, `Mutex`, `RefCell`, `thread_local!`, `OnceLock` serbest.
5. `dealloc(ptr, layout)` her zaman aynı `layout` ile çağrılır; bu, Rust `GlobalAlloc` sözleşmesinin gereğidir ([Rust/GlobalAlloc](https://doc.rust-lang.org/std/alloc/trait.GlobalAlloc.html)).
6. API: `Yimalloc` (`const fn new()`), `with_allocator`, `benchmark_alloc/dealloc`, `heap_stats`, `reset_stats`, `current_rss_bytes`, `peak_rss_bytes`; ayrıntılar proje içi mimari sözleşmesinde sabittir.

### Kaynak doğrulama protokolü

Her bölümde önce depo kaynak kodu veya resmî doküman indirildi, sonra iddia yazıldı. Örneğin:

- mimalloc'un page yapısı ve 73 bin sınırı `include/mimalloc/types.h` içinden doğrulandı ([types.h](https://github.com/microsoft/mimalloc/blob/master/include/mimalloc/types.h)); page free/retire mantığı `src/page.c` ([page.c](https://github.com/microsoft/mimalloc/blob/master/src/page.c)), free yolu ve double-free denetimi `src/free.c` ([free.c](https://github.com/microsoft/mimalloc/blob/master/src/free.c)) okunarak yazıldı.
- mimalloc-bench'in ölçüm biçimi (`/usr/bin/time -f "%e %M %U %S %F %R"`) ve test parametreleri doğrudan `bench.sh` içinden alındı ([bench.sh](https://github.com/daanx/mimalloc-bench/blob/master/bench.sh)).
- tcmalloc'un üç katmanlı yapısı, span ve page boyutları resmî tasarım dokümanından ([tcmalloc/design](https://google.github.io/tcmalloc/design.html)); per-CPU `rseq` mekaniği ayrı tasarım dokümanından ([tcmalloc/rseq](https://google.github.io/tcmalloc/rseq.html)) okundu.
- glibc'nin güncel `tcache` sabitleri (64 küçük + 12 büyük bin, 16 chunk/bin, safe-linking) `malloc/malloc.c` içinden ([glibc/malloc.c](https://github.com/bminor/glibc/blob/master/malloc/malloc.c)), tarihsel gerekçe `NEWS` 2.26 girdisinden ([glibc/NEWS](https://github.com/bminor/glibc/blob/master/NEWS)) doğrulandı.

### Doğrulanamayan veya düzeltilen noktalar

Araştırma sırasında, görev tanımında geçen bazı sembollerin kaynaklarda **bulunmadığı** görüldü; bunlar uydurulmadı, düzeltildi:

- mimalloc'ta `MI_SHUFFLE` adlı bir makro yoktur. Güvenli modda free list karıştırması `src/page.c` içindeki `mi_page_free_list_extend_secure` fonksiyonu ve `_mi_random_shuffle` ile yapılır; en fazla 64 dilim (slice) kullanılır ([page.c](https://github.com/microsoft/mimalloc/blob/master/src/page.c)).
- `mi_option_deferred_free` adlı bir seçenek yoktur. Ertelenmiş serbest bırakma bir *API hook*'udur: `mi_register_deferred_free(fn, arg)` ve heartbeat sayacı ([mimalloc.h](https://github.com/microsoft/mimalloc/blob/master/include/mimalloc.h)); ayrıca page içinde `local_free`, `free`, `xthread_free` listeleri ve heap içinde `thread_delayed_free` vardır ([types.h](https://github.com/microsoft/mimalloc/blob/master/include/mimalloc/types.h)). Toplama sıklığı `mi_option_generic_collect` (varsayılan 10000) ile ayarlanır ([options docs](https://microsoft.github.io/mimalloc/group__options.html)).
- "`mi_option_huge_os_pages`" diye tek bir seçenek yoktur; gerçek adlar `mi_option_reserve_huge_os_pages` ve `mi_option_reserve_huge_os_pages_at`'tır ([options docs](https://microsoft.github.io/mimalloc/group__options.html)).
- snmalloc'ta `Sampling` adlı bir config şablonu bu incelemede doğrulanmadı; doğrulanan şablonlar `StandardConfigClientMeta`, `Pagemap`, `DefaultPal`, `MetaProtectedRangeLocalState` ve `BackendAllocator`'dır ([globalconfig.h](https://github.com/microsoft/snmalloc/blob/main/src/snmalloc/backend/globalconfig.h)).
- talc'ta `lock` adlı bir Cargo feature'ı yoktur; kilitleme `TalcLock`'un `lock_api::RawMutex` generic parametresiyle sağlanır ([talc/Cargo.toml](https://github.com/SFBdragon/talc/blob/master/talc/Cargo.toml), [talc/README](https://github.com/SFBdragon/talc/blob/master/talc/README.md)).
- rimalloc'un "RawVec" benzeri bir Rust'a özgü yeniden yazım kullandığı doğrulanmadı; doğrulanan Rust'a özgü tasarım kararları `&mut` kullanmamak, `Cell`/atomik alanlar, provenance düzeltmeleri ve Miri uyumluluğudur ([rimalloc/readme](https://github.com/moggedhedien/rimalloc)).
- Google'ın "TCMalloc: Large-scale operational experience" başlıklı, aranan belirli bir makalesi bu incelemede doğrulanamadı; bu nedenle tcmalloc bölümü resmî tasarım/rseq/overview dokümanlarına dayandırıldı ([tcmalloc/design](https://google.github.io/tcmalloc/design.html), [tcmalloc/overview](https://google.github.io/tcmalloc/overview.html)).

## 1. microsoft/mimalloc — Free List Sharding'den v3'e

### 1.1 Tasarımın özü

mimalloc, Daan Leijen tarafından Koka ve Lean runtime'ları için geliştirilmiş, yaklaşık 10 bin satırlık, "küçük ve tutarlı veri yapıları" ilkesine dayanan bir genel amaçlı ayırıcıdır ([mimalloc/readme](https://github.com/microsoft/mimalloc#readme)). 27 Kasım 2026 itibarıyla önerilen sürüm `v3.4.5`, kararlı `v2.4.5`, eski `v1.9.15`'tir. Üç sürüm de aynı çekirdek fikri paylaşır; farkları OS bellek yönetimi ve segment sahipliğidir: v3 kilitlenmesiz tasarımı sadeleştirir, thread'ler arası bellek paylaşımını iyileştirir ve büyük iş yüklerinde "çok daha az" bellek kullanabilir; v2 thread-local segmentlerle parçalanmayı azaltır; v1 legacy tasarımdır ([mimalloc/readme](https://github.com/microsoft/mimalloc#readme)).

Temel mekanizma *free list sharding*'dir: her boyut sınıfı için tek büyük free list yerine, her mimalloc page'i (64-bit sistemde genellikle 64 KiB) kendi free list'ine sahiptir. Bu, aynı anda ayrılan nesnelerin bellekte yakın olmasını (locality) ve page'lerin boşalma olasılığının artmasını sağlar; boşalan page OS'a iade edilebilir, böylece uzun ömürlü süreçlerde parçalanma azalır ([mimalloc/readme](https://github.com/microsoft/mimalloc#readme)).

İkinci ve asıl yenilik *free list multi-sharding*'dir: her page için birden fazla liste vardır — thread-local `free` işlemleri için bir liste, eşzamanlı (başka thread'den) `free` işlemleri için başka bir liste. Başka thread'den free etmek tek bir CAS ile mümkün olur; binlerce ayrı free list olduğu için çekişme doğal olarak dağılır. Leijen bunu, skip list'lerde rastgele oracle'ın karmaşık koordinasyonu gereksizleştirmesine benzetir ([mimalloc/readme](https://github.com/microsoft/mimalloc#readme)).

### 1.2 Heap, segment/page hiyerarşisi, boyut sınıfları ve değişmezler

`mi_heap_t`, bir thread'in sahip olduğu page'lerin tamamını tutar: her boyut sınıfı için bir `mi_page_queue_t` (`first`, `last`, `block_size`), hızlı küçük tahsisler için `pages_free_direct[]` işaretçi dizisi, `thread_delayed_free` atomik listesi, `thread_id`, `cookie`, iki adet free list kodlama anahtarı (`keys[2]`) ve istatistik sayaçları. Heap'ler thread'e bağlıdır; belleği başka thread serbest bırakabilir, fakat yalnızca sahibi thread heap'ten allocate edebilir (v3'te "true first-class heaps" ile bu kısıt esnetilir) ([types.h](https://github.com/microsoft/mimalloc/blob/master/include/mimalloc/types.h), [mimalloc/readme](https://github.com/microsoft/mimalloc#readme)).

`types.h`'ye göre 64-bit'te bir segment 32 MiB'dir ve 64 KiB'lik 512 dilime (slice) ayrılır; küçük page 64 KiB, medium page 512 KiB'tır. Eşikler: `MI_SMALL_OBJ_SIZE_MAX` = 8 KiB, `MI_MEDIUM_OBJ_SIZE_MAX` = 64 KiB, `MI_LARGE_OBJ_SIZE_MAX` = 16 MiB. Boyut sınıfı sayısı 73'tür ve sınıflar kabaca %12,5'lik artışlarla üstel aralıklıdır; 73'ten farklı bir bin sayısı derleme zamanında hataya yol açar ([types.h](https://github.com/microsoft/mimalloc/blob/master/include/mimalloc/types.h)).

Bir page üç listeye sahiptir ve bu, tüm free yolunun temelidir:

- `free`: `malloc`'un doğrudan tahsis ettiği bloklar,
- `local_free`: bu thread'in serbest bıraktığı, henüz `free`'ye taşınmamış bloklar,
- `xthread_free`: başka thread'lerin serbest bıraktığı bloklar (alt 2 bit delayed-free flag'leri için kullanılır).

Kod içindeki değişmezler açıkça belgelenmiştir: `used - |thread_free|` canlı blok sayısıdır ve `used + |free| + |local_free| = capacity` olmalıdır. `local_free`'nin ayrı tutulması "monotonic heartbeat" ve ertelenmiş free mekanizması için gereklidir; `thread_free` ise yaygın durumda atomik işlemden kaçınmak içindir ([types.h](https://github.com/microsoft/mimalloc/blob/master/include/mimalloc/types.h)).

Delayed-free durum makinesi dört değerlidir: `MI_USE_DELAYED_FREE`, `MI_DELAYED_FREEING`, `MI_NO_DELAYED_FREE`, `MI_NEVER_DELAYED_FREE`. Başka thread'den gelen ilk free, page doluysa bloğu önce page'in `thread_free` listesine koyar; yalnızca ilk uzak free, heap'in `thread_delayed_free` listesine de eklenir. Böylece "sayfa asla boşalmıyor gibi görünme" riski, sahiplenen thread'in periyodik toplamasıyla kapatılır ([types.h](https://github.com/microsoft/mimalloc/blob/master/include/mimalloc/types.h), [free.c](https://github.com/microsoft/mimalloc/blob/master/src/free.c)).

### 1.3 Alloc/free hızlı yolu ve page retire

Alloc hızlı yolu `page->free` listesinden tek pop'tur; release derlemesinde bu, tek test içeren yaklaşık 7 komuttur (`_mi_page_malloc_zero`). `free` hızlı yolu ise bloğu `local_free`'ye push eder, `used`'u bir azaltır ve sıfıra düşerse `_mi_page_retire` çağırır ([alloc.c](https://github.com/microsoft/mimalloc/blob/master/src/alloc.c), [free.c](https://github.com/microsoft/mimalloc/blob/master/src/free.c)).

Page büyütme (extend) temkinlidir: tek seferde en fazla `MI_MAX_EXTEND_SIZE` = 4 KiB değerinde blok kadar free list kurulur; gerekçe, page'in tamamına dokunmamak ve commit miktarını azaltmaktır. Kod yorumu, `lean` benchmark'ında 1'den 8'e çıkmanın RSS'i %50 artırdığını belirtir ([page.c](https://github.com/microsoft/mimalloc/blob/master/src/page.c)). Page seçiminde "next fit" benzeri bir tarama vardır; `MI_MAX_CANDIDATE_SEARCH` = 4 aday page'e bakılır ve daha dolu page'ler tercih edilerek az kullanılan page'in boşalıp iade edilmesi hedeflenir ([page.c](https://github.com/microsoft/mimalloc/blob/master/src/page.c)).

Retire politikası da ölçülmüştür: tamamen boşalan bir page hemen iade edilmez; `MI_RETIRE_CYCLES` = 16 (büyük sınıflarda 4) saykıl boyunca kuyrukta tutulur, çünkü benchmark'lar sık sık "hepsini serbest bırak, sonra yeniden ayır" deseni üretir. Kod, bu davranışın benchmark kaynaklı olduğunu açıkça not eder ([page.c](https://github.com/microsoft/mimalloc/blob/master/src/page.c)).

### 1.4 Eager commit, purge ve huge OS pages

mimalloc'un OS katmanı üç ayrı kaldıraç sunar:

- **Eager commit:** `mi_option_eager_commit` (varsayılan 1) segmentlerin doğrudan commit edilmesini sağlar; `mi_option_eager_commit_delay` (NetBSD dışında varsayılan 1) "thread başına ilk N segment eager commit edilmez, page page talep üzerine commit edilir" anlamına gelir ([options.c](https://github.com/microsoft/mimalloc/blob/master/src/options.c)). Arena için `mi_option_arena_eager_commit` varsayılan 2'dir ve yalnızca overcommit sistemlerde (Linux) etkinleşir ([options docs](https://microsoft.github.io/mimalloc/group__options.html), [mimalloc/readme](https://github.com/microsoft/mimalloc#readme)). README, eager commit'in *commit* miktarını artırdığını ama *peak RSS*'i artırmadığını vurgular ([mimalloc/readme](https://github.com/microsoft/mimalloc#readme)).
- **Purge:** `mi_option_purge_delay` ile boş page'lerin OS'a iadesi geciktirilir; README v3 için varsayılanı 1000 ms olarak verir (0 anında purge, −1 tamamen kapalı). Kaynak `options.c` ise legacy tabloda `purge_delay` için 10 ms varsayılanı gösterir; bu iki değer farklı sürüm/dallara aittir ve rapor hangi sürümün ölçüldüğünü belirtmeden tek bir sayı kullanmamalıdır ([mimalloc/readme](https://github.com/microsoft/mimalloc#readme), [options.c](https://github.com/microsoft/mimalloc/blob/master/src/options.c)). `mi_option_purge_decommits` varsayılan 1'dir; Linux'ta bu `MADV_DONTNEED` kullanır ([options.c](https://github.com/microsoft/mimalloc/blob/master/src/options.c)). `MADV_DONTNEED`, anonim özel eşlemelerde RSS'i hemen düşürür ([madvise(2)](https://man7.org/linux/man-pages/man2/madvise.2.html)).
- **Huge OS pages:** `mi_option_reserve_huge_os_pages` başlangıçta N adet 1 GiB huge page rezerve eder; `mi_option_reserve_huge_os_pages_at` belirli bir NUMA düğümünde rezervasyon yapar. Ayrıca `mi_option_allow_large_os_pages` 2/4 MiB büyük sayfalara izin verir ve eager commit'i gerektirir ([options docs](https://microsoft.github.io/mimalloc/group__options.html), [mimalloc/readme](https://github.com/microsoft/mimalloc#readme)). README, fork ile huge page kullanımının COW nedeniyle 1 GiB'lik kopyalara yol açabileceği konusunda uyarır ([mimalloc/readme](https://github.com/microsoft/mimalloc#readme)).

v3 ayrıca Transparent Huge Page (THP) farkındalığı ekler: `mi_option_allow_thp` Linux'ta varsayılan 2'dir; THP algılanırsa v3 `minimal_purge_size`'ı 2 MiB'a çekerek purge sırasında huge page'lerin parçalanmasını önler ([options docs](https://microsoft.github.io/mimalloc/group__options.html), [mimalloc/readme](https://github.com/microsoft/mimalloc#readme)). Bu mekanizmaların tamamı `mmap`/`mprotect`/`madvise` gerektirir; yimalloc'un `libc` yasağı nedeniyle **doğrudan uygulanamaz** (bkz. §8, §10).

### 1.5 Güvenlik seçenekleri

`MI_SECURE` seviyeleri `types.h`'de açıkça tanımlıdır ([types.h](https://github.com/microsoft/mimalloc/blob/master/include/mimalloc/types.h)):

| Seviye | Sağladığı koruma |
|---|---|
| 1 | Metadata çevresinde guard page, arena adreslerinin rastgeleleştirilmesi, metadata bozulmasında abort |
| 2 | Page içinde göreli adreslerin rastgeleleştirilmesi |
| 3 | Free list'lerin şifrelenmesi (bozulmuş liste ve geçersiz pointer free tespiti) |
| 4 | Double-free denetimi (daha pahalı) |
| 5 | Her mimalloc page'in sonunda guard page (çok pahalı) |

Ek olarak `MI_DEBUG` seviyeleri 1–3 arasında assertion ve değişmez denetimi yapar; `MI_PADDING` her bloğun sonuna canary koyar ve overflow'u byte hassasiyetinde yakalar ([types.h](https://github.com/microsoft/mimalloc/blob/master/include/mimalloc/types.h), [free.c](https://github.com/microsoft/mimalloc/blob/master/src/free.c)). README, güvenli modun ortalama performans cezasını "yaklaşık %10" olarak verir ([mimalloc/readme](https://github.com/microsoft/mimalloc#readme)).

Double-free tespiti iki aşamalıdır: önce ucuz bir sezgisel kontrol (bloğun `next` alanı hizalı ve aynı page içinde veya NULL mu?), sonra `free`, `local_free`, `thread_free` listelerinde kapasiteyle sınırlı doğrusal arama. Kapasiteden uzun liste "bozulmuş liste (muhtemelen double free)" hatası üretir; arama sonsuz döngüye karşı sayaçla sınırlanır ([free.c](https://github.com/microsoft/mimalloc/blob/master/src/free.c)). Bu denetim yalnızca `MI_CHECK_DOUBLE_FREE` tanımlıyken (güvenli mod ≥4 veya debug) derlenir; release'de sıfır maliyetlidir ([types.h](https://github.com/microsoft/mimalloc/blob/master/include/mimalloc/types.h)).

### 1.6 Ne zaman kazanır, ne zaman kaybeder?

mimalloc'un kendi README'si, benchmark suite'inde jemalloc, tcmalloc ve Hoard'a karşı "tutarlı biçimde" önde olduğunu ve sıklıkla daha az bellek kullandığını iddia eder ([mimalloc/readme](https://github.com/microsoft/mimalloc#readme)). Teknik rapor (MSR-TR-2019-18), redis üzerinde tcmalloc'a karşı %7, jemalloc'a karşı %14 hız avantajı bildirir; rapordaki tasarım üç page-local sharded free list ve "temporal cadence" üzerinedir ([MSR-TR-2019-18](https://www.microsoft.com/en-us/research/publication/mimalloc-free-list-sharding-in-action/)). Ancak bu sayılar yazarların kendi ölçüm ortamına aittir ve raporun kapsadığı tasarım v1 dönemine işaret eder; v2/v3 mekanizmaları (thread-local segmentler, true first-class heap'ler, THP farkındalığı) rapordan sonradır ([mimalloc/readme](https://github.com/microsoft/mimalloc#readme)).

Kazanma eğilimi belirgindir: çok thread'li sunucu desenleri (`larsonN`), üretici/tüketici ayrışması (`xmalloc-testN`), ters sırada free (`sh6bench`) ve thread'ler arası nesne göçü (`mstressN`) mimalloc'un sharded free list'lerinin doğrudan hedeflediği yüklerdir; README bu testlerde farkın "çok büyük" olabildiğini söyler ([mimalloc/readme](https://github.com/microsoft/mimalloc#readme)). README'nin 2021 tarihli 16 çekirdekli AMD 5950X ölçüm anlatısındaki somut iddialar şunlardır: `sh6bench`'te mimalloc jemalloc'tan "2,5 kattan fazla" hızlıdır; `sh8bench`'te nesne göçü eklenince tcmalloc "öncekinden 10 kat yavaş" hâle gelir; `xmalloc-testN`'de mimalloc "çok büyük bir farkla" öndedir ve yalnızca rpmalloc, TBB ve glibc de iyi ölçeklenir; tek thread'li `cfrac`'ta fark küçüktür ([mimalloc/readme](https://github.com/microsoft/mimalloc#readme)). Bu sayılar yazarların kendi suite'ine ve tek makineye aittir; bağımsız tekrar değildir ve rapor bunu böyle etiketler.

Buna karşılık README'nin kendisi iki sınırı kabul eder: (i) çok büyük ve uzun ömürlü sunucu iş yükleri ile en kötü durum gecikmeleri mevcut suite'te tam temsil edilmez; (ii) `xmalloc-testN` gibi sentetik aşırı yüklerde jemalloc ve tcmalloc dahil endüstriyel ayırıcılar da kötüleşebilir ([mimalloc/readme](https://github.com/microsoft/mimalloc#readme)). Bu nedenle "mimalloc her yerde kazanır" genellemesi yanlıştır; kazanç, thread'ler arası free ve page-local locality'nin baskın olduğu yüklerde yoğunlaşır. glibc'ye karşı fark, tek thread'li küçük tahsislerde glibc `tcache`'nin de hızlı olması nedeniyle küçülür ([glibc/NEWS](https://github.com/bminor/glibc/blob/master/NEWS)); yine de mimalloc'un thread başına page sharding'i, glibc'nin arena kilidi ve tek listeli tcache'sine göre çapraz-thread free'de yapısal avantaj sağlar. Bir başka kayıp senaryosu, `libc` olmadan çalışan ortamlardır: mimalloc'un kazancının önemli bir kısmı `mmap` tabanlı arena/purge/huge page yönetiminden gelir; bu API'ler yoksa (yimalloc'un durumu) mimalloc'un üstünlüğü yalnızca algoritmik katmana indirgenir.

### 1.7 yimalloc için çıkarımlar

- Page-local sharding ve "sahiplik thread'i + uzak free listesi" ayrımı, `libc` olmadan da uygulanabilir; yalnızca atomikler ve sabit tablolar gerekir.
- mimalloc'un `used` sayacı ve üç listeli modeli, yimalloc'un page metadata'sı için doğrudan şablon olabilir; ancak yimalloc'ta `dealloc` `Layout` aldığı için sınıf keşfi için page taramasına gerek yoktur.
- Huge page, eager commit ve purge kaldıraçları `mmap`/`madvise` gerektirdiğinden yimalloc kapsamı dışıdır; bu, yimalloc'un büyük sunucu RSS davranışında mimalloc'a karşı yapısal olarak geride kalacağı anlamına gelir ve dürüstçe belgelenmelidir.
- `MI_SECURE` tarzı şifreli free list, saf Rust'ta uygulanabilir (anahtar saklama + XOR); ancak maliyeti ölçülmeden varsayılan yapılmamalıdır.

## 2. daanx/mimalloc-bench — Ölçüm Yöntemi

### 2.1 Çalıştırma modeli ve ölçülen büyüklükler

mimalloc-bench, Unix benzeri sistemler için tasarlanmış, `build-bench-env.sh all` ile ayırıcıları ve benchmark programlarını `extern/` altına indirip derleyen, sonra `out/bench` dizininden `bench.sh` ile çalıştırılan bir suite'tir ([mimalloc-bench/readme](https://github.com/daanx/mimalloc-bench)). Ayırıcı seçimi `LD_PRELOAD` iledir; sistem ayırıcısı `sys` olarak özel işaretlenir (`SYSMALLOC=1`) ve glibc varsayılan olarak kullanılır ([bench.sh](https://github.com/daanx/mimalloc-bench/blob/master/bench.sh)).

Ölçüm, GNU `time` ile yapılır:

```
$timecmd -a -o "$benchres.line" -f "$1 $2 %e %M %U %S %F %R" \
    /usr/bin/env $3 $run_wrap $4
```

Buradaki alanlar sırasıyla gerçek süre (`%e`), maksimum RSS (`%M`, KiB), user CPU (`%U`), system CPU (`%S`), major page fault (`%F`) ve minor page fault (`%R`)'dir ([time(1)](https://man7.org/linux/man-pages/man1/time.1.html)). Sonuçlar `benchres.csv` dosyasına şu başlıkla yazılır: `# benchmark allocator elapsed rss user sys page-faults page-reclaims` ([bench.sh](https://github.com/daanx/mimalloc-bench/blob/master/bench.sh)). Bazı testlerde süre değil "relative time" normalize edilir: redis'te `2.000.000 / ops_per_sec`, larson'da programın yazdırdığı süre, rptest'te yine `2.000.000 / memory_ops`, xmalloc'da programın `rtime` alanı, glibc-thread'de `1.000.000.000 / iterations` ([bench.sh](https://github.com/daanx/mimalloc-bench/blob/master/bench.sh)).

Komut satırı denetimleri ölçüm disiplini açısından önemlidir: `--procs=<n>` eşzamanlılık, `-r=<n>` tüm suite tekrarı, `-n=<n>` her testin tekrarı, `-s=<n>` testler arası uyku, `-T=<n>` zaman aşımı, `--external=<file>` harici ayırıcı listesi ([bench.sh](https://github.com/daanx/mimalloc-bench/blob/master/bench.sh)). Varsayılanlar `repeats=1`, `test_repeats=1`, `sleep=0`'dır; yani "tek koşu" varsayılanı bilinçli bir tercih değil, hızlı kullanım kolaylığıdır. Bu, sonuçların tek başına tekrarlanabilirlik kanıtı sayılmaması gerektiği anlamına gelir.

### 2.2 Suite bileşenleri ve her birinin ölçtüğü şey

README'nin sınıflandırmasına göre birinci grup gerçek programlar, ikinci grup stres testleridir ([mimalloc-bench/readme](https://github.com/daanx/mimalloc-bench)):

| Test | Ne ölçer | Doğrulanan parametre |
|---|---|---|
| `cfrac` | Çok sayıda küçük, kısa ömürlü tahsis (continued fraction factorization) | `./cfrac 17545186520507317056371138836327483792789528` |
| `espresso` | Cache-aware allocation; PLA analizörü | `./espresso largest.espresso` |
| `barnes` | Çok az tahsis, çok thread'li n-body | `./barnes` |
| `gs` | Ghostscript ile ~5000 sayfalık PDF işleme | `gs -dBATCH -dNODISPLAY large.pdf` |
| `lua` | Lua interpreter derlemesi | `make -j $procs` |
| `leanN` | Lean derleyicisinin kendi stdlib'ini N thread ile derlemesi | `lean --make -j min(8,procs)` |
| `redis` | Gerçek sunucu; saniyedeki istek | `redis-benchmark -r 1000000 -n 100000 -q -P 16 lpush a 1 2 3 4 5 lrange a 1 5` |
| `rocksdb` | LSM ağır yük | `db_bench --benchmarks=fillrandom` |
| `larsonN` | Sunucu benzeri "bleeding": bazı nesneler başka thread'de free edilir | `./larson 5 8 1000 5000 100 4141 $procs` |
| `larsonN-sized` | Aynı, sized dealloc ile | `./larson-sized ...` |
| `alloc-testN` | Pareto boyut dağılımı; thread başına 100M tahsis, ≤1 KiB | `./alloc-test $procs` (max 16) |
| `cache-scratch` | Passive false sharing: thread'ler kendi nesnesini free edip hemen yenisini alır | `./cache-scratch 1 1000 1 2000000 $procs` |
| `cache-thrash` | Heap cache locality | `./cache-thrash ...` |
| `sh6benchN` | Bazı nesneler LIFO, bazıları ters sırada free | `./sh6bench $((procs*2))` |
| `sh8benchN` | sh6 + thread'ler arası göç | `./sh8bench $((procs*2))` |
| `xmalloc-testN` | Üretici-tüketici ayrışması: testin tasarımı 100 saf tahsisçi / 100 saf serbestleştirici tanımlar; suite bunu `-w` ile ölçekler | `./xmalloc-test -w $procs -t 5 -s 64` |
| `mstressN` | Fazlar arasında thread'ler ölür, bazı nesneler yaşar | `./mstress $procs 50 25` |
| `mleak` | Thread sonlanmasının bellek "sızdırmaması" | `./mleak 5` ve `./mleak 50` |
| `rptestN` | rpmalloc-benchmark türevi gerçekçi desen | `./rptest $procs 0 1 2 500 1000 100 8 16000` |
| `glibc-simple`, `glibc-thread` | glibc benchtests | `./glibc-simple`, `./glibc-thread $procs` |
| `malloc-large` | 5–25 MiB arası büyük bloklar, aynı anda en fazla 20 canlı | `./malloc-large` |
| `rbstress`, `z3`, `linux`, `lean-mathlib`, `spec-*`, `security` | Ek gerçek/stres ve güvenlik testleri | bench.sh ilgili case'leri |

Tablo, `bench.sh` içindeki gerçek çağrılardan ve README açıklamalarından derlenmiştir ([bench.sh](https://github.com/daanx/mimalloc-bench/blob/master/bench.sh), [mimalloc-bench/readme](https://github.com/daanx/mimalloc-bench)). `malloc-large`'ın README'si testin 5–25 MiB aralığında ve en fazla 20 canlı blokla çalıştığını doğrular ([malloc-large/README](https://github.com/daanx/mimalloc-bench/blob/master/bench/malloc-large/README.md)). `alloc-test`'in kaynağı OLogN Technologies'in "gerçek dünya yüklerini taklit etme" çalışmasıdır ve test thread başına 100 milyon tahsis yapar ([alloc-test/README](https://github.com/daanx/mimalloc-bench/blob/master/bench/alloc-test/README.md)).

### 2.3 Adalet pratikleri ve tuzaklar

Suite'in güçlü yanları: aynı binary'lerin aynı `LD_PRELOAD` mekanizmasıyla çalıştırılması, böylece uygulama kodunun değişmemesi; gerçek programlar ile sentetik stres testlerinin bir arada kullanılması; RSS'in `%M` ile ölçülmesi; ve tüm ayırıcıların aynı derleme zinciri/konteyner içinde üretilmesi ([bench.sh](https://github.com/daanx/mimalloc-bench/blob/master/bench.sh)).

Zayıf yanları ve dikkat edilmesi gerekenler:

1. **CPU pinning yok.** `bench.sh` içinde `taskset` veya `sched_setaffinity` kullanımı yoktur; thread'ler serbestçe göç edebilir. Bu, özellikle per-CPU cache ve NUMA duyarlı ayırıcılarda sonuçları bozabilir ([bench.sh](https://github.com/daanx/mimalloc-bench/blob/master/bench.sh), [taskset(1)](https://man7.org/linux/man-pages/man1/taskset.1.html)).
2. **Varsayılan tek koşu.** `-r` ve `-n` verilmedikçe tek ölçüm alınır; ısınma (warmup) için ayrı bir faz yoktur, yalnızca `sleep` ile testler arası bekleme vardır ([bench.sh](https://github.com/daanx/mimalloc-bench/blob/master/bench.sh)).
3. **`xmalloc-testN` RSS'i anlamsızdır.** README açıkça "program ne kadar hızlıysa o kadar çok tahsis eder" diyerek bu testin bellek kullanımının değerlendirilmemesi gerektiğini söyler ([mimalloc-bench/readme](https://github.com/daanx/mimalloc-bench)).
4. **Dinamik yükleme sınırı.** `LD_PRELOAD` yalnızca dinamik olarak bağlanan binary'lerde çalışır; statik binary'lerde veya farklı libc davranışlarında sonuç taşınmaz ([bench.sh](https://github.com/daanx/mimalloc-bench/blob/master/bench.sh)).
5. **Platform sızıntıları.** macOS'ta `sh6bench`, `sh8bench`, `redis` hariç tutulur; Lean kurulu değilse Lean testleri atlanır; kimi güvenlik ayırıcıları `vm.max_map_count` sınırına takılır ve README bunun için `sysctl` önerir ([mimalloc-bench/readme](https://github.com/daanx/mimalloc-bench)).
6. **Sonuçların yorumu.** README, sentetik benchmark'ların "asla karşılaşılmayacak" durumları test edebileceğini ve en iyi endüstriyel ayırıcıların bile bazı sentetik testlerde kötüleşebileceğini kabul eder ([mimalloc-bench/readme](https://github.com/daanx/mimalloc-bench)).

### 2.4 Sabit iterasyon, ısınma ve harness kaynaklı churn

Suite'in iterasyon sayıları test başına sabittir ve kaynakta görülebilir: `alloc-test` thread başına 100 milyon tahsis yapar ([mimalloc-bench/readme](https://github.com/daanx/mimalloc-bench)); `cfrac` sabit bir 38 haneli tamsayıyı çarpanlarına ayırır; `cache-scratch` ve `cache-thrash` sabit `2000000` iterasyonla çalışır; `larson` sabit `5 8 1000 5000 100 4141` parametreleriyle başlar ([bench.sh](https://github.com/daanx/mimalloc-bench/blob/master/bench.sh)). Sabit iterasyon, farklı ayırıcıların aynı iş miktarını yapmasını garanti eder; aksi halde "daha hızlı ayırıcı daha çok iş yapar" yanılgısı doğar (`xmalloc-testN` RSS'inin anlamsız olmasının nedeni tam olarak budur) ([mimalloc-bench/readme](https://github.com/daanx/mimalloc-bench)).

Isınma için ayrı bir faz yoktur; ilk iterasyonlar ölçüme dahildir. Bu, sonuçların soğuk cache/page-fault etkilerini içerdiği anlamına gelir ve özellikle page tabanlı ayırıcılarda ilk dokunuş maliyetini abartabilir. Buna karşılık `bench.sh`, testler arasında `-s=<n>` ile uyku koyabilir; bu, ısınma değil, süreçler arası ayrıştırma amaçlıdır ([bench.sh](https://github.com/daanx/mimalloc-bench/blob/master/bench.sh)).

Harness kaynaklı churn, `LD_PRELOAD` modelinin kaçınılmaz bir riskidir: benchmark programının kendi `printf`/`malloc` çağrıları, `time` sarmalayıcısının fork/exec maliyeti ve `redis-server` gibi yardımcı süreçlerin ayırıcıyı kirletmesi mümkündür. Suite bunu kısmen `outfile` ayrımı ve `time` ile ölçülen sürecin kendisi üzerinden yönetir; yine de `redis` testinde sunucunun ayrı bir süreç olarak başlatılması ve `redis-benchmark`'ın istemci tarafında ölçüm yapması, ayırıcı etkisini istemci/sunucu arasında böler ([bench.sh](https://github.com/daanx/mimalloc-bench/blob/master/bench.sh)). yimalloc'un kendi harness'ı bu belirsizliği taşımayacak şekilde tek süreçli ve tek binary'li tasarlanmalıdır.

### 2.5 yimalloc için çıkarımlar

yimalloc'un kendi harness'ı (criterion tabanlı) mimalloc-bench'in *ölçüm felsefesini* ödünç almalı, fakat zayıflıklarını düzeltmelidir: gerçek program yükleri yerine sentetik ama iyi tanımlanmış iş yükleri; CPU affinity sabitleme; en az 3 süreç tekrarı; RSS için hem `VmHWM` hem `%M`; ve `xmalloc` benzeri testlerde RSS'i raporlamama. Criterion'ın istatistiksel çıktısı `bench.sh`'in tek sayı yaklaşımından daha güvenilirdir; ancak criterion de tek başına süreçler arası gürültüyü (frekans ölçekleme, komşu yük) modellemez. Bu nedenle harness, criterion'ı *süreç içi* ölçüm için, süreçler arası tekrarı ise dış kabuk döngüsü için kullanmalıdır (§9).

## 3. js2xxx/ferroc — Rust'ta kilitlenmesiz ayırıcı

### 3.1 Mimari

ferroc ("ferrum" + "malloc"), Rust ile yazılmış, mimalloc'tan ilham alan kilitlenmesiz (lock-free) bir ayırıcıdır; amaç "diğer ana akım ayırıcılar kadar hızlı olmak" ve aynı zamanda gömülü/bare-metal entegrasyonlar gibi esnek yapılandırmalar sunmaktır ([ferroc/readme](https://github.com/js2xxx/ferroc)). Yapı üç katmandır:

- `Arenas<B>`: `BaseAlloc` implementasyonundan (mmap veya static) 4 MiB hizalı chunk'lar alır; her arena bir chunk + bitmap header'dan oluşur ve en fazla 112 arena tutulur (`MAX_ARENAS = 112`) ([arena.rs](https://github.com/js2xxx/ferroc/blob/master/src/arena.rs)).
- `Context` / `Heap`: thread'e bağlı bağlam ve ayırma birimi; `Heap` içinde `direct_shards` (≤1 KiB için doğrudan O(1) indeks), `Bin`'ler, `full_shards`, `huge_shards` ve `delayed_free` atomik yığını bulunur ([heap.rs](https://github.com/js2xxx/ferroc/blob/master/src/heap.rs)).
- `Slab`/`Shard`: en küçük arena birimi slab (`FE_SLAB_SHIFT`, varsayılan 22 → 4 MiB), slab'ın en küçük alt birimi shard (`FE_SHARD_SHIFT`, varsayılan 16 → 64 KiB) ([ferroc/readme](https://github.com/js2xxx/ferroc), [lib.rs](https://github.com/js2xxx/ferroc/blob/master/src/lib.rs)).

Boyut sınıfları bit hileleriyle hesaplanır: `GRANULARITY` 16 (finer-grained özelliğinde 8), `SMALL_MAX` = 1 KiB, `MEDIUM_MAX` = `SHARD_SIZE/2` = 32 KiB, `LARGE_MAX` = `min((SLAB_SIZE - SHARD_SIZE)/2, SLAB_SIZE*15/32)` ≈ 1,875 MiB (varsayılan 4 MiB slab ile) ([heap.rs](https://github.com/js2xxx/ferroc/blob/master/src/heap.rs)). Bu sınırların üstü "huge" kabul edilir ve ayrı bir slab olarak yönetilir.

### 3.2 Bypass tasarımı ve öğrenilenler

ferroc'un hızlı yolu, "boyut sınıfı → shard" aramasını ortadan kaldıran bir *bypass*'tır: 1 KiB'e kadar olan boyutlarda `direct_index(size) = size >> 4` doğrudan `direct_shards` dizisine indeks verir; bin/liste araması yapılmaz. Daha büyük boyutlarda `obj_size_index` bit işlemleriyle bin'i bulur ([heap.rs](https://github.com/js2xxx/ferroc/blob/master/src/heap.rs)). Bu, mimalloc'un "page queue" aramasına karşılık gelen ama daha basit bir mekanizmadır.

mimalloc'tan öğrenilen öğeler kaynakta izlenebilir:

- **Shard-local free list ve uzak free:** aynı thread'den free hızlı yolda `shard.push_block`; başka thread'den free `Shard::push_block_mt` ile uzak shard'a yazılır ve sahibi topladığında (`collect` / `try_free_delayed`) yerelleştirilir ([heap.rs](https://github.com/js2xxx/ferroc/blob/master/src/heap.rs)).
- **Ertelenmiş free listesi:** `delayed_free` atomik LIFO; `try_free_delayed` CAS ile listeyi alır, `free_delayed_contended` her bloğu shard'a iade eder; shard "reset_delayed" diyorsa doğrudan free edilir ([heap.rs](https://github.com/js2xxx/ferroc/blob/master/src/heap.rs)).
- **Abandoned slab yönetimi:** thread ölümünde slab "abandoned" listesine girer; yeniden tahsis `try_reclaim` ile en fazla `MAX_TRIAL = 8` aday dener; kullanılamayan slab `deallocate` edilir ([arena.rs](https://github.com/js2xxx/ferroc/blob/master/src/arena.rs)).
- **Arena bitmap'i:** her arena, chunk içindeki slab'ların dolu/boş durumunu bitmap ile izler; `allocate_slices` ilk uygun bit aralığını bulur ([arena.rs](https://github.com/js2xxx/ferroc/blob/master/src/arena.rs)).

### 3.3 Hangi benchmark'ları hedefliyor, hangi ödünleşimler var?

README, mimalloc-bench'in bir alt kümesini kullandığını, 16 GB RAM ve Intel i7-10750H üzerinde 10 tekrar yaptığını ve yalnızca süre/bellek grafikleri yayımladığını söyler; sayısal tablo vermez ([ferroc/readme](https://github.com/js2xxx/ferroc)). Depo ağacı (`git/trees?recursive=1`) kontrol edildiğinde ayrı bir `docs/` dizini **yoktur**; tasarım bilgisi README, `src/lib.rs` dokümantasyonu ve `src/arena.rs`/`src/heap.rs`/`src/slab.rs` kaynak yorumlarına dağılmıştır. Yani ferroc için "tasarım dokümanı" birincil kaynak değil, kodun kendisidir. Bu nedenle ferroc'un performans iddiaları bu rapor açısından *doğrulanabilir sayısal iddia* değildir; yalnızca yöntem beyanıdır.

Ödünleşimler belirgindir: (i) crate yalnızca nightly Rust ile derlenir ve birçok unstable özellik kullanır ("use it with care"); (ii) varsayılan global ayırıcı `base-mmap` üzerinden OS'a bağlanır ve bu yol `std` + `libc` gerektirir; (iii) `base-static` ile gömülü kullanım mümkündür ama chunk'ların en az 4 MiB hizalı olması gerekir; (iv) "finer-grained" özelliği parçalanmayı azaltırken minimum hizalamayı 16'dan 8'e düşürür ve SIMD hizalaması bekleyen programlarda hataya yol açabilir ([ferroc/readme](https://github.com/js2xxx/ferroc)). Bu son nokta, hizalama ile boyut sınıfı tasarımının birbirine bağlı olduğunun somut kanıtıdır.

### 3.4 yimalloc için çıkarımlar

ferroc, "Rust'ta mimalloc benzeri tasarım" için en okunabilir referanstır: `direct_shards` bypass'ı, 64 KiB shard boyutu ve abandoned slab denemeleri doğrudan uyarlanabilir. Ancak ferroc'un 4 MiB slab ve 112 arena sınırı, yimalloc'un 64 KiB page ve sabit tablo bütçesiyle uyumsuzdur; yimalloc daha küçük granülerlikle (64 KiB page, 16–65.536 bayt sınıflar) başlamalıdır. Ayrıca ferroc nightly ve `libc`ye bağımlıdır; yimalloc'un stable ve libc'siz hedefi için uygun değildir, yalnızca tasarım referansıdır.

## 4. moggedhedien/rimalloc — mimalloc'un Rust'a portu

### 4.1 Kapsam ve mimari eşleme

rimalloc, mimalloc `v2.3.2`'nin "pure-Rust portu" olarak tanımlanır: per-thread heap'ler, sharded free list'ler ve kilitlenmesiz çapraz-thread free'ler ([rimalloc/readme](https://github.com/moggedhedien/rimalloc)). README'deki eşleme tablosu C dosyalarını Rust modüllerine bağlar: `types.h` → `constants.rs`, `page.rs`, `segment.rs`, `heap.rs`; `segment.c` → 32 MiB segmentler, 64 KiB slice'lar, span kuyrukları, abandonment; `page.c` → `page_ops.rs`; `alloc.c`/`free.c` → `alloc.rs`/`free.rs`; `arena.c` → 1 GiB+ rezervasyonlar, bitmap blok sahiplenme, lazy purge ([rimalloc/readme](https://github.com/moggedhedien/rimalloc)). Bu, mimalloc v2'nin 73 bin, 32 MiB segment ve 64 KiB slice yapısının Rust'ta korunduğunu gösterir.

Kodun doğruladığı değişmezler: `used - |thread_free|` = canlı blok sayısı; `used + |free| + |local_free| = capacity ≤ reserved`; her segmentin slice dizisinde free span'lar bir bölüntü oluşturur; span başları `slice_count`, iç slice'lar geriye ofset taşır ([rimalloc/readme](https://github.com/moggedhedien/rimalloc)). Bunlar mimalloc §1.2'deki değişmezlerin birebir aynısıdır.

### 4.2 Rust'a özgü ne değişiyor?

README'nin "Rust-specific design" bölümü şunları sayar ([rimalloc/readme](https://github.com/moggedhedien/rimalloc)):

1. **Çekirdekte `&mut` yok.** Page/segment metadata'sı `Cell` ve atomiklerle, paylaşılan referanslar üzerinden erişilir; çünkü bu yapılar başka thread'lerin çapraz-thread free listelerinden erişilebilir. README bunu "hem sağlam hem bedava" olarak niteler.
2. **Provenance uyumu.** Segment eşlemeleri provenance'ı korur; `ptr → segment` adres maskesi pointer'ları `with_exposed_provenance` ile yeniden kurar; komşu slice aritmetiği segmentin `slices` dizisi üzerinden yapılır. Test suite Miri (Stacked Borrows) altında, `cfg(miri)` OS shim'i ile geçer.
3. **Ertelenmiş unmap.** Segmentler, çağrı yığınında referans varken OS'a iade edilmez; ölü bölgeler intrusive bir "pending" listesine girer ve API sınırlarında boşaltılır.
4. **Segment/thread metadata cache'leri.** Ölü segmentler ve thread verileri kilitlenmesiz yığınlarda geri dönüştürülür; segment/thread churn'ü syscall'suz olur.
5. **Thread-local erişimi.** Apple arm64'te varsayılan heap ayrı bir pthread TSD slot'unda tutulur (C mimalloc'un `MI_TLS_SLOT`'u gibi), böylece `_tlv_get_addr` çağrısı ödenmez; diğer platformlarda opt-in `nightly` özelliği `thread_local!` yerine ham `#[thread_local]` kullanır.

Bu maddeler, "Rust'a port" ile "Rust'ta yeniden tasarım" arasındaki farkı gösterir: rimalloc C tasarımını korur, fakat sahiplik/aliasing modelini Rust kurallarına uydurmak için `&mut`'ı yasaklar ve provenance'ı açıkça yönetir. Bu, yimalloc için de geçerli bir kısıttır: `#[global_allocator]` arkasındaki tüm metadata paylaşılan referanslarla erişileceği için `UnsafeCell`/atomik disiplini zorunludur.

### 4.3 Feature flag'ler, kararlılık ve taşınabilirlik

`crates/rimalloc/Cargo.toml` şu feature'ları tanımlar: `stats` (MI_STAT benzeri), `secure` (encoded free list + double-free, ~%5 ek yük), `debug-fill` (0xD0/0xDF dolgu desenleri), `nightly` (ham `#[thread_local]`) ([rimalloc/Cargo.toml](https://github.com/moggedhedien/rimalloc/blob/main/crates/rimalloc/Cargo.toml)). Dikkat çeken bağımlılıklar `libc = "0.2"` ve `ctor`'dır; yani rimalloc **libc'siz değildir**. `fork()` davranışı `pthread_atfork` ile yönetilir ve çok thread'li yük altında test edilir ([rimalloc/readme](https://github.com/moggedhedien/rimalloc)). Bu, yimalloc'un "libc yok" kısıtıyla doğrudan çelişir; rimalloc yalnızca davranışsal referans olarak kullanılabilir.

Kararlılık/doğrulama tarafında rimalloc olağanüstü kapsamlıdır: Miri, loom ile çapraz-thread delayed-free protokolü (`LOOM_MAX_PREEMPTIONS=3`), Lean 4 ile `Bins`, `CommitMask`, `Spans`, `PageStart`, `FreeList` ispatları, Lean'den üretilen vektörlerle conformance testi, libFuzzer ile 200k koşu ve 4 saatlik soak ([rimalloc/readme](https://github.com/moggedhedien/rimalloc)). Bu, "saf Rust" iddiasının doğrulama ayağının ne kadar pahalı olduğunu gösterir; yimalloc'un bütçesi (wave bazlı, tek crate, Miri denemesi) bu düzeyin çok altındadır ve rapor bunu gizlememelidir.

### 4.4 Ölçülen iddialar

rimalloc README'si, C mimalloc v2.3.2'ye karşı instruction-parity stres testinde "user time" açısından ~%5 önde olduğunu bildirir: interleaved min-of-3 ile 23,0 s vs 24,3 s (`32 50 200`) ve 5,70 s vs 6,04 s (`32 50 50`) ([rimalloc/readme](https://github.com/moggedhedien/rimalloc)). Ayrıca Apple M3 Max (16 çekirdek, macOS 15, ölçüm sırasında bir arka plan çekirdeği meşgul) üzerinde, `mimalloc` crate'inin paketlediği C mimalloc v3.3.2 ve macOS sistem ayırıcısına karşı bir mikrobenchmark tablosu verir; tablodan bazı satırlar: pairs 0,132 s / 0,163 s / 0,321 s; mixed 0,337 s / 0,408 s / 0,779 s; larson 0,040 s / 0,071 s / 0,406 s; xmalloc 0,063 s / 0,117 s / 0,202 s (rimalloc / mimalloc / system) ([rimalloc/readme](https://github.com/moggedhedien/rimalloc)). Yazar, `larson`'ın "fiziksel tabana" yakın olduğunu ve cache-scratch/regex testlerinin ayırıcıya duyarsız olduğunu da ekler.

Bu sayılar dikkatle okunmalıdır: tek makine, tek işletim sistemi, yazarın kendi harness'ı, "en iyi 3 interleaved koşunun minimumu" ve arka planda meşgul bir çekirdek. Yine de iki açıdan değerlidir: (i) Rust portunun C mimalloc'a göre belirgin bir yavaşlama üretmediğini gösterir; (ii) "cross-thread free" ve "thread churn" gibi zor testlerde kazancın nereden geldiğini (thread-free word'de taşınan sayaç, daha az pointer-chase) açıklar ([rimalloc/readme](https://github.com/moggedhedien/rimalloc)).

### 4.5 yimalloc için çıkarımlar

- Rust'ta `&mut`'sız metadata ve provenance disiplini pazarlık konusu değildir; yimalloc'un `UnsafeCell`/atomik tabanlı page tablosu bu dersle tasarlanmalıdır.
- `dealloc`'ta `Layout` bulunması, rimalloc'un aksine yimalloc'a "sınıfı yeniden hesapla" avantajı verir; yine de çapraz-thread free'de page tabanını bulmak için ya hizalı page'lerden maskeyle türetme ya da sabit bir page registry gerekir.
- Lean/loom/fuzz düzeyinde doğrulama bu projenin bütçesinde yoktur; bunun yerine Miri, geniş property testleri ve `--all-features` derleme matrisi hedeflenmelidir. Bu sınırlama README'de açıkça yazılmalıdır.

## 5. SFBdragon/talc — Gömülü sistemler için genişletilebilir arena

### 5.1 Model: Talc, Source ve Claim

talc, `no_std` gömülü sistemler, OS kernel'leri ve WebAssembly için tasarlanmış bir ayırıcıdır; "hosted" sistemlerde jemalloc/mimalloc önerilir ([talc/readme](https://github.com/SFBdragon/talc)). Çekirdek yapı `Talc`'tir; kullanıcıya iki sarmalayıcı sunulur ([talc/README](https://github.com/SFBdragon/talc/blob/master/talc/README.md)):

- `TalcCell`: `!Sync`, `Cell` tabanlı, tek thread'li kullanım için `GlobalAlloc` ve `Allocator` implementasyonu; sıfır çalışma zamanı yükü.
- `TalcLock`: `lock_api::RawMutex` implementasyonu (ör. `spinning_top::Raw`) ile çok thread'li kullanım; `lock()` ile `Talc`'e erişilir.

Bellek kaynağı `Source` trait'i ile soyutlanır: `Manual` (OOM'da tahsis başarısız, kullanıcı heap yönetir), `Claim` (ilk OOM'da verilen dilimi sahiplenir), `GlobalAllocSource`/`AllocatorSource` (başka bir ayırıcıdan alıp iade eder), `WasmGrowAndClaim`/`WasmGrowAndExtend` (WASM `memory.grow`). Heap yönetimi `claim`, `extend`, `truncate`, `resize` ile yapılır ([talc/README](https://github.com/SFBdragon/talc/blob/master/talc/README.md)). Görev tanımındaki "Arena/Claim modeli" burada `Talc` heap'i + `Source`/`Claim` olarak karşılık bulur; ayrı bir `Arena` tipi yoktur.

### 5.2 Algoritma, OOM ve doğrulama

talc, "boundary tagging ve binning ile dlmalloc tarzı bağlı liste" ayırıcıdır; TLSF'ye benzer ama "rlsf kadar saf değildir". Worst-case allocation O(n)'dir, pratikte neredeyse sabit; deallocation ve in-place realloc O(1)'dir ([talc/README](https://github.com/SFBdragon/talc/blob/master/talc/README.md)). Bu, page tabanlı ayırıcılardan farklı bir ödünleşimdir: küçük ve öngörülebilir bellek alanlarında (ör. bir MCU'da 64 KiB) page altyapısı kurmadan çalışabilir, ama çok thread'li yüksek performans hedeflemez.

OOM davranışı `Source`'a bağlıdır; `Manual`'da tahsis `None` döner, `Claim`'de ilk başarısızlıkta önceden verilen dilim sahiplenilir ([talc/README](https://github.com/SFBdragon/talc/blob/master/talc/README.md)). Doğrulama tarafında Miri, fuzzing ve testler sayılır; Cargo'da `"counters"`, `"nightly"`, `"disable-grow-in-place"`, `"disable-realloc-in-place"` feature'ları ve internal `"error-scanning-std"` (yoğun değişmez denetimi, büyük performans maliyeti) bulunur ([talc/Cargo.toml](https://github.com/SFBdragon/talc/blob/master/talc/Cargo.toml)). v5.0.0 changelog'u crate'in stable-by-default olduğunu ve MSRV'nin 1.64'e çekildiğini doğrular ([talc/CHANGELOG](https://github.com/SFBdragon/talc/blob/master/talc/CHANGELOG.md)).

### 5.3 Neden `no_std`/gömülü için uygun?

- Hiçbir OS çağrısı yoktur; bellek kullanıcı tarafından `claim` ile verilir veya `WasmGrow*` ile büyütülür ([talc/README](https://github.com/SFBdragon/talc/blob/master/talc/README.md)).
- Sabit bir `[u8; N]` dizisi veya linker sembolü üzerinden heap kurulabilir; `min_first_heap_size::<DefaultBinning>()` ile minimum boyut hesaplanır ([talc/README](https://github.com/SFBdragon/talc/blob/master/talc/README.md)).
- `TalcCell` tek thread'de kilit maliyeti olmadan `GlobalAlloc` sağlar; `TalcLock` yalnızca çok thread gerektiğinde `lock_api` bağımlılığı getirir ([talc/README](https://github.com/SFBdragon/talc/blob/master/talc/README.md)).
- WASM'da binary boyutu önemlidir; changelog, `WasmGrowAndExtend`'in `WasmGrowAndClaim`'e göre 97 bayt daha büyük (%8–9) olduğunu, buna karşılık bellek verimliliğinin bazı patolojik durumlarda 10 kata kadar daha iyi olduğunu belgeler ([talc/CHANGELOG](https://github.com/SFBdragon/talc/blob/master/talc/CHANGELOG.md)).

### 5.4 yimalloc için çıkarımlar

talc, yimalloc'un "extendable arena" deneyi (E5) için şablon olabilir: tek global `Mutex<Arena>`, 176 KiB chunk, sınıf başına intrusive free list ve bump-pointer claim. Ancak talc'ın tasarım hedefi gecikme değil, bellek verimliliği ve taşınabilirliktir; yimalloc'un `#[global_allocator]` senaryosunda tek global kilit, çok thread'li yüklerde darboğaz olur. Bu nedenle E5 yalnızca "düşük thread sayısı + dalgalı tahsis" senaryosunda ve global allocator kurulmadan kütüphane olarak kullanıldığı durumda aday olmalıdır; çok thread'li varsayılan için uygun değildir.

## 6. microsoft/snmalloc — Mesaj geçiren slab ayırıcı

### 6.1 Mesaj geçişli uzak free

snmalloc'un ana fikri, free edilen belleğin *ilk ayırıcı thread'e* mesajla iade edilmesidir. README'nin ifadesiyle: aynı thread'in free ettiği bellek hiçbir senkronizasyon işlemi gerektirmez; farklı thread'in free ettiği bellek kilit almaz, "novel message passing scheme" ile asıl ayırıcıya döner ve orada geri dönüştürülür. Bu, "1000'lerce uzak deallocation'ın tek bir atomik işlemle" yapılmasını sağlar; ölçeklenme çekirdek sayısıyla iyi gider ([snmalloc/readme](https://github.com/microsoft/snmalloc)). Hızlı yol, Linux'ta Clang ile derlendiğinde malloc için "sadece iki branch"tir ([snmalloc/readme](https://github.com/microsoft/snmalloc)).

Mekanizma `AddressSpace.md`'de ayrıntılıdır ([AddressSpace.md](https://github.com/microsoft/snmalloc/blob/main/docs/AddressSpace.md)):

- Adres uzayı ~16 KiB'lik "chunk"lara bölünür (`MIN_CHUNK_BITS`) ve her chunk, `Pagemap` içinde bir `MetaEntry` ile eşlenir.
- `MetaEntry`, iki pointer boyutunda `meta` ve `remote_and_sizeclass` alanlarına paketlenmiş bir Sigma/Pi tipidir; CHERI'de provenance korunacak şekilde kodlanmıştır ([AddressSpace.md](https://github.com/microsoft/snmalloc/blob/main/docs/AddressSpace.md)).
- Frontend'e ait bir chunk'ta `remote_and_sizeclass`, `RemoteAllocator*` (sahibin mesaj kuyruğu) ve "tam sizeclass" değerini taşır; `meta` ise slab'ın `Metaslab` yapısına (free list) işaret eder ([AddressSpace.md](https://github.com/microsoft/snmalloc/blob/main/docs/AddressSpace.md)).
- Uzak free, hedef `RemoteAllocator`'ın mesaj kuyruğuna yazılır; sahibi thread bir sonraki allocation'ında kuyruğu boşaltır. Bu, "delegation" olarak adlandırılabilecek iş bölümünün somut halidir.

Güncel kodda mesaj kuyruğu somut olarak `RemoteMessage`, `SingletonRemoteMessage` ve `BatchedRemoteMessage` sınıflarıyla kurulur (`mem/remoteallocator.h`). `BatchedRemoteMessage`, free nesnelerin döngüsel listesini ("ring") ve ring uzunluğunu tek bir nesnede bit-paketleyerek taşır; ring'teki son nesnenin successor pointer'ı tam pointer yerine göreli yer değiştirme (relative displacement) olarak kodlanır, çünkü slab'lar tüm adres uzayından küçüktür ve bu, uzunluğu aynı yapıya sığdırmaya yetecek yer bırakır ([remoteallocator.h](https://github.com/microsoft/snmalloc/blob/main/src/snmalloc/mem/remoteallocator.h)). Görev tanımında geçen "`Alloc`/`Free` mesaj kuyrukları" adlandırması bu incelemede **doğrulanmadı**; doğrulanan sınıf adları yukarıdakilerdir ve `Alloc`/`Free` yalnızca `snmalloc::` config düzleminde (`snmalloc::Alloc = Allocator<Config>`) allocator tipi olarak geçer ([snmalloc.h](https://github.com/microsoft/snmalloc/blob/main/src/snmalloc/snmalloc.h)).

### 6.2 Adres uzayı yönetimi ve config şablonları

snmalloc'un backend'i bir "range" zinciridir: thread-local küçük buddy (MIN_CHUNK yenilemeli), thread-local büyük buddy (2 MiB granül), `CommitRange`, global kilit sağlayan `GlobalRange`, `StatsRange`, global büyük buddy (16 MiB yenilemeli, tüm adres uzayına kadar), `PagemapRegisterRange` ve son olarak `PalRange` ([AddressSpace.md](https://github.com/microsoft/snmalloc/blob/main/docs/AddressSpace.md)). Bu zincir, her katmanın yalnızca kendi sorumluluğunu üstlendiği kompozit bir tasarımdır; meta veri ile veri ayrımı (CHERI uyumu) bu zincirin her adımında korunur.

Config tarafında doğrulanan şablonlar: `StandardConfigClientMeta<ClientMetaDataProvider, SecondaryAllocator>`, `Pal = DefaultPal`, `FlatPagemap<MIN_CHUNK_BITS, PagemapEntry, Pal, false>`, `BasicPagemap`, `Authmap`, `Pipe<PalRange, PagemapRegisterRange<Pagemap>, PagemapRegisterRange<Authmap>>`, `BackendAllocator`, ve metadata koruması açıksa `MetaProtectedRangeLocalState` ([globalconfig.h](https://github.com/microsoft/snmalloc/blob/main/src/snmalloc/backend/globalconfig.h)). `snmalloc::Alloc = Allocator<Config>` ve `Config = StandardConfigClientMeta<NoClientMetaDataProvider>` varsayılanlardır ([snmalloc.h](https://github.com/microsoft/snmalloc/blob/main/src/snmalloc/snmalloc.h)). "Sampling" adlı bir şablon doğrulanamamıştır; bu raporda icat edilmemiştir.

### 6.3 Makale ve sertleştirme

snmalloc'un akademik referansı Liétar ve arkadaşlarının ISMM 2019 bildirisidir: "snmalloc: a message passing allocator", *Proceedings of the 2019 ACM SIGPLAN International Symposium on Memory Management*, s. 122–135, DOI 10.1145/3315573.3329980 ([DOI](https://doi.org/10.1145/3315573.3329980)). README, implementasyonun ilk makaleden bu yana önemli ölçüde evrildiğini, uzak thread'e iade mekanizmasının kaldığını ama meta veri düzeninin çoğunun değiştiğini açıkça söyler ([snmalloc/readme](https://github.com/microsoft/snmalloc)). Bu, makaledeki ayrıntıların güncel kod için birebir geçerli sayılmaması gerektiğinin dürüst bir ifadesidir.

Sertleştirme tarafında 0.6.0 sürümü öne çıkar: göreli adreslerin rastgeleleştirilmesi, meta verinin ayırıcıdan ayrılıp guard page ile korunması, bant içi meta verinin bozulma tespit eden kodlaması ve sınır denetleyen `memcpy`. Bu özelliklerin açık hâli `docs/security` altındadır; 72 çekirdekli Azure VM'de 20 tekrarla ölçülen ek yük "under 5%" olarak raporlanır ([snmalloc/security](https://github.com/microsoft/snmalloc/blob/main/docs/security/README.md)). Bu, mimalloc'un güvenli mod için verdiği ~%10'a göre daha düşük bir bedeldir; ancak korumalar farklı olduğu için doğrudan karşılaştırılabilir değildir.

### 6.4 yimalloc için çıkarımlar

- "Slab + uzak free kuyruğu" (E3) snmalloc'un özüdür ve saf Rust'ta uygulanabilir: 64 KiB hizalı slab, bitmap, slab başına atomik; uzak free'ler thread başına mesaj kuyruğuna itilir, sahibi allocation sırasında boşaltır.
- Ancak snmalloc'un gücü büyük ölçüde adres uzayı hiyerarşisinden (buddy allocator'lar, pagemap, CHERI uyumlu meta veri) gelir; yimalloc'un `System` tabanlı, sabit tablolu tasarımı bu hiyerarşiyi kuramaz. Bu nedenle E3'ün kazancı snmalloc'un ölçümleriyle değil, yimalloc'un kendi çapraz-thread testiyle doğrulanmalıdır.
- Mesaj kuyruğu tek atomikle toplu iade fikri, yimalloc'ta "remote free queue" olarak uyarlanabilir; kilit yerine atomik push/pop kullanılmalıdır.

## 7. google/tcmalloc — Thread cache'ten per-CPU'ya; glibc ile karşılaştırma

### 7.1 Üç katmanlı yapı

TCMalloc üç bileşene ayrılır: front-end (uygulamaya hızlı tahsis/serbest bırakma sağlayan cache), middle-end (front-end'i dolduran `CentralFreeList` + `TransferCache`), back-end (`PageHeap`) ([tcmalloc/design](https://google.github.io/tcmalloc/design.html)). Front-end iki modda çalışır: eski per-thread cache ve modern per-CPU cache. Per-CPU modu, Linux 4.18'de birleşen restartable sequences (`rseq`) desteği varsa varsayılandır; yoksa per-thread moda düşer ([tcmalloc/overview](https://google.github.io/tcmalloc/overview.html), [tcmalloc/design](https://google.github.io/tcmalloc/design.html)).

Küçük nesneler 60–80 boyut sınıfına eşlenir; örneğin 12 baytlık istek 16 baytlık sınıfa yuvarlanır. `kMaxSize` üstündeki nesneler front/middle cache'e girmez, doğrudan page heap'ten sayfa boyutuna yuvarlanarak alınır. Deallocation'da boyut derleyici tarafından biliniyorsa doğrudan, bilinmiyorsa pagemap'ten bulunur ([tcmalloc/design](https://google.github.io/tcmalloc/design.html)).

### 7.2 Per-CPU cache ve rseq mekaniği

Per-CPU modda tek büyük bir bellek bloğu CPU'lar arasında bölünür; her mantıksal CPU, boyut sınıfı başına bir header (`current`, `end`) ve işaretçi dizisi içeren bir "slab" alır. Varsayılan `Shift=18` ile CPU başına ~32K nesne cache'lenebilir; kapasite dinamiktir ve bir sınıf tükendiğinde diğer sınıflardan "çalınabilir" ([tcmalloc/rseq](https://google.github.io/tcmalloc/rseq.html), [tcmalloc/design](https://google.github.io/tcmalloc/design.html)). `MallocExtension::SetMaxPerCpuCacheSize` ve `ReleaseCpuMemory` ile sınırlama/temizleme yapılır ([tcmalloc/design](https://google.github.io/tcmalloc/design.html)).

`rseq` mekanizması, aynı CPU üzerinde atomik olmadan güncelleme yapmayı sağlar: dizi erişimi tek bir "commit" store'u ile biter; thread preempt edilir veya CPU değiştirirse kernel sequence'i abort edip baştan çalıştırır ([tcmalloc/rseq](https://google.github.io/tcmalloc/rseq.html), [kernel/rseq](https://docs.kernel.org/userspace-api/rseq.html)). TcmallocSlab'in yapısı `struct Slabs { std::atomic<int32_t> header[NumClasses]; void* mem[...] }` ve `Header { uint16_t current; uint16_t end; }` olarak verilir; `TcmallocSlab_Pop` ve `TcmallocSlab_Push` pseudo-code'u, underflow/overflow durumunda handler çağrıldığını gösterir ([tcmalloc/rseq](https://google.github.io/tcmalloc/rseq.html)). Slab işaretçisi TLS'te cache'lenir; geçerliliği `rseq::cpu_id_start` ile aynı 4 baytı paylaşarak bedava kontrol edilir. Çapraz-CPU işlemleri (kapasite büyütme/küçültme, boş cache boşaltma) `FenceCpu` ile hedef CPU'yu keser ve `stopped_[cpu]` bayrağıyla senkronize edilir ([tcmalloc/rseq](https://google.github.io/tcmalloc/rseq.html)).

Bu tasarımın bedeli açıktır: CPU başına tipik 256 KiB slab, çok sayıda mantıksal CPU'da çok MiB'lik bir taban RSS yaratır ([tcmalloc/design](https://google.github.io/tcmalloc/design.html)). Ayrıca `rseq` Linux'a özgüdür; yimalloc'un `libc` yasağı ve `std` tabanlı taşınabilirlik hedefi bu mekanizmayı doğrudan kullanamaz.

### 7.3 Middle-end: transfer cache, central free list, span

Middle-end'de her boyut sınıfı için bir `TransferCache` ve bir `CentralFreeList` vardır; ikisi de mutex ile korunur. Transfer cache, pointer dizisidir ve özellikle "bir CPU/thread'in ayırdığını başka bir CPU/thread'in serbest bıraktığı" durumda belleğin hızla akmasını sağlar. Transfer cache yetersizse veya doluysa central free list'e gidilir ([tcmalloc/design](https://google.github.io/tcmalloc/design.html)).

Central free list bellekı "span"larda yönetir: span, bir veya daha fazla TCMalloc page'inin bitişik aralığıdır. Küçük nesneler için span en fazla 2^16 nesne tutar; bu, nesneleri 2 baytlık indeksle referanslamayı mümkün kılar ve "unrolled linked list" ile cache miss'leri azaltır. Span'da boş kapasite varsa 4 nesne orada cache'lenir. Pagemap, nesne adresinden span'a ve boyut sınıfına gitmek için 2 veya 3 seviyeli radix tree kullanır ([tcmalloc/design](https://google.github.io/tcmalloc/design.html)).

### 7.4 Back-end: page heap, HPAA ve huge page farkındalığı

Legacy page heap, k < 256 için "k page'lik run" free listeleri, 256. giriş ise ≥256 page'lik run'lar için tek liste tutar; tahsis k. listeden başlar, bulunamazsa sonraki listelere ve en sonunda `mmap`'e gider. İade edilen aralık komşularıyla birleştirilir (coalescing) ([tcmalloc/design](https://google.github.io/tcmalloc/design.html)). **Adlandırma notu:** tasarım dokümanı bu katmana "PageHeap" der; fakat güncel kod ağacında `tcmalloc::PageHeap` adlı bir sınıf bu incelemede bulunamadı. Doğrulanan somut tipler `PageAllocatorInterface`, `PageAllocatorImpl` ve `HugePageAwareAllocator`'dır ([page_allocator.h](https://github.com/google/tcmalloc/blob/master/tcmalloc/page_allocator.h), [huge_page_aware_allocator.h](https://github.com/google/tcmalloc/blob/master/tcmalloc/huge_page_aware_allocator.h)). Bu nedenle raporda "PageHeap" yalnızca tasarım dokümanının kavramsal adı olarak kullanılır, sembol adı olarak değil.

Hugepage-aware allocator (HPAA) üç cache kullanır: `filler cache` (kısmen kullanılmış huge page'ler), `region cache` (huge page'den büyük ama sınırda olan tahsisleri bitişik bölgeye paketler) ve `hugepage cache` (en az bir huge page'lik tahsisler). Amaç TLB miss'lerini azaltmaktır; x86'da huge page 2 MiB'dir ([tcmalloc/design](https://google.github.io/tcmalloc/design.html)). TCMalloc page boyutları 4/8/32/256 KiB olabilir; küçük page daha az iç parçalanma, büyük page daha az back-end trafiği ve daha küçük pagemap demektir ([tcmalloc/design](https://google.github.io/tcmalloc/design.html)). Boyut sınıfı tablosunun güncel kaynağı `tcmalloc/size_classes.cc` dosyasıdır; sütunları `bytes`, `span_bytes`, `batch`, `class`, `objs`, `waste/fixed` olarak belgelenmiştir ve `batch` "cache'ler arası transferler için tercih edilen nesne sayısı"dır ([size_classes.cc](https://github.com/google/tcmalloc/blob/master/tcmalloc/size_classes.cc)). Görev tanımında geçen `tcmalloc::sizemap` adı **kısmen doğrulandı**: güncel kod ağacında `tcmalloc/sizemap.h` vardır ve `tcmalloc_internal::SizeMap` sınıfını tanımlar; sınıfın `GetSizeClass(Policy, size_t)` üyesi vardır ([sizemap.h](https://github.com/google/tcmalloc/blob/master/tcmalloc/sizemap.h)). Yani "sizemap" bir dosya/sınıf adıdır, `tcmalloc::sizemap` biçiminde bir sembol değildir.

Dikkat edilmesi gereken bir uyarı: TCMalloc OS'tan tipik olarak 1 GiB'lik bölgeler ister; sanal adres alanı (VSS) RSS'ten çok büyük olabilir, bu yüzden RSS'i VSS ile sınırlamak yanıltıcıdır. Ayrıca çalışan bir binary'ye sonradan yüklenmemelidir (JNI örneği), çünkü önceden sistem malloc'u ile ayrılmış pointer'lar TCMalloc tarafından serbest bırakılamaz ([tcmalloc/design](https://google.github.io/tcmalloc/design.html)).

### 7.5 glibc malloc ile somut mekanizma farkları

glibc'nin mevcut `malloc.c`'si tcache için 64 küçük + 12 büyük (4 MiB'a kadar) bin, bin başına varsayılan 16 chunk ve safe-linking (`PROTECT_PTR`, `next` pointer'ı `pos >> 12` ile XOR) tanımlar ([glibc/malloc.c](https://github.com/bminor/glibc/blob/master/malloc/malloc.c)). Tcache 2.26'da eklenmiştir ve NEWS, "kilit gerektirmeyen, küçük tahsislerin hızlı yolunu önemli ölçüde hızlandıran" bir per-thread cache olarak tanımlar ([glibc/NEWS](https://github.com/bminor/glibc/blob/master/NEWS), sürüm 2.26). Güncel NEWS ayrıca tcache'in büyük blokları da cache'leyebildiğini ve küçük boyutlarda "önemli ölçüde daha hızlı" olduğunu belirtir ([glibc/NEWS](https://github.com/bminor/glibc/blob/master/NEWS)).

Mekanizma karşılaştırması:

| Boyut | glibc | TCMalloc |
|---|---|---|
| Ön cache | Thread başına tcache (64+12 bin, 16 chunk/bin varsayılan) | Per-CPU slab (rseq varsa) veya per-thread cache |
| Ön cache ıskası | Arena kilidi; fastbin/smallbin/unsorted bin | Transfer cache (mutex) → central free list (mutex) |
| Orta katman | Arena + bin'ler; tcache'ten ayrı | Transfer cache + central free list + span |
| Adres→meta | Chunk header (bant içi), arena; pagemap yok | Pagemap (2/3 seviyeli radix), span |
| Büyük tahsis | `mmap` eşiği (varsayılan 128 KiB, dinamik) | `kMaxSize` üstü doğrudan PageHeap; sayfa boyutuna yuvarlama |
| OS'a iade | `M_TRIM_THRESHOLD` (128 KiB), `MADV_DONTNEED`/`MADV_FREE` | `PageHeap` iadesi, HPAA, huge page farkındalığı |
| Ölçekleme sınırı | `M_ARENA_MAX` / `M_ARENA_TEST` (64-bit'te varsayılan 8) | CPU sayısına göre per-CPU slab; `SetMaxPerCpuCacheSize` |
| Güvenlik | Safe-linking, `M_CHECK_ACTION` (varsayılan 3) | Hardenable değil; üretimde `MallocExtension` telemetrisi |

glibc tarafındaki sayılar `mallopt(3)`'ten doğrulanmıştır: `M_ARENA_TEST` 64-bit'te 8, `M_MMAP_THRESHOLD` 128 KiB (dinamik), `M_TRIM_THRESHOLD` 128 KiB, `M_TOP_PAD` 128 KiB, `M_MXFAST` 64-bit'te 128 bayt, `M_CHECK_ACTION` varsayılan 3 ([mallopt(3)](https://man7.org/linux/man-pages/man3/mallopt.3.html)). Güncel `malloc.c`'de tcache bölünmesi 64 küçük + 12 büyük bin (toplam 76), bin başına 16 chunk ve `PROTECT_PTR` ile safe-linking'dir ([glibc/malloc.c](https://github.com/bminor/glibc/blob/master/malloc/malloc.c)). Bu farkların pratik sonucu şudur: glibc tek thread'li küçük tahsislerde tcache sayesinde çok hızlıdır, fakat çapraz-thread free'de ve çok thread'li ölçeklemede arena kilidi ve tek listeli tcache yapısal olarak tcmalloc/mimalloc'un gerisinde kalır. TCMalloc'un per-CPU + transfer cache kombinasyonu, "free eden CPU ≠ ayıran CPU" durumunu birinci sınıf vatandaş yapar ([tcmalloc/design](https://google.github.io/tcmalloc/design.html)); glibc'de böyle bir transfer katmanı yoktur.

### 7.6 yimalloc için çıkarımlar

- Transfer cache (E2) tcmalloc'un en taşınabilir fikridir: sınıf başına merkezî liste + thread cache arasında 16'lık batch'ler; `libc` gerekmez.
- Per-CPU `rseq` cache'i, `libc` yasağı ve `std` taşınabilirliği nedeniyle yimalloc için uygun değildir; ancak "thread cache" (E2'nin ön katmanı) aynı faydanın büyük kısmını daha düşük maliyetle verir.
- TCMalloc'un span/pagemap yapısı, yimalloc'un `Layout` tabanlı sınıf keşfi sayesinde gereksizdir; yimalloc'ta adres→page meta için 64 KiB hizalı sayfalardan maskeleme yeterlidir.
- glibc karşılaştırması, yimalloc'un "System'e göre ne kazandığı" sorusunun çerçevesini verir: tek thread'li küçük tahsislerde glibc tcache zaten hızlıdır; yimalloc'un ölçülebilir kazancı çapraz-thread free, çok thread'li ölçekleme ve RSS kontrolünde aranmalıdır.

## 8. Karşılaştırmalı Teknik Matrisi

Aşağıdaki matris, incelenen ayırıcıların tekniklerini yimalloc'un kısıtları açısından değerlendirir. "Saf Rust uygulanabilirlik" sütunu, `libc`/C olmadan ve yalnızca `std` ile ne kadarının yapılabileceğini belirtir; "yimalloc uygulanabilirliği" ise proje sözleşmesindeki feature/deney yapısına eşlemeyi verir.

| # | Teknik | Sağladığı fayda | Maliyet / risk | Saf Rust (libc/C'siz) uygulanabilirlik | yimalloc uygulanabilirliği |
|---|---|---|---|---|---|
| 1 | Page-local sharded free list (mimalloc) | Locality, düşük parçalanma, boş page iadesi | Page başına metadata, retire politikası | Evet; sabit page tablosu + intrusive liste | Klasik tabanda page başına free list |
| 2 | Free list multi-sharding (thread-local + concurrent) | Uzak free'de tek CAS, çekişme dağılımı | İki liste ve delayed flag yönetimi | Evet; atomik + alt bit flag | E1 (128 shard) ve klasik page modeli |
| 3 | Segment/heap sharding | Thread'ler arası ayrışma, daha az kilit | Segment boyutu, abandonment karmaşıklığı | Kısmen; `System`'den 64 KiB page'ler | Klasik page provider + shard seçimi |
| 4 | Thread cache | Kilit/atomik olmadan hızlı alloc/free | Thread sayısıyla RSS artışı | Evet; `thread_local!` (global allocator'ı kullanmaz) | E2 ön katmanı; klasik hızlı yol |
| 5 | Per-CPU cache (rseq) | CPU-yerel, atomiksiz hızlı yol | Linux'a özgü, CPU başına slab, karmaşık | Hayır; `rseq`/`libc` gerekir | Uygun değil (dokümante edilecek) |
| 6 | Transfer cache | CPU/thread'ler arası hızlı bellek akışı | Sınıf başına mutex, batch yönetimi | Evet; `Mutex<Central>` + dizi | E2 |
| 7 | Central free list | Orta katman, span/ page doldurma | Kilitli orta yol | Evet; sınıf başına `Mutex` | Klasik + E2 |
| 8 | Slab + message passing (snmalloc) | Uzak free'de ölçeklenme, tek atomik | RemoteAllocator kuyruğu, slab meta | Evet; atomik LIFO kuyruk + bitmap | E3 |
| 9 | Extendable arena + claim (talc) | OS'suz, düşük thread'de verimli | Tek global kilit, coalescing yok | Evet; `Mutex<Arena>` + chunk | E5 (yalnızca düşük thread) |
| 10 | Bitmap free list / bit-scan | Yoğun, küçük page'lerde hızlı; az metadata | Bit taraması, atomik CAS | Evet; `AtomicU64` + `trailing_zeros` | E4 |
| 11 | Huge pages (explicit 1 GiB/2 MiB) | TLB miss azalması | `mmap`/`MAP_HUGETLB`, rezervasyon, fork COW | Hayır; `libc` gerekir | Uygun değil |
| 12 | Eager commit | Sayfa hatalarını azaltma | Commit artışı, RSS değil | Hayır; `mmap`/`mprotect` | Uygun değil |
| 13 | Purge / `MADV_DONTNEED`/`MADV_FREE` | RSS'in gerçekten düşmesi | Syscall maliyeti, THP kırılması | Hayır (doğrudan syscall asm! istisnası hariç) | Uygun değil; `System`'e bırakılır |
| 14 | Deferred/delayed free listeleri | Uzak free'de hızlı yol, heartbeat | Liste yönetimi, gecikmiş bellek | Evet; atomik LIFO | Klasik ve E1/E3 |
| 15 | NUMA pinning / farkındalık | Uzak düğüm erişimini azaltma | `mbind`/`set_mempolicy`, politika | Hayır; `libc` gerekir | Uygun değil |
| 16 | Alignment-aware sınıflar | Aşırı hizalı isteklerde doğruluk | Sınıf patlaması, stride büyümesi | Evet; `Layout.align` ile hesap | Klasik taban (hizalama kuralı) |
| 17 | Büyük nesne passthrough | Büyük isteklerde page israfını önleme | `System` çağrısı, header maliyeti | Evet; 8 bayt header + `System` | Klasik (≥1 MiB) |
| 18 | Double-free hardening | Bozulma tespiti | Yavaş yol, karmaşıklık | Evet; encoded free list / bitmap kontrolü | Debug'da bitmap kontrolü; release'de sınırlı |
| 19 | Safe-linking / pointer mangling | Pointer hijacking direnci | Ek XOR, anahtar yönetimi | Evet; XOR + page adresi | Opsiyonel, ölçülmeden kapalı |
| 20 | Metadata ayırma + guard page | Metadata bozulmasına karşı koruma | `mprotect`, ayrı eşleme | Hayır; `mprotect` gerekir | Uygun değil |

Matrisin özeti: 20 teknikten 13'ü saf Rust ile doğrudan uygulanabilir, 1'i kısmen (segment/heap sharding; `System`'den alınan hizalı page'lerle sınırlı biçimde), 6'sı ise OS sanal bellek API'si gerektirdiği için yimalloc kapsamı dışındadır. Bu, yimalloc'un performans potansiyelinin "thread cache + free list + page yönetimi" ekseninde olduğunu, buna karşılık huge page/purge/NUMA ekseninde mimalloc ve tcmalloc'a karşı yapısal olarak sınırlı olduğunu gösterir. Raporun geri kalanı bu gerçeği gizlemeden plan yapar.

## 9. Benchmark Metodolojisi

### 9.1 Metrikler

yimalloc'un ölçüm seti dört ekseni kapsamalıdır:

1. **Throughput:** saniyede tamamlanan alloc+dealloc çifti (ops/s). Criterion `Throughput::Elements` ile raporlanabilir ([criterion/advanced](https://bheisler.github.io/criterion.rs/book/user_guide/advanced_configuration.html)).
2. **Gecikme dağılımı:** işlem başına nanosaniye örneklerinden p50, p99, p999. Criterion tek tek işlem süresini ölçmez; bu nedenle ayrı bir "latency" bench'i, her işlemi `Instant::now()` ile ölçüp örnekleri `Vec<u32>`'de toplamalı ve yüzdelikleri kendisi hesaplamalıdır. Timer okuma maliyeti (onlarca ns) ölçülen işlemle aynı mertebede olacağı için bu bench yalnızca *göreli* karşılaştırma için geçerlidir; mutlak "gerçek gecikme" iddiası yapılmamalıdır.
3. **Bellek:** tepe RSS (`VmHWM`), anlık RSS (`VmRSS`) ve parçalanma göstergeleri. `/proc/pid/status` alanları `VmHWM` (peak RSS) ve `VmRSS`'i kB cinsinden verir; man page bu değerlerin "inaccurate" olabileceğini açıkça not eder ([proc_pid_status(5)](https://man7.org/linux/man-pages/man5/proc_pid_status.5.html)). Bu nedenle RSS hem `/proc` hem de `/usr/bin/time -v` (`%M`, KiB) ile çapraz kontrol edilmelidir ([time(1)](https://man7.org/linux/man-pages/man1/time.1.html)).
4. **Ölçekleme:** N thread'de ops/s'nin 1 thread'e oranı; ideal doğrusal ölçekleme `N×`'tir. Ölçekleme verimliliği `E(N) = (ops_N / ops_1) / N` olarak raporlanmalı; ayrıca p99'un thread sayısıyla nasıl değiştiği verilmelidir.

Parçalanma için iki tamamlayıcı gösterge önerilir: (i) `internal_waste = (class_size(request) - request) / request` ağırlıklı ortalaması; (ii) `rss_ratio = peak_rss / peak_live_bytes`. İkincisi, ayırıcının canlı veriye göre ne kadar fazla RSS tuttuğunu gösterir; `xmalloc` benzeri testlerde anlamsız olduğu için yalnızca "canlı küme sabit" senaryolarda raporlanmalıdır (mimalloc-bench README'sinin `xmalloc` uyarısıyla aynı gerekçe, [mimalloc-bench/readme](https://github.com/daanx/mimalloc-bench)).

### 9.2 İş yükü taksonomisi

| Eksen | Değerler | Neden gerekli |
|---|---|---|
| Boyut | 16–256 B, 1 KiB, 8 KiB, 64 KiB, ≥1 MiB | Sınıf yolu, page yolu ve passthrough'un ayrı ayrı sınanması |
| Ömür | Kısa (alloc→free hemen), uzun (canlı küme), karışık | Free list ve page retire davranışı |
| Thread | 1, 2, 4, 8 (mevcut çekirdekle sınırlı) | Ölçekleme ve kilit/atomik maliyeti |
| Çapraz-thread free | %0, %25, %50, üretici/tüketici | Uzak free yolu ve delayed free |
| Desen | Churn (aynı boyut), cache-scratch, mixed, realloc | Gerçek dünya çeşitliliği ve false sharing |
| Süre | Kısa patlama, uzun kararlı | Isınma, RSS dengesi, page retire |

Bu taksonomi, mimalloc-bench'in testlerini (cache-scratch, larson, xmalloc, mstress, rptest, alloc-test) ve yimalloc'un kendi bench dosyalarını (`alloc_churn`, `multithread`, `mixed`, `large`, `realloc`, `latency`, `rss`) kapsayacak şekilde tasarlanmıştır. Her hücrenin en az bir testle eşleşmesi gerekir; eşleşmeyen hücre "kapsanmadı" olarak raporlanır.

### 9.3 İstatistiksel adalet

Criterion 0.5'in varsayılanları: 3 s ısınma, 5 s ölçüm, 100 örnek, 100.000 bootstrap yeniden örnekleme, %1 gürültü eşiği ([criterion/lib.rs](https://github.com/bheisler/criterion.rs/blob/master/src/lib.rs)). Analiz akışı: Tukey yöntemiyle aykırı değer sınıflandırması (1,5×IQR ve 3×IQR çitleri; aykırılar *atılmaz*, uyarı verilir), örnek sayısına göre doğrusal regresyon eğimi, bootstrap güven aralıkları ve önceki çalışmayla bootstrap t-testi karşılaştırması ([criterion/analysis](https://bheisler.github.io/criterion.rs/book/analysis.html)). `--quick` modu vardır ve ölçüm süresini kısaltır ([criterion/CHANGELOG](https://github.com/bheisler/criterion.rs/blob/master/CHANGELOG.md)); ancak `--quick` yalnızca duman testi içindir, nihai sayılar için kullanılmamalıdır.

Adalet için uygulanacak kurallar:

1. **Aynı binary/harness:** yimalloc varyantları `benchmark_alloc/dealloc` ile, `System` ise aynı harness içinde `std::alloc::{alloc,dealloc}` ile ölçülür; çağrı biçimi (fonksiyon işaretçisi/direct call) tüm varyantlarda aynı olmalıdır. Aksi halde ölçülen fark ayırıcıdan değil çağrı konvansiyonundan gelir.
2. **Interleaved A/B:** aynı süreçte önce A sonra B ölçmek, zamanla sürüklenen frekans/termal etkileri karıştırır. Her tekrarda A ve B'yi dönüşümlü ölçmek (ABBA/ABAB) ve süreçleri ayrı ayrı başlatmak gerekir.
3. **CPU pinning:** `taskset -c` ile ölçüm çekirdeği sabitlenmeli; en az bir çekirdek sistem işleri için boş bırakılmalıdır ([taskset(1)](https://man7.org/linux/man-pages/man1/taskset.1.html)). Pinning, özellikle thread cache ve per-CPU davranışını etkiler; pinlemesiz ölçüm "gerçek" olabilir ama tekrarlanabilir değildir.
4. **THP ve frekans durumu belgelenmeli:** THP `always`/`madvise`/`never` modu RSS ve TLB davranışını değiştirir ([kernel/THP](https://docs.kernel.org/admin-guide/mm/transhuge.html)); CPU governor ve turbo durumu raporlanmalıdır. Ölçümler arasında sistem durumu değişirse sonuç geçersizdir.
5. **Isınma ve tekrar:** her varyant için en az 3 s ısınma (criterion varsayılanı), en az 3 bağımsız süreç tekrarı, her tekrarda en az 3 ölçüm; raporlanan değer medyan + IQR olmalıdır. Tek bir "en iyi" koşu seçilmemelidir.
6. **Aykırı değer politikası:** aykırılar atılmaz; hem aykırılı/tam veri hem de aykırısız medyan raporlanır ve fark büyükse bu bir uyarı olarak yazılır ([criterion/analysis](https://bheisler.github.io/criterion.rs/book/analysis.html)).
7. **Gürültü eşiği:** %1'in altındaki farklar "ölçülemedi" sayılır; karar eşikleri bunun çok üstünde (≥%5–10) tanımlanmalıdır ([criterion/lib.rs](https://github.com/bheisler/criterion.rs/blob/master/src/lib.rs)).
8. **Harness'ın kendi tahsisi:** benchmark döngüsü içinde `Vec` büyütmek, `format!` kullanmak veya sonuçları heap'te tutmak, ölçülen ayırıcıyı kirletir. Sonuçlar önceden ayrılmış sabit dizilerde tutulmalı; `black_box` kullanılmalıdır.

### 9.4 Ön-kayıtlı go/no-go ölçütleri

Her deney için karar, ölçümden *önce* tanımlanır ve `BENCHMARKS.md`'de aynen yayımlanır. Ortak şablon:

- **Birincil metrik:** deneyin hedeflediği tek metrik (ör. 8 thread cache-scratch ops/s).
- **Minimum etki:** birincil metrikte en az %10 iyileşme; karar, bootstrap güven aralığının *alt* sınırı eşiğin üstündeyse verilir.
- **Koruma (guardrail):** diğer metriklerde %5'ten fazla gerileme olmaması; RSS'te %10'dan fazla artış olmaması; p99'da %20'den fazla kötüleşme olmaması.
- **İstatistik:** criterion karşılaştırmasında anlamlı fark (varsayılan %5 anlamlılık, %1 gürültü eşiği) *ve* üç bağımsız süreç tekrarının en az ikisinde aynı işaret ([criterion/analysis](https://bheisler.github.io/criterion.rs/book/analysis.html)).
- **Doğruluk kapısı:** `cargo test --all-features`, Miri (mümkün olan modüller), `cargo clippy --all-targets --all-features -D warnings`; herhangi biri kırılırsa deney otomatik reddedilir.
- **Karar:** geçerse varsayılan feature; kalırsa feature kapalı ama kod ve veri korunur; başarısızsa kod silinir veya "reject" olarak belgelenir (dead code bırakılmaz).

Bu ön-kayıt disiplini, "ölçümden sonra hikâye uydurma" riskini ortadan kaldırır. Ayrıca her deney için *beklenen mekanizma* yazılmalıdır (ör. "transfer cache, tcache miss'lerinde kilitli merkezî listeye gidişi 16'lık batch'e indirir"); mekanizma ile ölçüm çelişirse bu ayrıca raporlanır.

### 9.5 Ölçüm protokolü (somut)

Aşağıdaki protokol, tek bir deney varyantı için uygulanır; `V` varyant kümesi, `W` iş yükü kümesidir:

```
for workload in W:
    for variant in V:                      # aynı binary, feature ile seçilir
        warmup(3 s)                        # criterion warm_up_time varsayılanı
        for process_repeat in 1..=3:
            taskset -c $PIN_CORE ./bench --variant $variant --workload $workload \
                --sample-size 100 --measurement-time 5
            kaydet(criterion_estimate, CI, p50, p99, VmHWM, VmRSS)
        raporla(median(process_repeat), IQR(process_repeat))
```

Kurallar:

- `PIN_CORE`, sistem işleri için ayrılmış çekirdek dışında tek bir çekirdektir; 8 thread'li testlerde pinning `0-7` aralığına yapılır ve `nproc` ile raporlanır ([taskset(1)](https://man7.org/linux/man-pages/man1/taskset.1.html)).
- Her süreç tekrarı yeni bir süreçtir; aynı süreçte A/B sıralaması dönüşümlüdür (ABBA) ve sıra numarası loglanır.
- `VmHWM`/`VmRSS` ölçümü benchmark bitiminde değil, *canlı kümenin tepeye ulaştığı* anda okunur; bunun için senaryo "tepe canlı küme → tümünü serbest bırak" biçiminde iki fazlıdır.
- Criterion çıktısındaki `change: ... [low high]` güven aralığı kaydedilir; karar, aralığın *tamamı* eşiğin doğru tarafındaysa verilir. Aralık eşiği kesiyorsa sonuç "belirsiz" sayılır ve tekrar artırılır.
- `--quick` yalnızca harness'ın çalıştığını doğrulamak için kullanılır; nihai tabloya girmez ([criterion/CLI](https://bheisler.github.io/criterion.rs/book/user_guide/command_line_options.html)).
- Ölçüm sırasında `perf stat` ile `cycles`, `instructions`, `cache-misses` ve `context-switches` toplanır; iki varyant arasındaki farkın "ayırıcı mı, yoksa ölçüm gürültüsü mü" olduğunu ayırt etmek için ikincil kanıt olarak kullanılır. Bu sayaçlar rapora tablo olarak eklenmezse bile ham artefakt olarak saklanır.

### 9.6 Geçerlilik tehditleri (threats to validity)

| Tehdit türü | Somut risk | Azaltma |
|---|---|---|
| Construct (kavram) | Ops/s, gerçek uygulama gecikmesini temsil etmeyebilir | Gecikme yüzdeleri + RSS + ölçekleme birlikte raporlanır |
| Internal (iç) | Criterion'ın ölçüm döngüsü harness tahsisi yapar | Sabit diziler, `black_box`, önceden ayrılmış sonuç tamponları |
| Internal | Sıralama etkisi (A hep önce) | ABBA dönüşümlü sıra, 3 süreç tekrarı |
| Internal | CPU frekansı/termal sürüklenme | Pinning + governor raporu + interleaved ölçüm |
| External (dış) | Tek makine, tek glibc sürümü | Ortam tablosu zorunlu; sayılar "bu ortamda" diye etiketlenir |
| External | THP `always` ise RSS/TLB sonuçları farklı | THP modu raporlanır; `madvise`/`never` ile en az bir çapraz kontrol |
| Conclusion (sonuç) | %1'lik farkı "kazanç" saymak | Minimum etki %10; CI tabanlı karar; "belirsiz" ayrı kategori |
| Conclusion | Çoklu karşılaştırma (7 varyant × 5 yük) | Birincil metrik önceden seçilir; diğerleri keşifsel olarak işaretlenir |

Bu tablo, §9.3'teki kuralların neden gerekli olduğunu ve hangi hatayı önlediğini açıkça eşler. Özellikle "çoklu karşılaştırma" satırı önemlidir: 35 hücrenin her birinde %5 anlamlılık kullanmak, yanlış pozitif üretir; bu nedenle karar yalnızca ön-kayıtlı birincil metrik üzerinden verilir.

### 9.7 Maliyet ve bütçe

Tam suite (7 varyant × 6 yük × 3 süreç × (3 s ısınma + 5 s ölçüm)) ≈ 7×6×3×8 s ≈ 1008 s ≈ 17 dk'dır; buna derleme ve RSS senaryoları eklenince 25–30 dk. `--quick` ile bu süre ~4 dk'ya iner. Wave 3'te tam suite bir kez, `--quick` her commit'te çalıştırılmalıdır. Bu bütçe, "her commit'te tam suite" yaklaşımının pratik olmadığını gösterir; bu yüzden hızlı geri bildirim için ayrı bir duman seti (tek thread 64 B + 8 thread cache-scratch) tanımlanmalıdır.

## 10. yimalloc için Önerilen Mimari

### 10.1 Klasik taban (varsayılan yol)

Klasik taban, ölçüm için referans ve "her koşulda doğru çalışan" yoldur:

1. **Boyut sınıfları:** sözleşmede `NUM_CLASSES = 88` ve 65.536 baytlık üst sınır sabittir; sınıf tablosu 16,32,48,…,1024 (16'şar artış, 64 sınıf) ve 1280,1536,1792,2048,2560,3072,3584,4096,5120,6144,7168,8192,10240,12288,14336,16384,20480,24576,28672,32768,40960,49152,57344,65536 (24 sınıf) olmak üzere toplam 88 sınıftır. Son uygulama `NUM_CLASSES = 88` kullanır ve tablo uzunluğunun `NUM_CLASSES`'a eşit olduğunu bir birim testte assert eder. `size_class(size)` 0 veya >65.536 için `None` döner; hizalama `default_align(idx)` ile sınıfa bağlıdır (≥512 bayt sınıflarda 512 hizalama).
2. **Page yapısı:** 64 KiB page = header + blok alanı. Her page, sınıf indeksini, veri ofsetini, blok sayısını ve bir bitmap/free-count tutar. Blok adresi `align_up(data_start, align) + k*stride`; `stride = align_up(max(class_size, align), align)`. `blocks_per_page == 0` olan patolojik hizalamalar (align > PAGE_SIZE/2) için `System`'den tam `align_up(size, align)` boyutunda özel blok alınır.
3. **Free list:** page içinde intrusive LIFO; serbest blokların ilk 8 baytı `next` pointer'ıdır (sınıf ≥16 ve align ≥8 olduğu için güvenli). Page dolduğunda/boşaldığında sayaçlar güncellenir; boşalan page "retire" kuyruğuna alınır ve belirli bir saykıl sonra iade edilir (mimalloc'un `MI_RETIRE_CYCLES` = 16 dersinin sadeleştirilmiş hâli, [page.c](https://github.com/microsoft/mimalloc/blob/master/src/page.c)).
4. **Thread cache:** sınıf başına en fazla 64 blok; miss'te merkezî free list'ten 16'lık batch alınır; taşmada 16'lık batch iade edilir. Thread çıkışında cache merkezî listeye boşaltılır (Drop guard; tahsis yapmadan).
5. **Merkezî free list:** sınıf başına `Mutex<Central>`; intrusive tek bağlı liste + uzunluk. Kilit zehirlenmesi `unwrap_or_else(PoisonError::into_inner)` ile tolere edilir.
6. **Page sağlayıcı:** Sayfalar `std::alloc::System.alloc(Layout::from_size_align(65536, 65536))` ile — yani `System`'in `GlobalAlloc` metoduyla — alınır; `std::alloc::alloc` serbest fonksiyonu kullanılmaz, çünkü o kayıtlı `#[global_allocator]`'a (yimalloc'un kendisine) gider ve özyineleme yaratır ([Rust/System](https://doc.rust-lang.org/std/alloc/struct.System.html), [Rust/GlobalAlloc](https://doc.rust-lang.org/std/alloc/trait.GlobalAlloc.html)). Böylece page tabanı `addr & !(65536-1)` ile maskelenebilir ve adres→page meta için ayrı bir radix pagemap gerekmez. Bu, yimalloc'un `libc`siz tasarımındaki en önemli sadeleştirmedir.
7. **Büyük nesne yolu:** `size > 65.536` veya page'e sığmayan hizalama → `System`'e doğrudan passthrough; dönen pointer'ın hemen önüne 8 baytlık istek boyutu header'ı yazılır (hizalama ≥16 olduğu için header hizalıdır). `dealloc`'ta header okunur, `System::dealloc` header layout'u ile çağrılır. Bu yol `heap_stats`'a ayrıca sayılır.
8. **Sayımlar:** `LIVE_BYTES`, `LIVE_ALLOCS`, `TOTAL_ALLOCS`, `TOTAL_DEALLOCS` atomikleri; her public giriş noktası kendi yolunda güncelleme yapar, çift sayım yapılmaz. Bu atomiklerin hot path'te ölçülebilir maliyeti olduğu bilinmeli ve `BENCHMARKS.md`'de ayrıca raporlanmalıdır (özellikle 8 thread'de cache-line çekişmesi).
9. **RSS:** `/proc/self/status` sabit `[u8; 8192]` tampona okunur; `VmRSS` ve `VmHWM` kB'den bayta çevrilir ([proc_pid_status(5)](https://man7.org/linux/man-pages/man5/proc_pid_status.5.html)). Bu okuma sıcak yola girmez.

Klasik tabanın Rust'a özgü avantajı: `dealloc(ptr, layout)` sayesinde sınıf `size_class(layout.size())` ile yeniden hesaplanabilir; C'de `free(ptr)` için gereken "boyut keşfi" (tcmalloc pagemap, glibc chunk header) yimalloc'ta büyük ölçüde gereksizdir ([Rust/GlobalAlloc](https://doc.rust-lang.org/std/alloc/trait.GlobalAlloc.html)). Ancak bu avantaj, aşırı hizalı isteklerde sınıfın `align`'a da bağlı olması nedeniyle dikkat ister: `size_class` yalnızca boyuta bakıyorsa, aynı boyutun farklı hizalamalarla farklı stride'lara düşmesi `dealloc`'ta yanlış page bulmaya yol açabilir. Çözüm: page header'ında `stride`/`align` saklamak ve `dealloc`'ta `layout.align()` ile doğrulamak; ya da hizalama > 16 olan istekleri ayrı bir "aligned" yoluna yönlendirmek. Bu, §11'de ölçülmesi gereken bir tasarım kararıdır.

### 10.2 Deney adayları (öncelik sırasıyla)

Adaylar, beklenen fayda/maliyet oranına göre sıralanmıştır. Her biri feature flag arkasındadır ve yalnızca ön-kayıtlı ölçütü geçerse varsayılan yapılır.

**Uygulama durumu:** E1 `x-freelist`, E3 `x-slab`, E4 `x-bitmap` ve E5 `x-arena` feature flag arkasında **uygulanmıştır**. E2 `x-transfer` **uygulanmamıştır**: `x-transfer` feature'ı klasik yola işaret eden belgelenmiş bir alias'tır ve kazanan kararından çıkarılmıştır.

**E1 — `x-freelist`: mimalloc tarzı çok shard'lı free list.**
*Hipotez:* Sınıf başına 128 kilitli shard ve thread id hash'i (`thread_id % 128`), tek merkezî kilitli listeye göre çapraz-thread free'de çekişmeyi azaltır; her thread kendi shard'ına free ettiği için uzak free "yerel" hale gelir.
*Tasarım:* Sınıf başına 128 `Mutex<FreeListHdr>` intrusive yığın; page meta sabit tablo (`MaxPages = 16384`, 64 KiB page → 1 GiB üst sınır); taşmada `System` + büyük nesne header'ı.
*Go/no-go:* 8 thread karışık churn'de ≥%10 ops/s artışı; 16–256 B tek thread'de ≥%5 gerileme olmaması; RSS ≤ +%5; p99 kötüleşmemesi. Geçmezse reject.

**E2 — `x-transfer`: tcmalloc tarzı transfer cache + thread cache.**
*Hipotez:* Thread cache miss'lerinde 16'lık batch transfer cache'ten alınır; merkezî kilit yalnızca batch sınırında görülür. Bu, tcache'in tek başına çözemediği "başka thread'in free ettiği bloklar" sorununu batch'lerle yumuşatır ([tcmalloc/design](https://google.github.io/tcmalloc/design.html)).
*Tasarım (uygulanmadı):* Thread başına `[FreeList; 88]` + `[u16; 88]` uzunluk (max 64); sınıf başına `Mutex<Central>`; refill 16, drain 16; 1 MiB span'lar; thread çıkışında Drop guard ile boşaltma.
*Go/no-go:* **uygulanmadı (alias), değerlendirme dışı** — `x-transfer` feature'ı klasik yola işaret eder, bu nedenle ölçüm ve kazanan seçimi kapsamına girmez.

**E3 — `x-slab`: snmalloc tarzı slab + uzak free kuyruğu.**
*Hipotez:* 64 KiB hizalı slab, 64 B'lik slotlar ve `[u64; 16]` bitmap; uzak free'ler thread başına atomik kuyruğa itilir, sahibi allocation'da boşaltır. Uzak free'de kilit yoktur; batch'li iade tek atomikle yapılır ([snmalloc/readme](https://github.com/microsoft/snmalloc)).
*Tasarım:* `Slab { free_map: [AtomicU64; 16], ... }`, 64 KiB hizalı `System` bloğu; remote queue intrusive; slab tablosu `addr >> 16` ile sabit dizi.
*Go/no-go:* Çapraz-thread ağırlıklı testte (≥%50 uzak free) ≥%10 ops/s; tek thread'de ≥%10 gerileme yok; RSS ≤ +%10; tüm doğruluk testleri geçer. Geçmezse reject.

**E4 — `x-bitmap`: per-thread bitmap shard (özgün aday).**
*Hipotez:* 16–256 B arası sınıflarda, thread başına tek 64 KiB page ve `[AtomicU64; 16]` bitmap ile `trailing_zeros` tabanlı O(1) alloc/free, free list pointer chase'ini ortadan kaldırır; tek thread'li churn'de L1/L2 locality artar.
*Tasarım:* Sınıf başına thread başına en fazla 8 shard; dolu shard'da klasik page'e düşer; page meta registry ile sınıf bulunur. Yalnızca `idx < 16` (≤256 B) ve align ≤256 için.
*Go/no-go:* 16/32/64/128/256 B tek thread churn'de ≥%10 ops/s; 8 thread'de ≥%5 gerileme yok; RSS ≤ +%5. Üç boyuttan ikisinde başarısızsa reject (dar kapsam nedeniyle).

**E5 — `x-arena`: talc tarzı extendable arena.**
*Hipotez:* Düşük thread sayısında, tek `Mutex<Arena>` ve 176 KiB chunk'larla bump-pointer + sınıf içi free list, page altyapısının sabit maliyetini ortadan kaldırır; özellikle kısa ömürlü, dalgalı tahsislerde ve global allocator kurulmadan kütüphane olarak kullanıldığı durumda avantajlıdır ([talc/README](https://github.com/SFBdragon/talc/blob/master/talc/README.md)).
*Tasarım:* 64 chunk sınırı; sınıf başına intrusive liste; coalescing yok (belgelenir); chunk tükenince yeni chunk.
*Go/no-go:* Yalnızca 1–2 thread'li dalgalı testte ≥%20 ops/s veya ≥%20 daha düşük RSS; 8 thread'de regression kabul edilemez (zaten varsayılan yapılmaz). Bu aday "varsayılan" değil, global allocator kurulmadan kütüphane/gömülü senaryosu için belgelenmiş alternatif olarak tutulur.

Sıralama gerekçesi: E1 ve E3, en yaygın çok thread'li yüklerde en büyük ve en iyi anlaşılmış kazancı vaat eder (E1 uygulanmış, E3 uygulanmış); E4 dar kapsamlı ve özgün olduğu için ölçümle doğrulanması en kritik olandır (uygulanmış); E5 ise hedef senaryosu dar olduğu için en düşük öncelikli (uygulanmış, global allocator kurulmadan kütüphane/gömülü alternatifi). E2 uygulanmadığı ve alias olduğu için sıralamaya ve kazanan kararına dahil değildir.

### 10.3 Karar kuralları ve feature politikası

- Deneyler çalışma zamanında birbirini dışlar; öncelik sırası `freelist > transfer > slab > arena` olarak belgelenir ve `route()` birim testiyle doğrulanır. Bu, aynı anda birden fazla feature açıkken bile derleme ve test geçmesini garanti eder.
- Varsayılan yalnızca *ölçülmüş kazanan* olur; kaybedenler koddan silinmezse bile `reject` olarak ve gerekçesiyle belgelenir; "ölçülmedi" durumu "kazandı" sayılmaz.
- Her deney için `cargo build --all-features`, `cargo test --all-features` ve `cargo clippy --all-targets --all-features -D warnings` zorunludur; Miri, atomik/unsafe yoğun modüllerde "attempt" edilir ve sonuç dürüstçe yazılır.
- Kütüphanede crate'in sahip olduğu bir `global` feature'ı **yoktur** ve varsayılan feature seti **boştur**; `#[global_allocator]` statik bildirimini tüketici kendi kodunda tanımlar (`static A: Yimalloc = Yimalloc;`). Bu, `--all-features` derlemesinde test binary'lerine istemeden global allocator kurulmasını (ve SIGSEGV'i) önler; global allocator kurulumu yalnızca örneklerde/testlerde açıkça yapılır.
- Sayımlar (`heap_stats`) tüm yollarda tutarlı olmalı; bir deney kendi sayımını yapıyorsa çift sayım testle yakalanmalıdır (aynı pointer için alloc+dealloc sonrası `LIVE_BYTES` sıfıra dönmelidir).

### 10.4 Bilinen riskler ve önlemler

1. **`std::sync::Mutex` ve re-entrancy:** Rust dokümanı, bazı platformlarda `Mutex`'in tahsis edebileceğini ve global allocator içinde kullanımının "highly problematic" olduğunu söyler ([Rust/GlobalAlloc](https://doc.rust-lang.org/std/alloc/trait.GlobalAlloc.html)). Linux'ta futex tabanlı `Mutex` pratikte tahsis etmez, ancak bu garanti değildir. Önlem: kilit yalnızca miss/refill yolunda kullanılır; hızlı yol kilitsizdir; global allocator kurulu bir `examples/global_smoke.rs` ile gerçek kullanım test edilir. Alternatif: `AtomicBool` spinlock (ön ölçümle karşılaştırılır).
2. **Global atomik sayımlar:** 8 thread'de tek cache-line üzerinde `fetch_add` ciddi darboğaz olabilir. Önlem: sayımı batch'lemek veya thread-local sayaç + periyodik toplama; ancak sözleşme "her giriş noktası günceller" dediği için önce mevcut haliyle ölçülmeli, regresyon varsa ayrı bir deney olarak iyileştirilmelidir.
3. **Thread çıkışında bellek sızıntısı:** Thread cache'in boşaltılmaması, kısa ömürlü thread'lerde kalıcı sızıntı gibi görünür. Önlem: `thread_local!` içinde Drop guard; guard'ın tahsis yapmaması; testte thread churn sonrası `LIVE_BYTES`'in sıfıra dönmesi.
4. **Aşırı hizalama:** `align > 4096` veya `align > PAGE_SIZE/2` durumlarında page içi stride patlar; önlem: `blocks_per_page == 0` ise özel `System` bloğu ve `dealloc`'ta aynı hesabın tekrarlanması.
5. **Miri ve atomikler:** Miri, gerçek atomik yarışlarını modellemede sınırlıdır; "Miri geçti" cümlesi eşzamanlılık doğruluğu kanıtı değildir. Bu, README'de açıkça yazılmalıdır.
6. **`System`'in kendi davranışı:** `System`, aşırı hizalı istekler için ek iş yapabilir ve `malloc` ile karıştırılamaz ([Rust/System](https://doc.rust-lang.org/std/alloc/struct.System.html)). Bu nedenle yimalloc'un `System` üzerinden aldığı page'lerin hizalaması garanti edilmeli; garanti edilemeyen platformlarda page tabanı maskesi yerine registry kullanılmalıdır.

## 11. Ölçülen Sonuçlar (yimalloc)

Bu bölümdeki tüm sayılar 27 Kasım 2026'daki gerçek bench koşularının `BENCH|` stdout satırlarından, hiçbir yuvarlama değiştirilmeden aktarılmıştır; ham satırlar ve ortam bilgisi `BENCHMARKS.md` ile aynı koşu artefaktlarındadır. Ölçüm yöntemi §9'da, go/no-go ölçütleri §10.2'de tanımlıdır. Ölçüm modu **fast**'tir (`YIMALLOC_BENCH_OPS=20000`); bu, yayın kalitesinde tam koşu değil, hızlı karşılaştırma turudur — dolayısıyla mutlak değerler değil, sıralamalar ve büyük farklar yorumlanmalıdır.

<!-- MEASURED-RESULTS:START -->

### 11.1 Ortam

| Alan | Değer |
|---|---|
| CPU modeli | AMD Ryzen 9 9950X (VM), 1 NUMA node |
| Fiziksel/logical çekirdek | 8 vCPU (VM) |
| RAM | 15,1 GiB |
| Kernel / dağıtım | Linux 7.0.0-43, Ubuntu 26.04.1 |
| rustc / cargo | 1.100.0 |
| Cache boyutları | ölçülmedi (neden: VM konuk sistemi cache boyutlarını açığa çıkarmıyor) |
| THP modu | ölçülmedi (neden: koşu betiği THP durumunu kaydetmedi) |
| CPU governor / turbo | ölçülmedi (neden: VM'de governor/turbo durumu okunmadı) |
| CPU pinning | Yok — `taskset` mevcut, kullanılmadı |
| Ölçüm modu | Dependency-free std harness, 3 median tur, `YIMALLOC_BENCH_OPS=20000` (fast mode) |
| Ölçüm komutu | `YIMALLOC_BENCH_OPS=20000 CARGO_TARGET_DIR=/root/yimalloc/target-w3 bash benches/run_all.sh --no-default-features`; varyantlar `--features x-*` |
| Criterion sürümü | Criterion kullanılmadı (dependency-free std harness) |

### 11.1.1 Ölçüm adaletinin düzeltilmesi (close-out)

**(a) Sorun.** İlk ölçüm turundaki yimalloc sayıları üç yapısal dezavantaj taşıyordu ve `System` baseline'ında bunların hiçbiri yoktu: (i) her alloc/dealloc çiftinde koşulsuz çalışan global istatistik muhasebesi; (ii) her çağrıda 88 sınıf üzerinde doğrusal tarama yapan `size_class`; (iii) `note_dealloc` içinde iki `compare_exchange_weak` CAS döngüsü artı bir `fetch_add`, yani serbest bırakma başına en az 3, çekişme altında sınırsız sayıda atomik RMW. Bu koşullarda ölçülen fark, yalnızca ayırıcı algoritmasının değil, ölçüm yolunun maliyetini de içeriyordu; dolayısıyla §11.2–§11.6'daki sayılar "düzeltme öncesi" olarak etiketlenmiştir.

**(b) Düzeltme 1 — `stats` feature.** Muhasebe derleme zamanında kapatılabilir hale getirildi ve **varsayılan olarak kapalı**. Kapalıyken `note_alloc`/`note_dealloc` `#[inline(always)]` boş gövdelere derlenir ve `heap_stats()` sıfır döndürür; `stats_enabled()` bir `pub const fn`'dir, böylece koşul derleme zamanında katlanır. Açıkken alloc 3 `fetch_add`, dealloc 2 `fetch_sub` + 1 `fetch_add` yapar; CAS döngüleri tamamen kaldırıldı, çünkü `GlobalAlloc` sözleşmesi her dealloc'un eşleşen bir alloc'a sahip olmasını garanti eder ve doğru bir programda `LIVE_BYTES`/`LIVE_ALLOCS` alt taşması imkânsızdır. RSS yardımcıları kapatılmadı: hot path'te değiller ve kapatmak çağıranları bozardı.

**(c) Düzeltme 2 — O(1) boyut sınıfı.** 88 elemanlı doğrusal tarama yerine, derleme zamanında `const fn` ile üretilen 4097 elemanlı `[u8; 4097]` tablosu kullanılır ve indeks `(size + 15) >> 4`'tür; her sınıf sınırı 16'nın katı olduğu için tablo tamdır (exact). 1..=65536 aralığının tamamı eski doğrusal algoritmaya karşı birim testte doğrulanır. Ayrıca hot path'te `size_class` çağrısı alloc başına 2'den 1'e indirildi, thread-local cache const-init `RefCell`'e alındı (çağrı başına tek TLS erişimi) ve tcache refill 16 TLS turundan 1'e toplandı.

**(d) Düzeltme sırasında bulunan iki gerçek hata.** (i) `realloc` yeni bloğu ESKİ layout ile route ediyordu; bu, bloğun sonradan yanlış yoldan serbest bırakılmasına ve UB'ye yol açıyordu. (ii) `classical::geometry`, 48/80/144 gibi 2'nin kuvveti olmayan sınıf hizalamalarında bitmask yuvarlaması kullanıyordu. İkisi de düzeltildi. Sayfa geri kazanımı (`collect()`) **uygulanmadı**: herhangi bir anda yabancı bir thread'den free gelebileceğini ucuz ve kanıtlanabilir biçimde garanti edecek bir mekanizma olmadan yayınlamak use-after-free riski taşır; sağlamlık özellikten önce gelir.

### 11.2 Tek thread sonuçları — **fast mode (20.000 ops)**

> **pre-remediation (stats always-on, linear size_class):** bu alt bölümdeki sayılar düzeltme öncesi tura aittir; düzeltme sonrası (stats kapalı, O(1) `size_class`, TLS tek erişim) sayılar §11.7'de verilecektir. İki turun sayıları karıştırılmamalıdır.

Birim: ns/op (düşük iyi); tek thread `alloc_churn`, `YIMALLOC_BENCH_OPS=20000`, 3 turun medyanı. **Bu alt bölümdeki tüm sayılar fast-mode'dur**; yayın kalitesi koşusu (200.000 ops, `--full`) §11.6'dadır ve iki mod karıştırılmamalıdır. Tablodaki ondalık ayırıcı, `BENCH|` çıktısıyla birebir aynı kalsın diye noktadır; Mops/s karşılıkları `metrics` kutusunda aynı satırların `mops` alanındadır.

| Varyant | 16 B | 32 B | 64 B | 128 B | 256 B | 512 B | 1 KiB |
|---|---|---|---|---|---|---|---|
| Klasik (`yimalloc`) | 33.169 | 32.349 | 32.074 | 31.446 | 32.120 | 47.748 | 49.491 |
| `System` (referans) | 3.627 | 7.611 | 5.602 | 5.721 | 6.110 | 6.320 | 6.766 |
| `x-freelist` | 63.401 | 37.835 | 36.583 | 36.211 | 35.043 | 49.573 | 53.042 |
| `x-transfer` (alias) | 44.705 | 34.097 | 32.786 | 33.312 | 33.547 | 45.797 | 44.784 |
| `x-slab` | 49.652 | 32.558 | 31.990 | 34.344 | 38.699 | 48.181 | 47.448 |
| `x-arena` | 58.058 | 32.472 | 34.271 | 33.995 | 33.961 | 47.262 | 46.399 |
| `x-bitmap` | 52.783 | 35.323 | 34.412 | 33.411 | 32.730 | 48.242 | 48.778 |

`System` satırı, her varyant koşusunun yanında basılan System ölçümüdür; `metrics` notuna göre System sayıları süreçten sürece değişebilir. Hiçbir varyant 16 B'de klasik 33.169 ns/op değerine yaklaşmaz; 32–256 B aralığında birkaç varyant klasik ile aynı bantta kalır (ör. 64 B: `x-slab` 31.990, klasik 32.074), fakat bu fark ön-kayıtlı %10 eşiğinin çok altındadır ve gürültü düzeyindedir.

**Gecikme (latency, tek thread).** Aşağıdaki değerler gerçek `BENCH|` latency satırlarından birebirdir; bu raporun önceki taslağındaki hatalı gecikme değerleri (klasik için 30/40 ns) kaldırılmış ve yerine ölçülen değerler konmuştur. Örneklem sayısı 20.000'dir.

| Varyant / boyut | p50 | p99 | p99.9 / p99.99 *(önceki `p as usize` kesmesi nedeniyle p99 olarak etiketlenmişti)* | max |
|---|---|---|---|---|
| Klasik 64 B | 50 ns | 70 ns | 140 ns, 15.520 ns | 62.271 ns |
| `System` 64 B | 20 ns | 30 ns | 120 ns, 220 ns | 220 ns |
| Klasik 1024 B | 60 ns | 80 ns | 150 ns, 17.931 ns | 21.520 ns |
| `System` 1024 B | 20 ns | 30 ns | 130 ns, 550 ns | 169.842 ns |

Kuyruk değerleri (15.520 ns, 17.931 ns, 169.842 ns gibi) VM zamanlayıcısı/kesme aykırılıklarıdır; **düzenlenmeden** raporlanmıştır ve ortalamayı temsil etmez. Bu nedenle gecikme yorumu p50/p99 üzerinden yapılmalı, max değerleri tek başına karar gerekçesi yapılmamalıdır.

**Büyük nesneler (large, 64 KiB–8 MiB).**

| Boyut | Klasik (ns/op) | `System` (ns/op) |
|---|---|---|
| 64 KiB | 37.154 | 9.726 |
| 256 KiB | 37.372 | 11.426 |
| 1 MiB | 37.198 | 10.852 |
| 8 MiB | 38.006 | 11.282 |

Klasik 37.15–38.01 ns/op bandında düz kalırken `System` 9.73–11.43 ns/op bandındadır; large suite'te `System` belirgin biçimde öndedir. Bunun nedeni büyük olasılıkla yimalloc'un ≥1 MiB isteklerde de istatistik güncellemesi ve 8 baytlık header yazması, ardından `System`'e yönlendirmesidir; bu bir **hipotezdir**, ayrı ölçümle doğrulanmalıdır.

**Karışık (mixed) iş yükü.**

| Mod | Klasik ns/op | Klasik peak RSS delta (bayt) | `System` ns/op | `System` peak RSS delta (bayt) |
|---|---|---|---|---|
| short | 85.018 | 1323008 | 23.542 | 20480 |
| long | 277.156 | 6852608 | 159.891 | 5230592 |
| mixed | 105.258 | 2613248 | 70.258 | 1466368 |

Klasik RSS deltaları sırasıyla 1.32 MB, 6.85 MB ve 2.61 MB'dir; `System` deltaları bayt cinsinden tabloda verilmiştir. Kısa ömürlü modda klasik 85.018 ns/op ile `System`'in 23.542 ns/op değerinin çok gerisindedir; uzun ömürlü modda fark 277.156'ya karşı 159.891'e daralır, çünkü maliyetin büyük kısmı ayırıcı değil, canlı kümenin kendisidir.

**realloc (grow_shrink).** Klasik 2104.225 ns/op; `System` 253.974 ns/op. Klasik'in realloc yolu belirgin biçimde pahalıdır; bu, büyük nesne header'ı, kopyalama ve muhasebe yolunun bir sonucu olabilir (**hipotez**).

**RSS ve parçalanma (klasik).**

| Faz | Canlı (bayt) | RSS (bayt) | Oran | Peak RSS (bayt) |
|---|---|---|---|---|
| allocate | 41127168 | 58331136 | 1.418 | 58331136 |
| free_every_other | 20478464 | 58171392 | 2.841 | 58433536 |
| refill_holes | 41037952 | 58626048 | 1.429 | 58626048 |
| free_all | 0 | 58630144 | NaN | 58630144 |
| small_live_churn | 2097152 | 61251584 | 29.207 | 61251584 |
| small_churn_done | 0 | 61251584 | NaN | 61251584 |

41.1 MB canlıya 58.3 MB RSS (oran 1.418); `free_every_other` sonrası oran 2.841'e çıkar; `free_all` fazında canlı 0 olsa da RSS 58.63 MB olarak korunur. Bunun yapısal nedeni, `libc` yasağı nedeniyle yimalloc'un page'leri OS'a geri verememesi (`madvise`/`purge` yok) ve retire edilmiş page'lerin süreç içinde tutulmasıdır; `small_live_churn` fazındaki 2 MiB canlıya 61.25 MB RSS (oran 29.207) bu etkiyi en uçta gösterir. Bu, klasik tabanın en zayıf olduğu eksendir ve mimari sınır olarak kabul edilmelidir.

**Çapraz-route RSS (allocate fazı, `suite=rss`, bayt).** RSS suite her deney için koşuldu; aşağıdaki değerler `phase=allocate` satırlarıdır (klasik satırı ayrı bir RSS koşusundan gelir; §11.2'deki 58.331.136 ile ~4 KB fark koşular arası değişkenliktir).

| Route | live_bytes | rss_bytes | fragmentation_ratio | free_all sonrası RSS |
|---|---|---|---|---|
| classical | 41.127.168 | 58.327.040 | 1.418 | 58.626.048 |
| x-freelist | 41.127.168 | 51.998.720 | 1.264 | 52.666.368 |
| x-slab | 41.127.168 | 49.242.112 | 1.197 | 49.983.488 |
| x-arena | 41.127.168 | 47.800.320 | 1.162 | 59.215.872 |
| x-bitmap | 41.127.168 | 120.127.488 | 2.921 | 120.131.584 |

`x-freelist`, `x-slab` ve `x-arena`, allocate fazında klasik'e göre RSS'i sırasıyla **%10,9 / %15,6 / %18,1** azaltır; bu, sınıf başına tam 64 KiB page ve header+slot zinciri yerine daha sıkı yerleşimle açıklanabilir (**hipotez**). Ancak `x-arena`'nın avantajı `refill_holes` sonrası kaybolur (59,2 MB, klasik'ten kötü), yani sağlam bir parçalanma kazancı değildir; `x-bitmap` ise 1 MiB page + 4096-bit map geometrisi nedeniyle RSS'i ~2× kötüleştirir ve RSS'e duyarlı iş yüklerinde önerilmemelidir. Hiçbir route ön-kayıtlı E5 `RSS ≥ −%20` eşiğini geçmez (en iyi −%18,1); bu nedenle RSS ekseni hiçbir kararı değiştirmez ve §11.4'teki kararlar aynen geçerlidir.

### 11.3 Çok thread sonuçları

> **pre-remediation (stats always-on, linear size_class):** buradaki sayılar düzeltme öncesi tura aittir; düzeltme sonrası sayılar §11.7'de verilecektir. İki tur karıştırılmamalıdır.

Birim: ops/s (yüksek iyi). Ölçülen senaryolar `scratch` (cache-scratch benzeri; her thread kendi nesnesini serbest bırakıp yenisini alır) ve klasik için ek olarak `cross_thread_free`'tir. `x-freelist`, `x-transfer`, `x-slab`, `x-arena` ve `x-bitmap` için **çok-thread varyant ölçümü yoktur** (full-mode scratch koşuları x-bitmap ve x-freelist'te 300 s'de timeout verdi, yalnızca `threads=1` satırı oluştu); `metrics` içindeki `suite=multithread` blokları yalnızca `classical` ve `system` varyantlarını içerir. Buna karşılık **RSS ölçümü her varyant için yapıldı**; sonuçlar §11.2'deki çapraz-route RSS tablosundadır.

| Senaryo / varyant | 1 thread | 2 thread | 4 thread | 8 thread | E(8) (türetilmiş) |
|---|---|---|---|---|---|
| Klasik — scratch | 28990887.236 | 18279602.876 | 14200653.168 | 13480152.728 | ≈0.058 (%5,8) |
| `System` — scratch | 37205147.030 | 77136436.792 | 140919628.365 | 264560744.530 | ≈0.889 (%88,9) |
| Klasik — cross_thread_free | 10482300.987 | 10669605.343 | 7305690.340 | 6203934.995 | ≈0.074 (%7,4) |
| `x-freelist`, `x-transfer`, `x-slab`, `x-arena`, `x-bitmap` — scratch | ölçülmedi (neden: çok-thread varyant ölçümü yok; x-bitmap ve x-freelist full-mode koşuları 300 s'de timeout, yalnızca threads=1) | ölçülmedi (aynı neden) | ölçülmedi (aynı neden) | ölçülmedi (aynı neden) | ölçülmedi (veri yok) |

E(8), `(ops_8 / ops_1) / 8` olarak tanımlıdır ve tabloda açıkça "türetilmiş" olarak işaretlenmiştir; ölçülen değerler değildir. Klasik scratch 1 thread'de 28.99M ops/s iken 8 thread'de 13.48M ops/s'ye **düşer**: ölçekleme verimliliği ≈%5,8'dir, yani **negatif ölçeklenir** ve 8 çekirdek kullanıldığında toplam iş 1 thread'in yalnızca 0,465 katıdır. `System` aynı koşuda 37.21M'den 264.56M'ye çıkarak ≈7,1× hızlanır (E(8) ≈%88,9). Klasik'in `cross_thread_free` senaryosu da 10.48M'den 6.20M'ye geriler (E(8) ≈%7,4). Bu tablo, klasik tabanın çok thread'li ölçeklemede yapısal bir darboğazı olduğunu gösterir; nedenine dair hipotez §11.5'te verilmiştir.

### 11.4 Kararlar

> **pre-remediation (stats always-on, linear size_class):** bu tablodaki ölçüm sütunları düzeltme öncesi tura aittir; kararların geçerliliği düzeltme sonrası §11.7 sayılarıyla yeniden kontrol edilmelidir. Kararın kendisi (hiçbiri varsayılan değil) düzeltme öncesi verilerle verilmiştir ve yeni veriler gelene kadar korunur.

Kararlar, §10.2'de ön-kayıtlı ölçütlere göre ve yalnızca yukarıdaki gerçek sayılarla verilmiştir. Hiçbir deney tek-thread küçük churn'de klasik tabanı geçmedi; bu nedenle **varsayılan feature seti boş bırakıldı** (`--no-default-features`) ve hiçbir deney varsayılan yapılmadı.

| Deney | Ön-kayıtlı ölçüt | Ölçüm | Karar |
|---|---|---|---|
| E1 `x-freelist` | 8T karışık ≥%10; 1T ≥−%5; RSS ≤+%5 | Fast (20k): 16 B 63.401, 32 B 37.835, 64 B 36.583, 128 B 36.211, 256 B 35.043; klasik 33.169 / 32.349 / 32.074 / 31.446 / 32.120 ns/op — tümü klasikten yavaş. Full (200k): 16 B 56.288, 64 B 32.130, 1 KiB 49.096 vs klasik 34.102 / 34.625 / 49.838; 64 B'de **+%7,2** hızlı (eşik %10, kıl payı kaçtı), 16 B'de hâlâ +%65 yavaş. 8T ölçümü yok (full scratch 300 s'de timeout, yalnızca threads=1: 17.103.999) | **Reddedildi** — 16 B'de 1T ≥−%5 koruması ihlal; hedef iş yükünde %10 eşiği aşılmadı; çok-thread eğrisi yok; varsayılan yapılmadı |
| E2 `x-transfer` | 8T cache-scratch ≥%15; üretici/tüketici ≥%20 | Uygulanmadı (klasik yola alias). `--features x-transfer` ölçümü alias yoluna aittir: fast 16 B 44.705, 64 B 32.786, 1 KiB 44.784; full 16 B 51.308, 64 B 34.760, 1 KiB 51.534 ns/op | **Değerlendirme dışı (alias)** — uygulanmadı; ölçüm alias ölçümüdür; varsayılan değil |
| E3 `x-slab` | ≥%50 uzak free'de ≥%10; 1T ≥−%10 | Fast: 16 B 49.652, 32 B 32.558, 64 B 31.990, 128 B 34.344, 256 B 38.699, 512 B 48.181, 1 KiB 47.448; klasik 33.169 … 49.491. Full: 16 B 56.645, 64 B 36.523, 1 KiB 45.314 vs klasik 34.102 / 34.625 / 49.838; 1 KiB'de **+%9,1** hızlı (eşik %10, kıl payı kaçtı), 16 B'de +%66 yavaş. Uzak-free/8T ölçümü yok | **Reddedildi** — 16 B'de 1T ≥−%10 ihlal; %10 eşiği aşılmadı; çok-thread kanıtı yok |
| E4 `x-bitmap` | 16–256 B'de ≥%10; 8T ≥−%5 | Fast: 16 B 52.783, 32 B 35.323, 64 B 34.412, 128 B 33.411, 256 B 32.730; klasik 33.169 / 32.349 / 32.074 / 31.446 / 32.120. Full: 16 B 51.243, 64 B 34.207, 1 KiB 50.078 vs klasik 34.102 / 34.625 / 49.838 — 16 B'de en iyi deney ama klasikten **+%50 yavaş**; hiçbir boyutta ≥%10 kazanç yok. Full scratch 300 s'de timeout (yalnızca threads=1: 18.316.457) | **Reddedildi** — birincil ölçüt sağlanmadı; çok-thread eğrisi yok |
| E5 `x-arena` | 1–2T dalgalı ≥%20 veya RSS ≥−%20 | Fast: 16 B 58.058, 32 B 32.472, 64 B 34.271, 128 B 33.995, 256 B 33.961, 512 B 47.262, 1 KiB 46.399 ns/op. Full: 16 B 63.297, 64 B 33.376, 1 KiB 48.237 vs klasik 34.102 / 34.625 / 49.838. Dalgalı 1–2T ve RSS senaryosu ölçülmedi | **Reddedildi** — hedef senaryo (1–2T dalgalı/RSS) kanıtı yok; 16 B'de gerileme |

**Çok-thread deney durumu:** E1 ve E3'ün çok-thread hipotezleri için W3 tarafından `## variant=... suite=multithread` blokları metrics'e eklenmektedir; ancak bu bloklar bu raporun yazıldığı andaki `metrics` içeriğinde **yoktur** (yalnızca `classical` ve `system` multithread blokları vardır; ayrıca x-bitmap ve x-freelist full-mode scratch koşuları 300 s'de timeout verip yalnızca `threads=1` üretti). Bu nedenle E1/E3 için "çok-thread varyant ölçümü yok" kaydı düşülmüştür. **RSS farklıdır:** `suite=rss` her varyant için koşuldu ve sonuçlar §11.2'deki çapraz-route RSS tablosundadır; hiçbir route E5'in `RSS ≥ −%20` eşiğini geçmediği için RSS ekseni kararları değiştirmez. Yeni çok-thread blokları geldiğinde karar yalnızca o verilerle yeniden verilmelidir; bu rapor sayı uydurmaz.

### 11.5 Dürüstlük notu: ölçüm yolu ve istatistik muhasebesi

Aşağıdaki yorum bir **hipotez** olarak okunmalıdır; ayrı bir ablasyon koşusuyla doğrulanmamıştır.

yimalloc'un ölçülen sayıları, public bench yolunda **her alloc/dealloc çifti için dört adet `Relaxed` atomik read-modify-write** içeren global istatistik muhasebesini kapsar (`LIVE_BYTES`, `LIVE_ALLOCS`, `TOTAL_ALLOCS`, `TOTAL_DEALLOCS`). `System` baseline'ı bu muhasebeyi **kapsamaz**. Bu nedenle 16 B'de klasik 33.169 ns/op ile `System` 3.627 ns/op arasındaki farkın önemli bir kısmı ayırıcı algoritmasından değil, sayaç maliyetinden kaynaklanıyor olabilir. Aynı açıklama, klasik'in 1→8 thread'de 28.99M ops/s'den 13.48M ops/s'ye düşmesiyle de tutarlıdır: tek bir paylaşılan cache-line üzerindeki dört atomik RMW, çekirdek sayısı arttıkça çekişmeyi artırır ve negatif ölçeklenmeye yol açar. Bu, ölçülen olguyu açıklayan en basit hipotezdir; başka etkenler (page allocator, thread cache yokluğu, shard'ların paylaşılması) de katkıda bulunabilir.

Bu nedenle en yüksek öncelikli takip işi, sayaçları **derleme zamanında tamamen kaldıran** bir `stats` feature'ı eklemek ve aynı suite'i `--no-default-features` (sayımsız) ile tekrar koşmaktır. Sayımsız koşu, hem klasik tabanın gerçek ayırıcı maliyetini hem de çok-thread ölçeklenmesinin ne kadarının sayaç çekişmesinden geldiğini ayırt eder. Bu yapılmadan "yimalloc `System`'den X kat yavaştır" biçimindeki hiçbir cümle kurulmamalıdır.

**Miri sonucu (W3, son deneme).** `cargo +nightly miri test --lib` izolasyon açıkken **FAIL** verdi (exit 1): tek hata, `stats::tests::real_status_smoke` içinden `std::fs::File::open("/proc/self/status")` çağrısının izolasyon altında desteklenmemesidir (`error: unsupported operation: open not available when isolation is enabled`); 13 lib testinden 12'si geçti ve **hiçbir allocator UB'si bildirilmedi**. `MIRIFLAGS="-Zmiri-disable-isolation"` ile 13/13 lib testi 144,08 s'de **PASS** etti, ancak süreç Miri'nin leak denetiminde 74 kasıtlı C-heap sızıntısı raporuyla (ör. `classical::carve_page`, 65536 bayt / 65536 hizalı) exit 1 verdi. Bu sızıntı **bilinçli tasarımdır**: sayfalar/slab'lar çapraz-thread free'lerin geçerliliği için `System`'e iade edilmez (bkz. §11.2 RSS tablosu; `free_all` sonrası RSS korunur). Miri her iki koşuda da **hiçbir sınır, hizalama veya provenance hatası bildirmedi**; yani "UB yok, sızıntı bilinçli tasarım" ifadesi doğrudur ve `-Zmiri-ignore-leaks` bu davranışın beklenen karşılığıdır.

### 11.6 Yayın kalitesi koşu (200.000 ops, --full)

Komut: `YIMALLOC_BENCH_OPS=200000 bash benches/run_all.sh --no-default-features --full`. Bu alt bölüm **publication-grade (200.000 ops)** moda aittir ve §11.2–§11.3'teki fast-mode (20.000 ops) sayılarıyla karıştırılmamalıdır. Değerler 3 turun medyanıdır ve `BENCH|` satırlarından birebir alınmıştır.

| Varyant | 16 B | 64 B | 1 KiB |
|---|---|---|---|
| Klasik (`yimalloc`) | 34.102 | 34.625 | 49.838 |
| `System` (referans) | 3.655 | 6.552 | 6.445 |
| `x-freelist` | 56.288 | 32.130 | 49.096 |
| `x-transfer` (alias) | 51.308 | 34.760 | 51.534 |
| `x-slab` | 56.645 | 36.523 | 45.314 |
| `x-arena` | 63.297 | 33.376 | 48.237 |
| `x-bitmap` | 51.243 | 34.207 | 50.078 |

**Full-mode çok thread (ops/s).**

| Senaryo | 1 thread | 2 thread | 4 thread | 8 thread |
|---|---|---|---|---|
| Klasik — scratch | 28.951.451 | 15.006.250 | 13.077.801 | 4.748.058 |
| `System` — scratch | 40.118.208 | 76.688.431 | 90.273.986 | 102.223.998 |
| Klasik — cross_thread_free | 7.810.965 | 8.578.229 | 6.740.086 | 3.655.240 |

Full modda klasik scratch 8 thread'de 4.75M ops/s'ye iner; `System` ise 40.12M'den 102.22M'ye çıkar. Klasik cross_thread_free 1 thread'de 7.81M iken 8 thread'de 3.66M'dir. Her iki senaryoda da klasik **negatif ölçeklenir** ve düşüş fast moddakinden daha keskindir.

**Full-mode mixed (ns/op).** Klasik short 43.227, long 71.559, mixed 54.206; `System` short 36.030, long 46.939, mixed 43.093.

**Full-mode large (ns/op).** Klasik 64 KiB 39.470, 256 KiB 36.599, 1 MiB 36.539, 8 MiB 36.674; `System` 16.397 / 12.568 / 17.738 / 11.569.

**Full-mode realloc (grow_shrink).** Klasik 2089.888 ns/op; `System` 207.869 ns/op.

**Zaman aşımı notu.** `x-bitmap` ve `x-freelist` için full-mode çok-thread koşusu 300 s sınırında yalnızca `threads=1` satırı üretebildi (sırasıyla 18.316.457 ve 17.103.999 ops/s) ve `RUN_FAILED_OR_TIMEOUT` olarak kaydedildi; tam ölçeklenme eğrisi **yoktur** ve bu iki varyant için çok-thread kararı verilemez.

**Yorum.** 64 B'de `x-freelist` klasikten **%7,2 hızlıdır** (32.130 vs 34.625 ns/op); 1024 B'de `x-slab` **%9,1 hızlıdır** (45.314 vs 49.838). 16 B'de en iyi deney `x-bitmap`'tir (51.243) ama klasikten **%50 yavaştır**. Ön-kayıtlı **%10 eşiği hiçbir deneyde hedef iş yükünde aşılmadı**; bu yüzden hiçbiri varsayılan yapılmadı ve varsayılan feature seti boş kaldı. `x-freelist` ve `x-slab`, ancak `stats` feature'ı eklendikten (sayaç maliyeti kaldırıldıktan) sonra yeniden değerlendirilmeye değerdir; bu bir **hipotezdir**, ölçümle doğrulanmamıştır.

### 11.7 Düzeltme sonrası ölçümler (authoritative)

Bu alt bölümdeki tüm sayılar, `stats` feature'ı **kapalı** (varsayılan) ve O(1) boyut sınıfı tablosuyla, `System` baseline'ıyla **aynı binary/harness** içinde üretilmiştir; §11.1.1'de açıklanan adalet düzeltmesinin doğrudan sonucudur. Bu nedenle §11.2–§11.6'daki pre-remediation sayılarla karıştırılmamalıdır; iki tur arasındaki fark, düzeltmenin etkisidir.

**alloc_churn, 200.000 ops, medyan ns/op:**

| Boyut | `System` | classical | x-transfer (alias) | x-freelist | x-slab | x-arena | x-bitmap |
|---|---|---|---|---|---|---|---|
| 16 B | 3.655 | 7.055 | 5.502 | 20.301 | 22.568 | 24.141 | 24.913 |
| 64 B | 5.250 | 8.844 | 12.855 | 9.692 | 9.124 | 14.833 | 13.307 |
| 1024 B | 9.788 | 27.548 | 40.208 | 30.589 | 28.798 | 28.948 | 44.071 |

**micro çapraz kontrolü** (bağımsız harness, 5.000.000 alloc+free çifti, ns/op):

| Varyant | 16 B | 64 B | 1024 B |
|---|---|---|---|
| classical | 6.685 | 12.743 | 50.322 |
| `System` | 3.836 | 6.835 | 7.754 |
| x-freelist | 21.470 | 13.374 | 28.531 |
| x-slab | 20.006 | 10.256 | 46.711 |
| x-arena | 20.140 | 10.267 | 36.180 |
| x-bitmap | 28.885 | 27.226 | 34.819 |

İki harness 16 B'de örtüşür (classical 6,7 vs 7,1 ns/op) ama 1024 B'de ayrışır (50,3 vs 27,5 ns/op): micro her çifti anında serbest bırakır (saf sıcak-cache yolu), alloc_churn ise 256 slotluk canlı küme döndürür. İkisi gerçeği iki taraftan sıkıştırır; hiçbiri tek başına "gerçek" değildir.

**`stats` feature'ının gözlemlenebilirlik maliyeti (classical):**

| Koşu | stats OFF | stats ON | Yavaşlama |
|---|---|---|---|
| micro 16 B | 6.685 | 32.055 | 4,8× |
| micro 64 B | 12.743 | 34.251 | 2,7× |
| micro 1024 B | 50.322 | 58.610 | 1,16× |
| churn 16 B | 7.055 | 31.628 | 4,5× |
| churn 64 B | 8.844 | 38.303 | 4,3× |
| churn 1024 B | 27.548 | 43.817 | 1,59× |

`stats` bu nedenle varsayılan olarak kapalıdır; yalnızca gözlemlenebilirlik gerektiğinde açılır ve o durumda maliyeti yukarıdaki gibidir.

**Düzeltmenin etkisi (classical, churn ns/op):** 16 B 33.169 → 7.055 (**4,7×**); 64 B 32.074 → 8.844 (**3,6×**); 1024 B 49.491 → 27.548 (**1,8×**). Farkın büyük kısmı, koşulsuz istatistik muhasebesinin (işlem başına 3–6 atomik RMW) ve doğrusal sınıf taramasının kaldırılmasından gelir. Bu, §11.5'te **hipotez** olarak yazılan "muhasebe maliyeti" açıklamasını doğrudan doğrulayan bir ablasyondur; artık hipotez değil, **ölçülmüş sonuçtur**.

**Çok thread scratch (200.000 toplam cycle; her satırda `achieved_ops` = 12.800.000):**

| Thread | classical ops/s | classical ölçekleme (ideal) | `System` ops/s | `System` ölçekleme (ideal) | x-slab ops/s | x-slab ölçekleme |
|---|---|---|---|---|---|---|
| 1 | 141.350.051,570 | 1,00× | ≈40,44M | 1,00× | 42.617.854,023 | 1,00× |
| 2 | 256.043.578,617 | 1,81× (2) | ≈79,80M | 1,97× (2) | 13.920.559,128 | 0,33× |
| 4 | 438.283.877,563 | 3,10× (4) | ≈137,37M | 3,40× (4) | 9.530.017,848 | 0,22× |
| 8 | 608.077.222,767 | 4,30× (8) | ≈197,45M | 4,88× (8) | 7.696.962,606 | 0,18× |

**classical 4 ve 8 thread'de `System`'i geçer** (438,3M vs 137,4M; 608,1M vs 197,5M). Bu, thread-local cache'lerin paylaşılan sayaç çekişmesi olmadan çalışmasının ölçülmüş sonucudur ve remediasyonun en önemli kazanımıdır. `x-slab` 8 thread'de 0,18×'e çöker; aynı süreçteki `System` kontrolü 4,88× ölçeklendiği için bu bir harness hatası değil, gerçek remote-queue/central-lock çekişmesidir. `x-freelist` t1 43.097.558,354; `x-arena` t1 44.896.343,760; `x-bitmap` t1 37.347.690,828 — bu üç varyant t2+ koşularını tamamlayamadı (`memory allocation of 64 bytes failed`, SIGABRT); bu nedenle çok-thread eğrileri yoktur. Harness'a `check=implausible_scaling` öz-denetimi eklendi ve hiçbir koşuda tetiklenmedi; daha önceki 9,6×'lik 2-vCPU "hızlanma" tablosu geçersizdir (configured-work şişmesi) ve bu tabloyla değiştirilmiştir.

**Nihai karar (veri odaklı).** Düzeltme sonrası tablo, klasik tabanın hem tek thread'de hem çok thread'de nerede durduğunu netleştirir:

- **Sevk edilen ayırıcı classical'dır**; varsayılan feature seti boştur, hiçbir deney varsayılan yapılmamıştır.
- Tek thread'de hiçbir deney classical'ı 16 B'de geçmez; 64 B'de en iyi deney `x-slab` (9,124 vs 8,844 — yine de yavaş), 1024 B'de `x-freelist` (30,589 vs 27,548 — yine de yavaş). Hepsi her boyutta `System`'e yenilir. (`x-transfer` bir alias olduğu için deney karşılaştırmasına dahil edilmemiştir.)
- Tek thread'de `System`'e olan fark 16 B'de ≈1,9× (7,055 vs 3,655), 1024 B'de ≈2,8×'tir; remediasyon öncesi bu fark ≈9,1× idi.
- 4–8 thread'de classical `System`'i geçer (yukarıdaki tablo).
- Öncelikli takip işleri: (i) sınıf başına merkezî liste çekişmesi (kalan MT sınırı: 8 thread'de ideal 8×'e karşı 4,30×); (ii) tek thread'de `System`'e olan ≈2× farkı kapatmak (tcache hit-path talimat sayısı); (iii) `x-freelist`/`x-arena`/`x-bitmap` abort onarımını tamamlamak.
- **Tarihsel (§11.7) not:** Bu alt bölümdeki sayılar, 4-shard `TRANSFER` önbelleği, sayfa geri kazanımı (`return_blocks_to_pages`), `exit_guard` TLS çıkışı ve denetim sonrası harness/güvenlik düzeltmeleri (ör. `alloc_churn` gerçek 256 slot halkası + `black_box`, `rss` `drop(kept)`, `latency` indeks eşlemesi, `multithread` sabit toplam iş/barrier zamanlaması, `procon` `UnsafeCell`) öncesine aittir; güncel durum için `BENCHMARKS.md` ve `TEST_RESULTS.md` dosyalarına bakınız.
- Miri: `MIRIFLAGS="-Zmiri-disable-isolation -Zmiri-ignore-leaks" cargo +nightly miri test --lib` → **exit 0, 16 test geçti** (136 s); izolasyon açıkken yalnızca `/proc/self/status` erişimi desteklenmediği için durur, UB yoktur.

#### 11.7.1 Deneysel abort onarımı ve düzeltilmiş sonuçlar

**Kök nedenler (dört madde).**

1. `lib.rs::raw_alloc`, bir deney `null` döndürdüğünde `std::alloc::handle_alloc_error` çağırıyordu; yani süreç abort ediyordu. Artık tek bir `experiment_alloc()` yardımcısı ve tek bir fallback noktası var: deney `null` → `classical::alloc`. Gerçek OOM (big path / classical) hâlâ `null` döner.
2. `slab.rs` slot stride'ını sınıf boyutundan değil **istek boyutundan** hesaplıyordu (`let slot = align_up(size.max(16), align)`); aynı sınıftaki iki farklı istek (ör. 3856 B ve 4096 B, ikisi de sınıf 71) aynı slab'ı iki farklı şekilde indeksliyordu. Deterministik repro: `delta=3856`, **240/240** kuyruk baytı bozuluyordu. Düzeltme: stride `crate::class::class_size(c)`'den türetiliyor.
3. Foreign-pointer güvenliği: fallback devreye girince classical blokları deneyin `dealloc`'una gelebilir. `slab.rs`/`freelist.rs` page-magic uyuşmazlığında, `arena.rs` chunk-aralık testiyle classical'a forward eder; `bitmap.rs` ise yeni, **dereference etmeyen** bir `experimental/registry.rs` kullanır — çünkü yabancı bir işaretçiyi 1 MiB page sınırına maskelemek eşlenmemiş belleğe denk gelebilir ve oradaki magic'i okumak fault verir. Kural: her deneyin `dealloc`'u önce sahipliği **dereference etmeden** doğrular, sonra classical'a forward eder.
4. `arena.rs` cap tükenmesi artık `null` döner ve fallback'in gerçekten çalıştığı kanıtlanmıştır: test-only chunk-cap override ile cap 0'da `raw_alloc` yine başarılı olur ve blok `raw_dealloc` ile doğru yoldan serbest bırakılır.

Eklenen regresyon testleri (adlarıyla): `slab::tests::foreign_classical_block_is_forwarded_not_corrupted`, `arena::tests::cap_exhaustion_falls_back_to_classical_and_frees`, `bitmap` için `nblocks_never_exceeds_bitmap_capacity`, `out_of_range_bits_are_preset`, `foreign_pointer_is_forwarded`, `stress_like_churn_multithread`.

**Düzeltme sonrası deneysel varyantlar (stats OFF, 200.000 ops):**

| Varyant | MT scratch t1 (ops/s) | MT cross_thread_free t8 (ops/s) | RSS allocate (bayt) | RSS small_churn_done (bayt) |
|---|---|---|---|---|
| x-freelist | 46.096.735,346 | 3.490.923,771 | 514.076.672 | 525.844.480 |
| x-arena | 33.300.436,838 | 968.658,879 | ölçülmedi | ölçülmedi |
| x-bitmap | 41.089.458,882 | 7.429.470,976 | 534.904.832 | 547.926.016 |

Onarım öncesi bu üç varyant t2+ koşularında ve RSS suite'inde `memory allocation of N bytes failed` / SIGSEGV ile ölüyordu; artık üçü de 12 MT satırı ve 6 RSS fazını eksiksiz üretiyor (x-arena RSS ölçülmedi). Ancak performans açısından tablo acımasız: aynı koşuda classical scratch t1 141.350.051 ops/s iken x-freelist 46,1M, x-bitmap 41,1M, x-arena 33,3M — yani 3–4× daha yavaş. Nedeni yapısal: bu üç deneyde her yabancı free sınıf başına bir `Mutex` alır (x-freelist'te shard, x-slab'da remote queue, x-bitmap'te registry yolu), classical ise thread-local cache'te kalır. Correctness etkilenmez, ama bu ölçüm onların varsayılan yapılmaması kararını **bağımsız olarak doğrular**. x-freelist RSS allocate fazı 514,1 MB ile x-bitmap'in 534,9 MB'ından düşüktür, ancak her ikisi de classical'ın 58,3 MB'ının ~9× üzerindedir; bu, 1 MiB page ve bitmap/registry yaklaşımlarının bellek maliyetidir (x-bitmap küçük sınıflarda 1 MiB page'in ~983 KiB'ını boşa harcar). Karar değişmez: classical sevk edilen ayırıcıdır, varsayılan feature seti boştur; bu bölüm, "doğruluk düzeltildi ama performans kazanmadı" sonucunu veriyle kaydeder.

<!-- MEASURED-RESULTS:END -->

**Yorum sınırları:** Bu tablolardaki sayılar tek bir makineye, tek bir yazılım sürümüne ve **fast moda** (`YIMALLOC_BENCH_OPS=20000`) aittir; farklı çekirdek sayısı, THP modu, glibc sürümü veya `--full` koşu sıralamayı değiştirebilir. `System` referansı, yimalloc'un gerçek dünyadaki *varsayılan* ayırıcıya göre konumunu gösterir; ancak `System`'in arkasındaki glibc sürümü ve tunable'ları raporlanmadan bu karşılaştırma eksiktir. Ayrıca yimalloc satırları global istatistik muhasebesini içerirken `System` satırları içermez (§11.5), ve CPU pinning kullanılmadığı için thread sayısı arttıkça sonuçların süreçler arası değişkenliği büyür. Bu nedenle tablolar sıralama kanıtı olarak okunmalı, mutlak performans iddiası olarak değil.

## 12. Kaynakça

Aşağıdaki bağlantılar 27 Kasım 2026 tarihinde fiilen erişilmiş kaynaklardır; metin içindeki bağlantılarla birlikte kullanılmalıdır.

### 12.1 Depolar ve kaynak kod

1. microsoft/mimalloc — README ve sürüm notları. https://github.com/microsoft/mimalloc
2. mimalloc — `include/mimalloc/types.h` (segment/page/boyut sınıfları, MI_SECURE/MI_DEBUG sabitleri). https://github.com/microsoft/mimalloc/blob/master/include/mimalloc/types.h
3. mimalloc — `src/page.c` (page extend/retire, secure free list, candidate search). https://github.com/microsoft/mimalloc/blob/master/src/page.c
4. mimalloc — `src/free.c` (local/remote free, double-free denetimi, padding). https://github.com/microsoft/mimalloc/blob/master/src/free.c
5. mimalloc — `src/alloc.c` (fast path, generic allocation, realloc). https://github.com/microsoft/mimalloc/blob/master/src/alloc.c
6. mimalloc — `src/options.c` (varsayılan seçenek değerleri). https://github.com/microsoft/mimalloc/blob/master/src/options.c
7. mimalloc — `include/mimalloc.h` (deferred free hook, API). https://github.com/microsoft/mimalloc/blob/master/include/mimalloc.h
8. daanx/mimalloc-bench — README ve ayırıcı/test listesi. https://github.com/daanx/mimalloc-bench
9. mimalloc-bench — `bench.sh` (ölçüm biçimi, test parametreleri, CSV başlığı). https://github.com/daanx/mimalloc-bench/blob/master/bench.sh
10. mimalloc-bench — `bench/malloc-large/README.md` (5–25 MiB, en fazla 20 canlı blok). https://github.com/daanx/mimalloc-bench/blob/master/bench/malloc-large/README.md
11. mimalloc-bench — `bench/alloc-test/README.md` (OLogN alloc-test kökeni). https://github.com/daanx/mimalloc-bench/blob/master/bench/alloc-test/README.md
12. js2xxx/ferroc — README, feature'lar, benchmark beyanı. https://github.com/js2xxx/ferroc
13. ferroc — `src/heap.rs` (boyut sınıfları, direct_shards, delayed_free). https://github.com/js2xxx/ferroc/blob/master/src/heap.rs
14. ferroc — `src/arena.rs` (arena bitmap, abandoned slab, 112 arena sınırı). https://github.com/js2xxx/ferroc/blob/master/src/arena.rs
15. ferroc — `src/lib.rs` (SLAB_SIZE/SHARD_SIZE, config). https://github.com/js2xxx/ferroc/blob/master/src/lib.rs
16. moggedhedien/rimalloc — README (mimalloc v2.3.2 portu, Rust tasarımı, ölçümler). https://github.com/moggedhedien/rimalloc
17. rimalloc — `crates/rimalloc/Cargo.toml` (libc/ctor bağımlılığı, feature'lar). https://github.com/moggedhedien/rimalloc/blob/main/crates/rimalloc/Cargo.toml
18. SFBdragon/talc — README (no_std/WASM hedefi, neden/niçin olmadığı). https://github.com/SFBdragon/talc
19. talc — `talc/README.md` (Talc/TalcCell/TalcLock, Source, algoritma). https://github.com/SFBdragon/talc/blob/master/talc/README.md
20. talc — `talc/Cargo.toml` (feature'lar, MSRV 1.64, lock_api). https://github.com/SFBdragon/talc/blob/master/talc/Cargo.toml
21. talc — `talc/CHANGELOG.md` (v5 değişiklikleri, WASM boyut ödünleşimi). https://github.com/SFBdragon/talc/blob/master/talc/CHANGELOG.md
22. microsoft/snmalloc — README (message passing, hızlı yol, sertleştirme). https://github.com/microsoft/snmalloc
23. snmalloc — `docs/AddressSpace.md` (Pagemap, MetaEntry, range zinciri). https://github.com/microsoft/snmalloc/blob/main/docs/AddressSpace.md
24. snmalloc — `docs/security/README.md` (0.6.0 sertleştirme, <%5 ek yük). https://github.com/microsoft/snmalloc/blob/main/docs/security/README.md
25. snmalloc — `src/snmalloc/backend/globalconfig.h` (config şablonları). https://github.com/microsoft/snmalloc/blob/main/src/snmalloc/backend/globalconfig.h
26. snmalloc — `src/snmalloc/snmalloc.h` (`Config`/`Alloc` varsayılanları). https://github.com/microsoft/snmalloc/blob/main/src/snmalloc/snmalloc.h
27. google/tcmalloc — README ve doküman dizini. https://github.com/google/tcmalloc
28. glibc — `malloc/malloc.c` (tcache sabitleri, safe-linking, arena). https://github.com/bminor/glibc/blob/master/malloc/malloc.c
29. glibc — `NEWS` (2.26 tcache duyurusu, 2.44 tcache büyük bloklar). https://github.com/bminor/glibc/blob/master/NEWS
30. bheisler/criterion.rs — `src/lib.rs` (varsayılan istatistik ayarları). https://github.com/bheisler/criterion.rs/blob/master/src/lib.rs
31. bheisler/criterion.rs — `CHANGELOG.md` (`--quick` modu). https://github.com/bheisler/criterion.rs/blob/master/CHANGELOG.md

### 12.2 Makaleler ve teknik raporlar

32. Daan Leijen, Ben Zorn, Leonardo de Moura. *Mimalloc: Free List Sharding in Action.* MSR-TR-2019-18, Haziran 2019. https://www.microsoft.com/en-us/research/publication/mimalloc-free-list-sharding-in-action/
33. Paul Liétar, Theodore Butler, Sylvan Clebsch, Sophia Drossopoulou, Juliana Franco, Matthew J. Parkinson, Alex Shamis, Christoph M. Wintersteiger, David Chisnall. *snmalloc: a message passing allocator.* ISMM 2019, s. 122–135. https://doi.org/10.1145/3315573.3329980

### 12.3 Resmî dokümantasyon ve kılavuz sayfaları

34. mimalloc — Runtime Options (`mi_option_*` tam listesi ve açıklamaları). https://microsoft.github.io/mimalloc/group__options.html
35. TCMalloc — Design. https://google.github.io/tcmalloc/design.html
36. TCMalloc — Overview (per-CPU varsayılanı, MallocExtension). https://google.github.io/tcmalloc/overview.html
37. TCMalloc — Restartable Sequence Mechanism for TCMalloc. https://google.github.io/tcmalloc/rseq.html
38. Linux kernel — Restartable Sequences (userspace API). https://docs.kernel.org/userspace-api/rseq.html
39. Linux kernel — Transparent Hugepage Support. https://docs.kernel.org/admin-guide/mm/transhuge.html
40. Linux man-pages — `mallopt(3)` (arena, mmap/trim eşikleri, M_CHECK_ACTION). https://man7.org/linux/man-pages/man3/mallopt.3.html
41. Linux man-pages — `time(1)` (`%e`, `%M`, `%U`, `%S`, `%F`, `%R`). https://man7.org/linux/man-pages/man1/time.1.html
42. Linux man-pages — `proc_pid_status(5)` (`VmRSS`, `VmHWM`, "inaccurate" notu). https://man7.org/linux/man-pages/man5/proc_pid_status.5.html
43. Linux man-pages — `taskset(1)` (CPU affinity). https://man7.org/linux/man-pages/man1/taskset.1.html
44. Linux man-pages — `madvise(2)` (`MADV_DONTNEED`, `MADV_FREE`, `MADV_HUGEPAGE`, `MADV_COLLAPSE`). https://man7.org/linux/man-pages/man2/madvise.2.html
45. Rust std — `GlobalAlloc` (re-entrance, layout sözleşmesi, unwind yasağı). https://doc.rust-lang.org/std/alloc/trait.GlobalAlloc.html
46. Rust std — `System` (malloc/HeapAlloc tabanı, aşırı hizalama notu). https://doc.rust-lang.org/std/alloc/struct.System.html
47. Criterion.rs — Analysis Process (Tukey, bootstrap, t-test). https://bheisler.github.io/criterion.rs/book/analysis.html
48. Criterion.rs — Command-Line Options (`--quick`, baseline'lar). https://bheisler.github.io/criterion.rs/book/user_guide/command_line_options.html
49. Criterion.rs — Advanced Configuration (sample size, throughput, sampling mode). https://bheisler.github.io/criterion.rs/book/user_guide/advanced_configuration.html
50. OLogN Technologies — "Testing memory allocators ... while trying to simulate real-world loads" (alloc-test'in kökeni; mimalloc-bench README'sinde bağlantılı). http://ithare.com/testing-memory-allocators-ptmalloc2-tcmalloc-hoard-jemalloc-while-trying-to-simulate-real-world-loads

> **Not:** 50 numaralı blog yazısı, mimalloc-bench `bench/alloc-test/README.md` tarafından kaynak olarak gösterilmektedir; bu raporun yazımı sırasında ayrıca indirilmemiş, yalnızca atıf zinciri doğrulanmıştır. Diğer tüm bağlantılar doğrudan erişilmiştir.
