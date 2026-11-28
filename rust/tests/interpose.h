/* Shared helper for preload smokes: resolve allocator entry points and, on
   Linux with `MI_INTERPOSE_SO` set, require that the global (`RTLD_DEFAULT`)
   binding of each one is defined *in that file* (checked with `dladdr`; a
   handle lookup alone would also search the DSO's libc dependency). A DSO
   that links but does not interpose (hidden symbol, missing alias, libc
   wins) fails. Without `MI_INTERPOSE_SO` symbols resolve through
   `RTLD_DEFAULT` and the identity check is skipped. */
#ifndef MI_TEST_INTERPOSE_H
#define MI_TEST_INTERPOSE_H

#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <dlfcn.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifdef __cplusplus
extern "C" {
#endif

static const char* mi_interpose_path(void) {
  static char path[PATH_MAX];
  static int done = 0;
  if (!done) {
    const char* so = getenv("MI_INTERPOSE_SO");
    done = 1;
    if (so != NULL && so[0] != 0) {
      if (realpath(so, path) == NULL) {
        fprintf(stderr, "interpose: realpath(%s) failed\n", so);
        abort();
      }
    }
  }
  return path[0] != 0 ? path : NULL;
}

/* Address of the globally bound `name`; aborts if it is unresolved or (Linux,
   `MI_INTERPOSE_SO` set) if it is not defined by that file. */
static void* mi_interposed(const char* name) {
  void* global = dlsym(RTLD_DEFAULT, name);
  if (global == NULL) {
    fprintf(stderr, "interpose: %s unresolved\n", name);
    abort();
  }
#if defined(__linux__)
  const char* want = mi_interpose_path();
  if (want != NULL) {
    Dl_info info;
    char got[PATH_MAX];
    memset(&info, 0, sizeof(info));
    if (dladdr(global, &info) == 0 || info.dli_fname == NULL ||
        realpath(info.dli_fname, got) == NULL || strcmp(got, want) != 0) {
      fprintf(stderr, "interpose: %s binds to %s, expected %s\n", name,
              (info.dli_fname != NULL ? info.dli_fname : "?"), want);
      abort();
    }
  }
#endif
  return global;
}

#ifdef __cplusplus
}
#endif

#endif
