// SPDX-License-Identifier: LGPL-3.0-or-later
/* Extents of copies, free of D3D12 and wire types (host test: tests/copymath). */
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

} // namespace copy_math
