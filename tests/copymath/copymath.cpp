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

    std::puts(failed ? "copymath: FAILED" : "copymath: ok");
    return failed != 0;
}
