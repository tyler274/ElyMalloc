/* libc alias smoke (companion to smoke.c). Every alias the cdylib exports is
   called through the allocator DSO's own definition (see interpose.h), and
   plain `malloc` must land in the same allocator. Checks alignment,
   `malloc_usable_size >= request`, null/foreign `malloc_usable_size == 0`,
   `malloc_size == malloc_usable_size`, and monotone `malloc_good_size`. */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE /* dladdr, memalign, valloc, pvalloc (interpose.h / malloc.h) */
#endif
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

#include "interpose.h"

typedef void* (*alloc1_t)(size_t);
typedef void* (*alloc2_t)(size_t, size_t);
typedef void* (*realloc_t)(void*, size_t);
typedef void (*free_t)(void*);
typedef size_t (*size_of_t)(const void*);
typedef size_t (*good_t)(size_t);
typedef int (*posix_memalign_t)(void**, size_t, size_t);

static void die(const char* msg) {
  fprintf(stderr, "aliases failed: %s\n", msg);
  abort();
}

static alloc1_t p_malloc, p_valloc, p_pvalloc;
static alloc2_t p_calloc, p_aligned_alloc, p_memalign, p_aligned_malloc;
static realloc_t p_realloc;
static free_t p_free, p_cfree;
static size_of_t p_usable, p_size;
static good_t p_good;
static posix_memalign_t p_posix_memalign;

static void resolve(void) {
  p_malloc = (alloc1_t)mi_interposed("malloc");
  p_calloc = (alloc2_t)mi_interposed("calloc");
  p_realloc = (realloc_t)mi_interposed("realloc");
  p_free = (free_t)mi_interposed("free");
  p_posix_memalign = (posix_memalign_t)mi_interposed("posix_memalign");
  p_aligned_alloc = (alloc2_t)mi_interposed("aligned_alloc");
  p_memalign = (alloc2_t)mi_interposed("memalign");
  p_valloc = (alloc1_t)mi_interposed("valloc");
  p_pvalloc = (alloc1_t)mi_interposed("pvalloc");
  p_cfree = (free_t)mi_interposed("cfree");
  p_aligned_malloc = (alloc2_t)mi_interposed("_aligned_malloc");
  p_size = (size_of_t)mi_interposed("malloc_size");
  p_usable = (size_of_t)mi_interposed("malloc_usable_size");
  p_good = (good_t)mi_interposed("malloc_good_size");
}

static void check_block(void* p, size_t n, size_t align, const char* what) {
  if (p == NULL) die(what);
  if (align != 0 && ((uintptr_t)p % align) != 0) {
    fprintf(stderr, "aliases failed: %s align %zu (%p)\n", what, align, p);
    abort();
  }
  size_t u = p_usable(p);
  if (u < n) {
    fprintf(stderr, "aliases failed: %s usable %zu < %zu\n", what, u, n);
    abort();
  }
  if (p_size(p) != u) die("malloc_size != malloc_usable_size");
  memset(p, 0x5A, n);
}

int main(void) {
  resolve();
  const size_t page = (size_t)sysconf(_SC_PAGESIZE);
  static const size_t sizes[] = {0, 1, 7, 16, 24, 100, 1000, 4096, 5000, 65536, 300000, 5u << 20};
  static const size_t aligns[] = {8, 16, 32, 64, 256, 4096, 65536};
  const size_t nsizes = sizeof(sizes) / sizeof(sizes[0]);
  const size_t naligns = sizeof(aligns) / sizeof(aligns[0]);

  /* Plain call sites (PLT/GOT) must reach this allocator. */
  {
    void* p = malloc(100);
    if (p == NULL || p_usable(p) < 100) die("malloc is not interposed");
    void* q = realloc(p, 5000);
    if (q == NULL || p_usable(q) < 5000) die("realloc is not interposed");
    free(q);
    void* c = calloc(10, 10);
    if (c == NULL || p_usable(c) < 100) die("calloc is not interposed");
    free(c);
  }

  /* Null and foreign pointers: usable size 0. */
  {
    int on_stack = 0;
    static char in_data[64];
    if (p_usable(NULL) != 0) die("malloc_usable_size(NULL)");
    if (p_size(NULL) != 0) die("malloc_size(NULL)");
    if (p_usable(&on_stack) != 0) die("malloc_usable_size(stack)");
    if (p_usable(in_data) != 0) die("malloc_usable_size(data)");
    void* m = mmap(NULL, page, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (m == MAP_FAILED) die("mmap");
    if (p_usable(m) != 0) die("malloc_usable_size(mmap)");
    munmap(m, page);
  }

  for (size_t i = 0; i < nsizes; i++) {
    const size_t n = sizes[i];
    void* p = p_malloc(n);
    /* Fundamental alignment for blocks that can hold a max_align_t. */
    check_block(p, n, n >= 16 ? 16 : sizeof(void*), "malloc");
    p = p_realloc(p, n + 33);
    check_block(p, n + 33, 16, "realloc");
    p_free(p);

    unsigned char* c = (unsigned char*)p_calloc(1, n);
    if (c == NULL) die("calloc");
    for (size_t k = 0; k < n; k++) {
      if (c[k] != 0) die("calloc zero");
    }
    check_block(c, n, 16, "calloc");
    p_cfree(c);

    void* v = p_valloc(n);
    check_block(v, n, page, "valloc");
    p_free(v);

    void* pv = p_pvalloc(n);
    size_t want = (n + page - 1) / page * page;
    check_block(pv, want, page, "pvalloc");
    p_free(pv);

    for (size_t j = 0; j < naligns; j++) {
      const size_t a = aligns[j];
      void* q = NULL;
      if (p_posix_memalign(&q, a, n) != 0) die("posix_memalign");
      check_block(q, n, a, "posix_memalign");
      p_free(q);

      q = p_memalign(a, n);
      check_block(q, n, a, "memalign");
      p_cfree(q);

      q = p_aligned_malloc(n, a);
      check_block(q, n, a, "_aligned_malloc");
      p_free(q);

      size_t an = (n + a - 1) / a * a;
      q = p_aligned_alloc(a, an);
      if (an != 0 && q == NULL) die("aligned_alloc");
      if (q != NULL) check_block(q, an, a, "aligned_alloc");
      p_free(q);

      /* C17 / DR 460 (glibc, musl, C mimalloc, GNU coreutils `dd bs=24`):
         size need not be a multiple of alignment. */
      q = p_aligned_alloc(a, n);
      if (n != 0 && q == NULL) die("aligned_alloc (non-multiple)");
      if (q != NULL) check_block(q, n, a, "aligned_alloc (non-multiple)");
      p_free(q);
    }
  }

  /* aligned_alloc: invalid alignment (0 or non-power-of-two) returns NULL. */
  {
    if (p_aligned_alloc(0, 64) != NULL) die("aligned_alloc(0, 64)");
    if (p_aligned_alloc(24, 24) != NULL) die("aligned_alloc(24, 24)");
    void* dd_buf = p_aligned_alloc(page, 24);
    check_block(dd_buf, 24, page, "aligned_alloc(page, 24)");
    p_free(dd_buf);
  }

  /* posix_memalign: EINVAL for a non power of two, *p untouched. */
  {
    void* sentinel = (void*)0x1;
    void* q = sentinel;
    if (p_posix_memalign(&q, 24, 64) != EINVAL) die("posix_memalign(24) != EINVAL");
    if (q != sentinel) die("posix_memalign modified *p on error");
    q = sentinel;
    if (p_posix_memalign(&q, sizeof(void*) / 2, 64) != EINVAL) die("posix_memalign(<ptr) != EINVAL");
    if (q != sentinel) die("posix_memalign modified *p on error");
  }

  /* malloc_good_size: >= request and monotone; an allocation of good_size(n)
     fits in the block chosen for n. */
  {
    size_t prev = 0;
    for (size_t n = 0; n <= (1u << 22); n = n < 1024 ? n + 1 : n + n / 7 + 1) {
      size_t g = p_good(n);
      if (g < n) die("malloc_good_size < n");
      if (g < prev) {
        fprintf(stderr, "aliases failed: malloc_good_size(%zu)=%zu < %zu\n", n, g, prev);
        abort();
      }
      prev = g;
      if (n % 97 == 0) {
        void* p = p_malloc(g);
        check_block(p, g, 0, "malloc(good_size)");
        p_free(p);
      }
    }
  }

  p_free(NULL);
  p_cfree(NULL);
  printf("aliases ok\n");
  return 0;
}
