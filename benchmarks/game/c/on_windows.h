/* What the C programs of the Benchmarks Game expect of Linux, for Windows (MinGW). The
 * runner includes it before each of them; the programs themselves are not changed.
 *
 * - Standard input and output carry bytes. By default Windows changes line ends, which
 *   costs time and breaks pictures.
 * - A few functions of POSIX that MinGW does not have.
 * - `long` has 4 bytes on Windows. One program counts on 8 (`LONG_IS_64`). */
#ifndef ON_WINDOWS_H
#define ON_WINDOWS_H
#include <fcntl.h>
#include <io.h>
#include <malloc.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

__attribute__((constructor)) static void bytes_as_they_are(void) {
  _setmode(0, _O_BINARY);
  _setmode(1, _O_BINARY);
}

#define _SC_NPROCESSORS_ONLN 84
#define _SC_NPROCESSORS_CONF 83
#define _SC_PAGESIZE 30
__declspec(dllimport) unsigned long __stdcall GetActiveProcessorCount(unsigned short);
static inline long sysconf(int name) {
  return name == _SC_PAGESIZE ? 4096 : (long)GetActiveProcessorCount(0xFFFF);
}
/* The programs ask for 16 at most, which `malloc` gives anyway, and call `free`. */
static inline void *memalign(size_t align, size_t size) {
  return align <= 16 ? malloc(size) : NULL;
}
static inline int posix_memalign(void **out, size_t align, size_t size) {
  *out = memalign(align, size);
  return *out ? 0 : 12;
}
static inline void setlinebuf(FILE *f) { (void)f; }
static inline void *memrchr(const void *from, int c, size_t n) {
  const unsigned char *p = (const unsigned char *)from + n;
  while (n--)
    if (*--p == (unsigned char)c)
      return (void *)p;
  return NULL;
}
#ifdef LONG_IS_64
#include <emmintrin.h>
#define long long long
#endif
#endif
