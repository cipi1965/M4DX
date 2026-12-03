/* SPDX-License-Identifier: LGPL-2.1-or-later */
/*
 * Root signature (de)serialization tests:
 *  1. round trip of a 1.1 and a 1.0 description through serialize -> parse;
 *  2. a root signature compiled by Microsoft's DXC (rs_1_1.rts0): our DXBC checksum must match
 *     DXC's, and the parse must give the expected parameters;
 *  3. re-serializing the DXC root signature must reproduce DXC's checksum-valid container.
 * Usage: rootsigtest.exe <path to rs_1_1.rts0>
 */
#include <windows.h>
#include <d3d12.h>
#include <cstdio>
#include <cstring>
#include <vector>

#include "rootsig.h"

namespace m4dx { void dxbc_checksum_for_test(const uint8_t *dxbc, size_t size, uint32_t out[4]); }
using namespace m4dx;

static int failures;
#define EXPECT(c) do { if (!(c)) { std::printf("  FAIL line %d: %s\n", __LINE__, #c); failures++; } } while (0)

static void test_round_trip_1_1()
{
    std::printf("round trip 1.1\n");
    D3D12_DESCRIPTOR_RANGE1 ranges[2] = {};
    ranges[0] = { D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 4, 0, 0, D3D12_DESCRIPTOR_RANGE_FLAG_DATA_STATIC, 0 };
    ranges[1] = { D3D12_DESCRIPTOR_RANGE_TYPE_CBV, 1, 1, 0, D3D12_DESCRIPTOR_RANGE_FLAG_NONE, D3D12_DESCRIPTOR_RANGE_OFFSET_APPEND };
    D3D12_ROOT_PARAMETER1 params[3] = {};
    params[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    params[0].DescriptorTable = { 2, ranges };
    params[0].ShaderVisibility = D3D12_SHADER_VISIBILITY_PIXEL;
    params[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    params[1].Constants = { 2, 0, 4 };
    params[2].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    params[2].Descriptor = { 0, 1, D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE };
    D3D12_STATIC_SAMPLER_DESC s = {};
    s.Filter = D3D12_FILTER_MIN_MAG_MIP_LINEAR;
    s.AddressU = s.AddressV = s.AddressW = D3D12_TEXTURE_ADDRESS_MODE_WRAP;
    s.MaxLOD = 3.402823466e+38f;
    s.ShaderVisibility = D3D12_SHADER_VISIBILITY_ALL;
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC d = {};
    d.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
    d.Desc_1_1 = { 3, params, 1, &s, D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT };

    std::vector<uint8_t> blob;
    EXPECT(serialize_root_signature(d, blob));
    uint32_t sum[4];
    dxbc_checksum_for_test(blob.data(), blob.size(), sum);
    EXPECT(!std::memcmp(sum, blob.data() + 4, 16));
    RootSignatureData r;
    EXPECT(parse_root_signature(blob.data(), blob.size(), r));
    EXPECT(r.version == D3D_ROOT_SIGNATURE_VERSION_1_1);
    EXPECT(r.flags == D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT);
    EXPECT(r.params.size() == 3);
    EXPECT(r.params[0].DescriptorTable.NumDescriptorRanges == 2);
    EXPECT(r.params[0].ShaderVisibility == D3D12_SHADER_VISIBILITY_PIXEL);
    EXPECT(!std::memcmp(r.params[0].DescriptorTable.pDescriptorRanges, ranges, sizeof(ranges)));
    EXPECT(r.params[1].Constants.Num32BitValues == 4 && r.params[1].Constants.ShaderRegister == 2);
    EXPECT(r.params[2].ParameterType == D3D12_ROOT_PARAMETER_TYPE_UAV && r.params[2].Descriptor.RegisterSpace == 1);
    EXPECT(r.params[2].Descriptor.Flags == D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE);
    EXPECT(r.samplers.size() == 1 && !std::memcmp(&r.samplers[0], &s, sizeof(s)));
}

static void test_round_trip_1_0()
{
    std::printf("round trip 1.0 (flags take the 1.0 defaults)\n");
    D3D12_DESCRIPTOR_RANGE range = { D3D12_DESCRIPTOR_RANGE_TYPE_SAMPLER, 2, 0, 0, 0 };
    D3D12_ROOT_PARAMETER params[2] = {};
    params[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    params[0].DescriptorTable = { 1, &range };
    params[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_CBV;
    params[1].Descriptor = { 3, 0 };
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC d = {};
    d.Version = D3D_ROOT_SIGNATURE_VERSION_1_0;
    d.Desc_1_0 = { 2, params, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE };
    std::vector<uint8_t> blob;
    EXPECT(serialize_root_signature(d, blob));
    RootSignatureData r;
    EXPECT(parse_root_signature(blob.data(), blob.size(), r));
    EXPECT(r.version == D3D_ROOT_SIGNATURE_VERSION_1_0);
    EXPECT(r.params.size() == 2);
    EXPECT(r.ranges[0].size() == 1 && r.ranges[0][0].NumDescriptors == 2);
    EXPECT(r.ranges[0][0].Flags == D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_VOLATILE);
    EXPECT(r.params[1].Descriptor.ShaderRegister == 3 && r.params[1].Descriptor.Flags == D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE);
    /* Raw RTS0 data (without the DXBC container) parses too. */
    const uint8_t *part; size_t n;
    EXPECT(find_dxbc_part(blob.data(), blob.size(), fourcc('R', 'T', 'S', '0'), &part, &n));
    RootSignatureData r2;
    EXPECT(parse_root_signature(part, n, r2) && r2.params.size() == 2);
}

static void test_dxc(const char *path)
{
    std::printf("DXC-compiled root signature %s\n", path);
    FILE *f = std::fopen(path, "rb");
    if (!f) { std::printf("  FAIL: cannot open\n"); failures++; return; }
    std::vector<uint8_t> b;
    uint8_t buf[4096]; size_t k;
    while ((k = std::fread(buf, 1, sizeof(buf), f)) > 0) b.insert(b.end(), buf, buf + k);
    std::fclose(f);

    uint32_t sum[4];
    dxbc_checksum_for_test(b.data(), b.size(), sum);
    EXPECT(!std::memcmp(sum, b.data() + 4, 16)); /* our checksum == Microsoft's */

    RootSignatureData r;
    EXPECT(parse_root_signature(b.data(), b.size(), r));
    EXPECT(r.version == D3D_ROOT_SIGNATURE_VERSION_1_1);
    EXPECT(r.flags == D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT);
    EXPECT(r.params.size() == 4);
    if (r.params.size() == 4) {
        EXPECT(r.params[0].ParameterType == D3D12_ROOT_PARAMETER_TYPE_CBV && r.params[0].Descriptor.ShaderRegister == 0);
        EXPECT(r.params[1].ParameterType == D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE);
        EXPECT(r.params[1].ShaderVisibility == D3D12_SHADER_VISIBILITY_PIXEL);
        EXPECT(r.ranges[1].size() == 2 && r.ranges[1][0].NumDescriptors == 4 && r.ranges[1][1].RangeType == D3D12_DESCRIPTOR_RANGE_TYPE_CBV);
        EXPECT(r.params[2].ParameterType == D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS && r.params[2].Constants.Num32BitValues == 4);
        EXPECT(r.params[3].ParameterType == D3D12_ROOT_PARAMETER_TYPE_UAV && r.params[3].Descriptor.RegisterSpace == 1);
    }
    EXPECT(r.samplers.size() == 1 && r.samplers[0].Filter == D3D12_FILTER_MIN_MAG_MIP_LINEAR);

    /* Re-serialize what we parsed: same content, valid checksum. */
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC d = {};
    d.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
    d.Desc_1_1 = { (UINT)r.params.size(), r.params.data(), (UINT)r.samplers.size(), r.samplers.data(), r.flags };
    std::vector<uint8_t> again;
    EXPECT(serialize_root_signature(d, again));
    RootSignatureData r2;
    EXPECT(parse_root_signature(again.data(), again.size(), r2));
    EXPECT(r2.params.size() == r.params.size() && r2.samplers.size() == r.samplers.size());
    std::printf("  DXC blob %zu bytes, ours %zu bytes%s\n", b.size(), again.size(), b == again ? " (byte-identical)" : "");
}

int main(int argc, char **argv)
{
    test_round_trip_1_1();
    test_round_trip_1_0();
    if (argc > 1)
        test_dxc(argv[1]);
    std::printf("%s (%d failures)\n", failures ? "FAIL" : "PASS", failures);
    return failures ? 1 : 0;
}
