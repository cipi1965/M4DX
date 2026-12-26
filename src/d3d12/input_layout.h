/* SPDX-License-Identifier: LGPL-3.0-or-later */
/* Input-layout arithmetic, free of D3D12 headers so that the host can test it (tests/inputlayout). */
#pragma once
#include <cstdint>

namespace input_layout {

/* Bytes of one vertex element, by DXGI_FORMAT number. */
inline uint32_t element_size(uint32_t f)
{
    if (f >= 1 && f <= 4) return 16;                                /* R32G32B32A32 */
    if (f >= 5 && f <= 8) return 12;                                /* R32G32B32 */
    if (f >= 9 && f <= 22) return 8;                                /* R16G16B16A16, R32G32, R32G8X24 */
    if ((f >= 48 && f <= 59) || f == 85 || f == 86 || f == 115) return 2; /* R8G8, R16, B5G6R5, B5G5R5A1, B4G4R4A4 */
    if (f >= 60 && f <= 65) return 1;                               /* R8, A8 */
    return 4;
}

/* The offset D3D12_APPEND_ALIGNED_ELEMENT stands for: right after the slot's previous element (which ends at `end`), aligned
 * to the element's size, to 4 bytes at most (as vkd3d-proton and DXVK do). */
inline uint32_t append_offset(uint32_t end, uint32_t format)
{
    uint32_t size = element_size(format), a = size < 4 ? size : 4;
    return (end + a - 1) / a * a;
}

} // namespace input_layout
