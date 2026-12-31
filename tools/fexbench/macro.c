/* SPDX-License-Identifier: LGPL-3.0-or-later */
/* Real programs as x86-64 code in memory: zstd, lz4 and sqlite. Prints "<test>\t<ns per operation>" like fexbench. */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "zstd.h"
#include "lz4.h"
#include "sqlite3.h"
static double now(void) { LARGE_INTEGER t, f; QueryPerformanceCounter(&t); QueryPerformanceFrequency(&f); return t.QuadPart * 1e9 / f.QuadPart; }
static void sql(sqlite3* db, const char* s) { char* e = 0; if (sqlite3_exec(db, s, 0, 0, &e)) { fprintf(stderr, "sqlite: %s\n", e); exit(2); } }
int main(int argc, char** argv) {
  int samples = argc > 1 ? atoi(argv[1]) : 3;
  size_t n = 4 << 20, cap = ZSTD_compressBound(n) + 65536; char *src = malloc(n), *dst = malloc(cap), *back = malloc(n);
  static const char* w[16] = {"position", "normal", "texture", "0.125", "index", "\n", " ", "material_", "vertex", "42", "shader", "{", "}", ", ", "float3", "light"};
  unsigned r = 1; size_t p = 0; while (p + 16 < n) { r = r * 1664525u + 1013904223u; const char* s = w[r >> 28]; size_t l = strlen(s); memcpy(src + p, s, l); p += l; if ((r >> 20 & 7) == 0) src[p++] = (char)(r >> 12); }
  memset(src + p, 0, n - p);
  for (int i = 0; i < samples; i++) {
    double a = now(); size_t c = ZSTD_compress(dst, cap, src, n, 3); double b = now(); printf("zstd3_compress\t%.4f\n", (b - a) / n);
    a = now(); for (int k = 0; k < 4; k++) if (ZSTD_decompress(back, n, dst, c) != n) return 3; b = now(); printf("zstd_decompress\t%.4f\n", (b - a) / n / 4);
    if (memcmp(src, back, n)) return 4;
    a = now(); int lc = LZ4_compress_default(src, dst, (int)n, (int)cap); b = now(); printf("lz4_compress\t%.4f\n", (b - a) / n);
    a = now(); for (int k = 0; k < 8; k++) if (LZ4_decompress_safe(dst, back, lc, (int)n) != (int)n) return 5; b = now(); printf("lz4_decompress\t%.4f\n", (b - a) / n / 8);
    if (memcmp(src, back, n)) return 6;
    sqlite3* db; if (sqlite3_open(":memory:", &db)) return 7;
    a = now(); sql(db, "create table t(id integer primary key, k int, name text);"
      "with recursive c(i) as (select 1 union all select i+1 from c where i<30000) insert into t select i, (i*7919)%10007, 'name'||(i%997) from c; create index tk on t(k);");
    b = now(); printf("sqlite_insert\t%.2f\n", (b - a) / 30000);
    a = now(); sql(db, "select count(*), sum(length(a.name)) from t a join t b on a.k=b.k where a.name like '%9%'; select name, count(*), avg(k) from t group by name order by 3 desc limit 10;"); b = now(); printf("sqlite_query\t%.2f\n", (b - a) / 30000);
    sqlite3_close(db); fflush(stdout);
  }
  return 0;
}
