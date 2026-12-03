// SPDX-License-Identifier: LGPL-2.1-or-later
// Compiled with `dxc -T rootsig_1_1 -E RS` to test our RTS0 parser and DXBC checksum against Microsoft's.
#define RS "RootFlags(ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT), " \
           "CBV(b0), " \
           "DescriptorTable(SRV(t0, numDescriptors = 4), CBV(b1), visibility = SHADER_VISIBILITY_PIXEL), " \
           "RootConstants(num32BitConstants = 4, b2), " \
           "UAV(u0, space = 1), " \
           "StaticSampler(s0, filter = FILTER_MIN_MAG_MIP_LINEAR)"
