/* C++ ABI smoke test: STL allocator, throwing / nothrow / aligned / sized
   operator new and delete, throwing new_handler. Run linked and under
   LD_PRELOAD (`MI_INTERPOSE_SO`: Itanium operators must bind to that DSO). */
#if defined(__GNUC__) && !defined(__clang__)
#pragma GCC diagnostic ignored "-Walloc-size-larger-than="
#endif
#include <atomic>
#include <cstddef>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <new>
#include <thread>
#include <vector>
#include "mimalloc.h"
#if defined(__linux__)
#include "interpose.h"
#endif

static int fails;

static void die(const char* msg) {
  std::fprintf(stderr, "cxx test failed: %s\n", msg);
  fails++;
}

static const size_t kHuge = static_cast<size_t>(-1) / 2;

static void check_ours(void* p, size_t n, size_t align, const char* what) {
  if (p == nullptr) {
    die(what);
    return;
  }
  if (align != 0 && (reinterpret_cast<uintptr_t>(p) % align) != 0) die(what);
  if (!mi_is_in_heap_region(p) || mi_usable_size(p) < n) die(what);
  static_cast<unsigned char*>(p)[0] = 1;
  if (n > 0) static_cast<unsigned char*>(p)[n - 1] = 2;
}

struct alignas(64) Over {
  unsigned char b[64];
};

struct Obj {
  static int live;
  long v;
  Obj() : v(42) { live++; }
  ~Obj() { live--; }
};
int Obj::live = 0;

static void operators() {
#if defined(__linux__) && (SIZE_MAX == UINT64_MAX)
  if (std::getenv("MI_INTERPOSE_SO") != nullptr) {
    static const char* const names[] = {
        "_Znwm", "_Znam", "_ZnwmRKSt9nothrow_t", "_ZnamRKSt9nothrow_t",
        "_ZnwmSt11align_val_t", "_ZnamSt11align_val_t",
        "_ZnwmSt11align_val_tRKSt9nothrow_t", "_ZnamSt11align_val_tRKSt9nothrow_t",
        "_ZdlPv", "_ZdaPv", "_ZdlPvm", "_ZdaPvm", "_ZdlPvRKSt9nothrow_t",
        "_ZdaPvRKSt9nothrow_t", "_ZdlPvSt11align_val_t", "_ZdaPvSt11align_val_t",
        "_ZdlPvmSt11align_val_t", "_ZdaPvmSt11align_val_t",
        "_ZdlPvSt11align_val_tRKSt9nothrow_t", "_ZdaPvSt11align_val_tRKSt9nothrow_t",
    };
    for (const char* n : names) (void)mi_interposed(n);
  }
#endif

  /* Throwing scalar / array new with matching (and sized) delete. */
  for (size_t n : {size_t(0), size_t(1), size_t(24), size_t(4096), size_t(1) << 20}) {
    void* p = ::operator new(n);
    check_ours(p, n, n >= 16 ? 16 : 0, "operator new");
    ::operator delete(p);
    p = ::operator new(n);
    check_ours(p, n, 0, "operator new (sized delete)");
    ::operator delete(p, n);
    p = ::operator new[](n);
    check_ours(p, n, 0, "operator new[]");
    ::operator delete[](p);
    p = ::operator new[](n);
    check_ours(p, n, 0, "operator new[] (sized delete[])");
    ::operator delete[](p, n);
    p = ::operator new(n, std::nothrow);
    check_ours(p, n, 0, "operator new nothrow");
    ::operator delete(p, std::nothrow);
    p = ::operator new[](n, std::nothrow);
    check_ours(p, n, 0, "operator new[] nothrow");
    ::operator delete[](p, std::nothrow);
  }

  /* Aligned throwing / nothrow, plain and sized aligned delete. */
  for (size_t al : {size_t(16), size_t(64), size_t(256), size_t(4096), size_t(65536)}) {
    std::align_val_t a{al};
    void* p = ::operator new(100, a);
    check_ours(p, 100, al, "aligned new");
    ::operator delete(p, a);
    p = ::operator new(100, a);
    check_ours(p, 100, al, "aligned new (sized delete)");
    ::operator delete(p, 100, a);
    p = ::operator new[](300, a);
    check_ours(p, 300, al, "aligned new[]");
    ::operator delete[](p, a);
    p = ::operator new[](300, a);
    check_ours(p, 300, al, "aligned new[] (sized delete[])");
    ::operator delete[](p, 300, a);
    p = ::operator new(100, a, std::nothrow);
    check_ours(p, 100, al, "aligned new nothrow");
    ::operator delete(p, a, std::nothrow);
    p = ::operator new[](100, a, std::nothrow);
    check_ours(p, 100, al, "aligned new[] nothrow");
    ::operator delete[](p, a, std::nothrow);
  }

  /* Expression forms: the compiler picks sized / aligned delete. */
  {
    Over* o = new Over;
    check_ours(o, sizeof(Over), alignof(Over), "new Over");
    delete o;
    Over* oa = new Over[3];
    check_ours(oa, 3 * sizeof(Over), alignof(Over), "new Over[]");
    delete[] oa;
    Obj* x = new Obj[5];
    if (Obj::live != 5 || x[4].v != 42) die("new Obj[]");
    delete[] x;
    if (Obj::live != 0) die("delete[] Obj");
    long* l = new long(7);
    check_ours(l, sizeof(long), alignof(long), "new long");
    delete l;
  }

  /* align_val_t(0) is not a valid alignment; the result must still be
     defined: null, or a usable, fundamentally aligned block that the
     aligned delete accepts. */
  {
    void* z = ::operator new(64, std::align_val_t(0), std::nothrow);
    if (z != nullptr) {
      check_ours(z, 64, alignof(std::max_align_t), "align_val_t(0)");
      ::operator delete(z, std::align_val_t(0), std::nothrow);
    }
    z = ::operator new[](64, std::align_val_t(0), std::nothrow);
    if (z != nullptr) {
      check_ours(z, 64, alignof(std::max_align_t), "align_val_t(0) []");
      ::operator delete[](z, std::align_val_t(0));
    }
  }

  /* Null delete is a no-op for every form. */
  ::operator delete(nullptr);
  ::operator delete[](nullptr);
  ::operator delete(nullptr, std::nothrow);
  ::operator delete(nullptr, std::align_val_t(64));
  ::operator delete[](nullptr, std::align_val_t(64), std::nothrow);

  /* No new_handler: throwing forms raise bad_alloc, nothrow forms return null. */
  std::set_new_handler(nullptr);
  int thrown = 0;
  try {
    (void)::operator new(kHuge);
  } catch (const std::bad_alloc&) {
    thrown++;
  }
  try {
    (void)::operator new[](kHuge);
  } catch (const std::bad_alloc&) {
    thrown++;
  }
  try {
    (void)::operator new(kHuge, std::align_val_t(64));
  } catch (const std::bad_alloc&) {
    thrown++;
  }
  try {
    (void)::operator new[](kHuge, std::align_val_t(4096));
  } catch (const std::bad_alloc&) {
    thrown++;
  }
  if (thrown != 4) die("throwing operator new did not throw bad_alloc");
  if (::operator new(kHuge, std::nothrow) != nullptr) die("nothrow new huge");
  if (::operator new[](kHuge, std::nothrow) != nullptr) die("nothrow new[] huge");
  if (::operator new(kHuge, std::align_val_t(64), std::nothrow) != nullptr) die("nothrow aligned new huge");

  /* Throwing handler: propagates out of throwing new, never out of nothrow new. */
  std::set_new_handler([] { throw std::bad_alloc(); });
  thrown = 0;
  try {
    (void)::operator new(kHuge);
  } catch (const std::bad_alloc&) {
    thrown++;
  }
  try {
    (void)::operator new[](kHuge, std::align_val_t(64));
  } catch (const std::bad_alloc&) {
    thrown++;
  }
  if (thrown != 2) die("new_handler throw did not propagate");
  if (::operator new(kHuge, std::nothrow) != nullptr) die("nothrow new with handler");
  if (::operator new[](kHuge, std::align_val_t(64), std::nothrow) != nullptr) die("nothrow aligned new[] with handler");
  std::set_new_handler(nullptr);
}

int main() {
  mi_option_disable(mi_option_verbose);

  operators();

  {
    std::vector<int, mi_stl_allocator<int> > vec;
    vec.push_back(1);
    vec.push_back(2);
    vec.pop_back();
    if (vec.size() != 1 || vec[0] != 1) die("stl_allocator");
  }

  {
    mi_heap_t* h = mi_heap_new();
    if (h == NULL) die("heap_new");
    void* p = mi_heap_alloc_new(h, 64);
    if (p == NULL) die("heap_alloc_new");
    static_cast<char*>(p)[0] = 7;
    mi_heap_destroy(h);
  }

  {
    void* p = mi_new_nothrow(static_cast<size_t>(-1) / 2);
    if (p != NULL) die("new_nothrow huge");
  }

  {
    // KWin/LLVM: many compiler threads, first alloc is aligned nothrow new(4096, 16).
    const int n = 64;
    std::atomic<int> ready{0};
    std::atomic<int> go{0};
    std::atomic<int> ok{0};
    std::vector<std::thread> ts;
    ts.reserve(n);
    for (int i = 0; i < n; i++) {
      ts.emplace_back([&] {
        ready.fetch_add(1, std::memory_order_relaxed);
        while (go.load(std::memory_order_acquire) == 0) {
        }
        void* p = ::operator new(4096, std::align_val_t(16), std::nothrow);
        if (p == nullptr) {
          return;
        }
        static_cast<char*>(p)[0] = 1;
        static_cast<char*>(p)[4095] = 2;
        void* z = ::operator new(64, std::align_val_t(0), std::nothrow);
        ::operator delete(p, std::align_val_t(16), std::nothrow);
        if (z == nullptr) {
          return;
        }
        ::operator delete(z, std::align_val_t(16), std::nothrow);
        ok.fetch_add(1, std::memory_order_relaxed);
      });
    }
    while (ready.load(std::memory_order_relaxed) < n) {
    }
    go.store(1, std::memory_order_release);
    for (auto& t : ts) {
      t.join();
    }
    if (ok.load(std::memory_order_relaxed) != n) die("aligned nothrow first alloc");
  }

  std::set_new_handler([] { throw std::bad_alloc(); });
  try {
    (void)mi_new_n(static_cast<size_t>(-1) / 2, 4);
    die("new_n overflow did not throw");
  } catch (const std::bad_alloc&) {
    /* expected */
  }

  if (fails) return 1;
  std::printf("cxx ok\n");
  return 0;
}
