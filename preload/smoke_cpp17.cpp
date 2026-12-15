// C++17 aligned allocation smoke test for preload/ (static .a and LD_PRELOAD .so).
//
// Exercises global aligned operator new/new[] (C++17 std::align_val_t),
// aligned nothrow overloads, sized/aligned delete, over-aligned arrays, and
// zero-size allocation uniqueness. Build:
//   c++ -std=c++17 -O2 preload/smoke_cpp17.cpp \
//       preload/target/release/libyimalloc_preload.a -lpthread -o /tmp/ysmoke++
//   c++ -std=c++17 -O2 preload/smoke_cpp17.cpp -o /tmp/ysmoke++-dyn
//   LD_PRELOAD=$PWD/preload/target/release/libyimalloc_preload.so /tmp/ysmoke++-dyn

#include <cstddef>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <initializer_list>
#include <new>

extern "C" {
void *znwm_aligned_nothrow(size_t, size_t, const void *) asm("_ZnwmSt11align_val_tRKSt9nothrow_t");
void *znam_aligned_nothrow(size_t, size_t, const void *) asm("_ZnamSt11align_val_tRKSt9nothrow_t");
}

struct alignas(4096) PageAligned {
    unsigned char bytes[4096];
};

static int check(void *p, size_t align, const char *what) {
    if (!p) {
        std::fprintf(stderr, "%s: null\n", what);
        return 1;
    }
    if ((reinterpret_cast<std::uintptr_t>(p) & (align - 1)) != 0) {
        std::fprintf(stderr, "%s: misaligned for %zu\n", what, align);
        return 1;
    }
    return 0;
}

int main() {
    // Direct C++17 aligned new/delete for several alignments.
    for (size_t align : {64u, 256u, 4096u}) {
        void *p = ::operator new(192, std::align_val_t(align));
        if (check(p, align, "aligned new")) return 1;
        std::memset(p, 0x5A, 192);
        ::operator delete(p, 192, std::align_val_t(align));
    }

    // Over-aligned aggregate allocated through global new.
    auto *pa = new PageAligned();
    if (check(pa, 4096, "over-aligned new")) return 2;
    std::memset(pa->bytes, 0xA5, sizeof(pa->bytes));
    delete pa;

    // Aligned arrays + sized delete.
    constexpr size_t n = 32;
    void *arr = ::operator new[](n * 128, std::align_val_t(128));
    if (check(arr, 128, "aligned new[]")) return 3;
    std::memset(arr, 0x33, n * 128);
    ::operator delete[](arr, n * 128, std::align_val_t(128));

    // Nothrow aligned overloads.
    void *nt = ::operator new(96, std::align_val_t(64), std::nothrow);
    if (check(nt, 64, "nothrow aligned new")) return 4;
    ::operator delete(nt, std::align_val_t(64), std::nothrow);
    void *nta = ::operator new[](96, std::align_val_t(256), std::nothrow);
    if (check(nta, 256, "nothrow aligned new[]")) return 5;
    ::operator delete[](nta, std::align_val_t(256), std::nothrow);

    // Zero-size new must yield a unique non-null pointer.
    void *z1 = ::operator new(0);
    void *z2 = ::operator new(0);
    if (!z1 || !z2 || z1 == z2) return 6;
    ::operator delete(z1);
    ::operator delete(z2);

    // Invalid alignment for nothrow aligned new must fail cleanly (null).
    {
        void *bad0 = znwm_aligned_nothrow(64, 0, nullptr);
        void *bad3 = znam_aligned_nothrow(64, 3, nullptr);
        if (bad0 != nullptr || bad3 != nullptr) {
            std::fprintf(stderr, "invalid aligned nothrow new did not return null\n");
            return 7;
        }
    }

    std::printf("cpp17 smoke OK\n");
    return 0;
}
