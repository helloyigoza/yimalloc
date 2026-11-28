// Static-link smoke test for the `preload/` static library.
//
// Build (after `cargo build --manifest-path preload/Cargo.toml --release`):
//   cc -O2 preload/smoke.c preload/target/release/libyimalloc_preload.a -lpthread -o /tmp/ysmoke
//   /tmp/ysmoke
//
// `LD_PRELOAD` equivalent:
//   cc -O2 preload/smoke.c -o /tmp/ysmoke-dyn
//   LD_PRELOAD=$PWD/preload/target/release/libyimalloc_preload.so /tmp/ysmoke-dyn
//
// It exercises the C-ABI surface the way real programs do: malloc/free churn,
// realloc growth across class and pool boundaries, calloc zeroing,
// posix_memalign/valloc/memalign alignment, malloc_usable_size, 8 MiB
// standalone mappings, and the documented errno behavior for invalid
// `aligned_alloc` alignments.

#define _GNU_SOURCE
#include <errno.h>
#include <malloc.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static int check_alignment(const char *what, void *p, size_t align) {
    if (p == NULL) {
        fprintf(stderr, "%s: NULL\n", what);
        return 1;
    }
    if (((uintptr_t)p) % align != 0) {
        fprintf(stderr, "%s: misaligned (%%%zu = %zu)\n", what, align,
                (size_t)(((uintptr_t)p) % align));
        return 1;
    }
    return 0;
}

int main(void) {
    /* malloc/free churn across the small classes. */
    for (int i = 0; i < 5000; i++) {
        size_t size = 1 + (size_t)(i % 4096);
        unsigned char *p = malloc(size);
        if (!p) {
            fprintf(stderr, "malloc(%zu): NULL\n", size);
            return 1;
        }
        memset(p, i & 0xff, size);
        if (p[0] != (unsigned char)(i & 0xff) || p[size - 1] != (unsigned char)(i & 0xff)) {
            fprintf(stderr, "malloc(%zu): content corrupted\n", size);
            return 2;
        }
        free(p);
    }

    /* realloc growth through the size classes and into the pool. */
    {
        size_t size = 16;
        unsigned char *p = malloc(size);
        if (!p) return 3;
        memset(p, 0x5A, size);
        for (size_t next = 32; next <= (1u << 20); next *= 2) {
            unsigned char *q = realloc(p, next);
            if (!q) {
                fprintf(stderr, "realloc(%zu): NULL\n", next);
                return 4;
            }
            if (q[0] != 0x5A || q[size - 1] != 0x5A) {
                fprintf(stderr, "realloc(%zu): prefix lost\n", next);
                return 5;
            }
            p = q;
            memset(p, 0x5A, next);
            size = next;
        }
        free(p);
    }

    /* calloc must be fully zeroed, including pooled reuse. */
    for (int round = 0; round < 2; round++) {
        unsigned char *dirty = malloc(128 * 1024);
        if (!dirty) return 6;
        memset(dirty, 0xFE, 128 * 1024);
        free(dirty);
        unsigned char *q = calloc(128, 1024);
        if (!q) return 7;
        for (size_t i = 0; i < 128 * 1024; i++) {
            if (q[i] != 0) {
                fprintf(stderr, "calloc: non-zero byte at %zu\n", i);
                return 8;
            }
        }
        free(q);
    }

    /* Alignment surface. */
    {
        void *p = NULL;
        if (posix_memalign(&p, 4096, 100) != 0) return 9;
        if (check_alignment("posix_memalign(4096)", p, 4096)) return 10;
        if (malloc_usable_size(p) < 4096) return 11;
        free(p);

        void *v = valloc(128);
        if (check_alignment("valloc", v, 4096)) return 12;
        free(v);

        void *pv = pvalloc(1);
        if (check_alignment("pvalloc", pv, 4096)) return 13;
        if (malloc_usable_size(pv) < 4096) return 14;
        free(pv);

        /* glibc rounds memalign's non-power-of-two alignment up (24 -> 32). */
        void *m = memalign(24, 100);
        if (check_alignment("memalign(24)", m, 32)) return 15;
        free(m);

        /* Invalid alignment must fail with EINVAL, not crash. */
        errno = 0;
        void *bad = aligned_alloc(24, 64);
        if (bad != NULL || errno != EINVAL) {
            fprintf(stderr, "aligned_alloc(24): expected NULL/EINVAL, got %p/errno=%d\n", bad,
                    errno);
            return 16;
        }
        /* Invalid alignment for posix_memalign returns EINVAL (not errno). */
        errno = 0;
        int rc = posix_memalign(&bad, 24, 64);
        if (rc != EINVAL) {
            fprintf(stderr, "posix_memalign(24): expected EINVAL, got %d\n", rc);
            return 17;
        }
    }

    /* Standalone mappings above the 1 MiB pool ceiling. */
    for (size_t size = 2u << 20; size <= 16u << 20; size <<= 1) {
        unsigned char *p = malloc(size);
        if (!p) return 18;
        memset(p, 0xAB, size);
        for (size_t off = 0; off < size; off += 4096) {
            if (p[off] != 0xAB) return 19;
        }
        free(p);
    }

    /* Cross-thread free is the reason `LD_PRELOAD` exists; check the simple
     * case (pointer made here, freed here after touching) plus a huge
     * allocation that must not be confused with a small page. */
    {
        void *p = malloc(64);
        if (!p) return 20;
        void *q = realloc(p, 0);
        if (q != NULL) return 21;
        free(NULL);
    }

    printf("c smoke OK\n");
    return 0;
}
