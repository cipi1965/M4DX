// SPDX-License-Identifier: LGPL-3.0-or-later
/* Host test of src/d3d12/input_layout.h, no GPU:
 *   clang++ -std=c++17 -Isrc/d3d12 tests/inputlayout/inputlayout.cpp -o /tmp/inputlayout && /tmp/inputlayout */
#include "input_layout.h"
#include <cstdio>
#include <vector>

static int failed;

/* The offsets of elements that all say D3D12_APPEND_ALIGNED_ELEMENT, in one slot. */
static void check(const char *what, const std::vector<uint32_t> &formats, const std::vector<uint32_t> &want)
{
    uint32_t end = 0;
    for (size_t i = 0; i < formats.size(); i++) {
        uint32_t at = input_layout::append_offset(end, formats[i]);
        if (at != want[i]) {
            std::printf("FAILED %s: element %zu at %u, should be %u\n", what, i, at, want[i]);
            failed++;
        }
        end = at + input_layout::element_size(formats[i]);
    }
}

int main()
{
    check("float3, float3, float2", { 6, 6, 16 }, { 0, 12, 24 });
    check("R16G16B16A16_SINT, R32_FLOAT", { 14, 41 }, { 0, 8 });
    check("R16_FLOAT, R16_FLOAT, R32_FLOAT", { 54, 54, 41 }, { 0, 2, 4 });
    check("R8G8_UNORM, R8G8_UNORM", { 49, 49 }, { 0, 2 });
    check("R8_UINT x 3, R16_UINT, R32_FLOAT", { 62, 62, 62, 57, 41 }, { 0, 1, 2, 4, 8 });
    check("R8G8B8A8_UNORM, R16_UINT, R32G32_FLOAT", { 28, 57, 16 }, { 0, 4, 8 });
    std::puts(failed ? "inputlayout: FAILED" : "inputlayout: ok");
    return failed != 0;
}
