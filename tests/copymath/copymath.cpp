// SPDX-License-Identifier: LGPL-3.0-or-later
/* Host test of src/d3d12/copy_math.h, no GPU:
 *   clang++ -std=c++17 -Isrc/d3d12 tests/copymath/copymath.cpp -o /tmp/copymath && /tmp/copymath */
#include "copy_math.h"
#include <cstdio>
using namespace copy_math;

static int failed;
#define CHECK(x) do { if (!(x)) { std::printf("FAILED line %d: %s\n", __LINE__, #x); failed++; } } while (0)

int main()
{
    /* A 256 wide texture into an atlas footprint 1024 wide; the footprint of its own size; small BC mips. */
    CHECK(whole_extent(1024, 256, 0, 1) == 256);
    CHECK(whole_extent(256, 256, 0, 1) == 256);
    CHECK(whole_extent(64, 256, 3, 1) == 32);
    CHECK(whole_extent(4, 256, 7, 4) == 4);
    CHECK(whole_extent(8, 6, 0, 4) == 8);
    CHECK(whole_extent(1, 1, 5, 1) == 1);

    Rect r = { -5, -2, 5, 3 };
    CHECK(clip_low(r) && r.left == 0 && r.top == 0 && r.right == 5 && r.bottom == 3);
    r = { -5, 0, 0, 4 };
    CHECK(!clip_low(r));

    uint64_t o = 0, n = 0;
    CHECK(buffer_span(64, 4, { 2, 0, 5, 1 }, &o, &n) && o == 8 && n == 12);
    CHECK(buffer_span(64, 16, { 1, 0, 100, 1 }, &o, &n) && o == 16 && n == 48);
    CHECK(buffer_span(64, 4, { -3, -1, 2, 1 }, &o, &n) && o == 0 && n == 8);
    CHECK(!buffer_span(64, 4, { 16, 0, 20, 1 }, &o, &n)); /* past the view */
    CHECK(!buffer_span(64, 4, { 0, 1, 4, 2 }, &o, &n));   /* row 1 */
    CHECK(!buffer_span(64, 4, { 3, 0, 3, 1 }, &o, &n));
    std::puts(failed ? "copymath: FAILED" : "copymath: ok");
    return failed != 0;
}
