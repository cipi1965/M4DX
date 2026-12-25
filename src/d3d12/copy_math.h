// SPDX-License-Identifier: LGPL-3.0-or-later
/* Extents of copies and UAV clears, free of D3D12 and wire types (host test: tests/copymath). */
#pragma once
#include <algorithm>
#include <cstdint>

namespace copy_math {

/* One dimension of a texture -> buffer copy without a box: the source is the whole subresource, in whole
 * blocks, however much larger the footprint is (a footprint can describe an atlas that the copy fills in part). */
inline uint32_t whole_extent(uint32_t footprint, uint64_t size, uint32_t mip, uint32_t block)
{
    uint64_t n = std::max<uint64_t>(1, size >> mip);
    n = (n + block - 1) / block * block;
    return (uint32_t)std::min<uint64_t>(footprint, n);
}

/* A clear rect with its negative part cut off (not moved to 0). False: nothing left. */
struct Rect { int32_t left, top, right, bottom; };
inline bool clip_low(Rect &r)
{
    r.left = std::max(r.left, 0);
    r.top = std::max(r.top, 0);
    return r.right > r.left && r.bottom > r.top;
}

/* The bytes of a buffer view of `size` bytes that a clear rect covers: left/right count elements, and a
 * buffer has row 0 only. False: none. */
inline bool buffer_span(uint64_t size, uint32_t elem, Rect r, uint64_t *offset, uint64_t *bytes)
{
    if (!elem || !clip_low(r) || r.top > 0)
        return false;
    uint64_t n = size / elem, l = std::min<uint64_t>((uint32_t)r.left, n), e = std::min<uint64_t>((uint32_t)r.right, n);
    *offset = l * elem;
    *bytes = (e - l) * elem;
    return e > l;
}

} // namespace copy_math
