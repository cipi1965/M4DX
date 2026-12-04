/* SPDX-License-Identifier: LGPL-3.0-or-later */
/* D3D12 root signature (de)serialization, see rootsig.h. */
#include "rootsig.h"

#include <cstring>

namespace m4dx {

/* ------------------------------------------------------------------ DXBC container + checksum */

namespace {

struct Md5 {
    uint32_t buf[4] = { 0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476 };
    uint32_t bits = 0;      /* low 32 bits of the message length in bits */
    uint8_t in[64] = {};
};

inline uint32_t rol(uint32_t x, int c) { return (x << c) | (x >> (32 - c)); }

void md5_transform(uint32_t buf[4], const uint32_t in[16])
{
    static const uint32_t K[64] = {
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
        0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
        0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
        0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
        0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
        0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
        0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391 };
    static const int S[64] = { 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
                               5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20,
                               4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
                               6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21 };
    uint32_t a = buf[0], b = buf[1], c = buf[2], d = buf[3];
    for (int i = 0; i < 64; i++) {
        uint32_t f;
        int g;
        if (i < 16) { f = (b & c) | (~b & d); g = i; }
        else if (i < 32) { f = (d & b) | (~d & c); g = (5 * i + 1) % 16; }
        else if (i < 48) { f = b ^ c ^ d; g = (3 * i + 5) % 16; }
        else { f = c ^ (b | ~d); g = (7 * i) % 16; }
        uint32_t t = d;
        d = c;
        c = b;
        b = b + rol(a + f + K[i] + in[g], S[i]);
        a = t;
    }
    buf[0] += a; buf[1] += b; buf[2] += c; buf[3] += d;
}

void md5_update(Md5 &ctx, const uint8_t *data, size_t len)
{
    size_t have = (ctx.bits >> 3) & 0x3f;
    ctx.bits += (uint32_t)(len << 3);
    while (len) {
        size_t n = 64 - have < len ? 64 - have : len;
        std::memcpy(ctx.in + have, data, n);
        have += n; data += n; len -= n;
        if (have == 64) {
            uint32_t w[16];
            std::memcpy(w, ctx.in, 64);
            md5_transform(ctx.buf, w);
            have = 0;
        }
    }
}

/* DXBC's MD5 variant: the bit length goes at the *start* of the last block, and
 * (bits >> 2 | 1) at its end. */
void dxbc_checksum(const uint8_t *dxbc, size_t size, uint32_t out[4])
{
    Md5 ctx;
    md5_update(ctx, dxbc + 20, size - 20);
    uint32_t count = (ctx.bits >> 3) & 0x3f;
    uint8_t *p = ctx.in + count;
    *p++ = 0x80;
    ++count;
    uint32_t padding = 64 - count;
    uint32_t w[16];
    if (padding < 8) {
        std::memset(p, 0, padding);
        std::memcpy(w, ctx.in, 64);
        md5_transform(ctx.buf, w);
        std::memset(ctx.in, 0, 64); /* the length block: native zeroes it all (bytes 56-59 included) */
    } else {
        std::memmove(&ctx.in[4], ctx.in, count);
        std::memset(p + 4, 0, padding - 4);
    }
    uint32_t len = ctx.bits;
    std::memcpy(&ctx.in[0], &len, 4);
    len = ctx.bits >> 2 | 1;
    std::memcpy(&ctx.in[60], &len, 4);
    std::memcpy(w, ctx.in, 64);
    md5_transform(ctx.buf, w);
    std::memcpy(out, ctx.buf, 16);
}

inline uint32_t rd32(const uint8_t *base, size_t off) { uint32_t v; std::memcpy(&v, base + off, 4); return v; }
inline void wr32(std::vector<uint8_t> &v, uint32_t x)
{
    size_t at = v.size();
    v.resize(at + 4);
    std::memcpy(v.data() + at, &x, 4);
}
inline void wr32_at(std::vector<uint8_t> &v, size_t at, uint32_t x) { std::memcpy(v.data() + at, &x, 4); }

} // namespace

bool find_dxbc_part(const void *data, size_t size, uint32_t cc, const uint8_t **part, size_t *part_size)
{
    auto *b = static_cast<const uint8_t *>(data);
    if (size < 32 || std::memcmp(b, "DXBC", 4))
        return false;
    uint32_t total = rd32(b, 24), count = rd32(b, 28);
    if (total > size || 32 + (size_t)count * 4 > size)
        return false;
    for (uint32_t i = 0; i < count; i++) {
        uint32_t off = rd32(b, 32 + i * 4);
        if ((size_t)off + 8 > size)
            return false;
        uint32_t psize = rd32(b, off + 4);
        if ((size_t)off + 8 + psize > size)
            return false;
        if (rd32(b, off) == cc) {
            *part = b + off + 8;
            *part_size = psize;
            return true;
        }
    }
    return false;
}

/* ------------------------------------------------------------------ RootSignatureData */

void RootSignatureData::relink()
{
    for (size_t i = 0; i < params.size(); i++) {
        if (params[i].ParameterType == D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE) {
            params[i].DescriptorTable.NumDescriptorRanges = (UINT)ranges[i].size();
            params[i].DescriptorTable.pDescriptorRanges = ranges[i].data();
        }
    }
}

/* ------------------------------------------------------------------ parse */

bool parse_root_signature(const void *data, size_t size, RootSignatureData &out)
{
    const uint8_t *rs = static_cast<const uint8_t *>(data);
    size_t n = size;
    if (n >= 4 && !std::memcmp(rs, "DXBC", 4) && !find_dxbc_part(data, size, fourcc('R', 'T', 'S', '0'), &rs, &n))
        return false;
    auto ok = [&](size_t off, size_t len) { return off <= n && len <= n - off; };
    if (!ok(0, 24))
        return false;
    uint32_t version = rd32(rs, 0), nparams = rd32(rs, 4), params_off = rd32(rs, 8);
    uint32_t nsamplers = rd32(rs, 12), samplers_off = rd32(rs, 16), flags = rd32(rs, 20);
    if (version < D3D_ROOT_SIGNATURE_VERSION_1_0 || version > 3 /* 1.2 */)
        return false;
    const bool v10 = version == D3D_ROOT_SIGNATURE_VERSION_1_0;
    out = {};
    out.version = (D3D_ROOT_SIGNATURE_VERSION)version;
    out.flags = (D3D12_ROOT_SIGNATURE_FLAGS)flags;
    if (!ok(params_off, (size_t)nparams * 12))
        return false;
    out.params.resize(nparams);
    out.ranges.resize(nparams);
    for (uint32_t i = 0; i < nparams; i++) {
        size_t h = params_off + i * 12;
        auto &p = out.params[i];
        p = {};
        p.ParameterType = (D3D12_ROOT_PARAMETER_TYPE)rd32(rs, h);
        p.ShaderVisibility = (D3D12_SHADER_VISIBILITY)rd32(rs, h + 4);
        uint32_t off = rd32(rs, h + 8);
        switch (p.ParameterType) {
        case D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE: {
            if (!ok(off, 8))
                return false;
            uint32_t nranges = rd32(rs, off), ranges_off = rd32(rs, off + 4);
            size_t rsize = v10 ? 20 : 24;
            if (!ok(ranges_off, (size_t)nranges * rsize))
                return false;
            for (uint32_t r = 0; r < nranges; r++) {
                size_t o = ranges_off + r * rsize;
                D3D12_DESCRIPTOR_RANGE1 d = {};
                d.RangeType = (D3D12_DESCRIPTOR_RANGE_TYPE)rd32(rs, o);
                d.NumDescriptors = rd32(rs, o + 4);
                d.BaseShaderRegister = rd32(rs, o + 8);
                d.RegisterSpace = rd32(rs, o + 12);
                if (v10) {
                    /* 1.0 semantics expressed as 1.1 flags (as d3dx12's version conversion does). */
                    d.Flags = d.RangeType == D3D12_DESCRIPTOR_RANGE_TYPE_SAMPLER
                                  ? D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_VOLATILE
                                  : D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_VOLATILE | D3D12_DESCRIPTOR_RANGE_FLAG_DATA_VOLATILE;
                    d.OffsetInDescriptorsFromTableStart = rd32(rs, o + 16);
                } else {
                    d.Flags = (D3D12_DESCRIPTOR_RANGE_FLAGS)rd32(rs, o + 16);
                    d.OffsetInDescriptorsFromTableStart = rd32(rs, o + 20);
                }
                out.ranges[i].push_back(d);
            }
            break;
        }
        case D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS:
            if (!ok(off, 12))
                return false;
            p.Constants.ShaderRegister = rd32(rs, off);
            p.Constants.RegisterSpace = rd32(rs, off + 4);
            p.Constants.Num32BitValues = rd32(rs, off + 8);
            break;
        case D3D12_ROOT_PARAMETER_TYPE_CBV:
        case D3D12_ROOT_PARAMETER_TYPE_SRV:
        case D3D12_ROOT_PARAMETER_TYPE_UAV:
            if (!ok(off, v10 ? 8 : 12))
                return false;
            p.Descriptor.ShaderRegister = rd32(rs, off);
            p.Descriptor.RegisterSpace = rd32(rs, off + 4);
            p.Descriptor.Flags = v10 ? D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE : (D3D12_ROOT_DESCRIPTOR_FLAGS)rd32(rs, off + 8);
            break;
        default:
            return false;
        }
    }
    size_t ssize = version >= 3 ? 56 : 52;
    if (!ok(samplers_off, (size_t)nsamplers * ssize))
        return false;
    out.samplers.resize(nsamplers);
    out.sampler_flags.assign(nsamplers, 0);
    for (uint32_t i = 0; i < nsamplers; i++) {
        size_t o = samplers_off + i * ssize;
        std::memcpy(&out.samplers[i], rs + o, sizeof(D3D12_STATIC_SAMPLER_DESC)); /* 52 bytes, same layout */
        if (version >= 3)
            out.sampler_flags[i] = rd32(rs, o + 52);
    }
    out.relink();
    return true;
}

/* ------------------------------------------------------------------ serialize */

static_assert(sizeof(D3D12_STATIC_SAMPLER_DESC) == 52, "static sampler layout");

bool serialize_root_signature(const D3D12_VERSIONED_ROOT_SIGNATURE_DESC &desc, std::vector<uint8_t> &out)
{
    const uint32_t version = desc.Version;
    if (version < D3D_ROOT_SIGNATURE_VERSION_1_0 || version > kRootSignatureVersion12)
        return false;
    const bool v10 = version == D3D_ROOT_SIGNATURE_VERSION_1_0;
    const bool v12 = version == kRootSignatureVersion12; /* parameters as 1.1; samplers carry flags */

    /* View every version through one shape. */
    UINT nparams, nsamplers, flags;
    if (v10) {
        nparams = desc.Desc_1_0.NumParameters; nsamplers = desc.Desc_1_0.NumStaticSamplers; flags = desc.Desc_1_0.Flags;
    } else {
        nparams = desc.Desc_1_1.NumParameters; nsamplers = desc.Desc_1_1.NumStaticSamplers; flags = desc.Desc_1_1.Flags;
    }

    std::vector<uint8_t> rs;
    wr32(rs, version);
    wr32(rs, nparams);
    wr32(rs, 24);
    wr32(rs, nsamplers);
    wr32(rs, 0); /* samplers offset, patched below */
    wr32(rs, flags);
    size_t headers = rs.size();
    rs.resize(headers + (size_t)nparams * 12, 0);

    for (UINT i = 0; i < nparams; i++) {
        D3D12_ROOT_PARAMETER_TYPE type;
        D3D12_SHADER_VISIBILITY vis;
        if (v10) { type = desc.Desc_1_0.pParameters[i].ParameterType; vis = desc.Desc_1_0.pParameters[i].ShaderVisibility; }
        else { auto &p = desc.Desc_1_1.pParameters[i]; type = p.ParameterType; vis = p.ShaderVisibility; }
        size_t h = headers + i * 12;
        wr32_at(rs, h, type);
        wr32_at(rs, h + 4, vis);
        wr32_at(rs, h + 8, (uint32_t)rs.size());
        switch (type) {
        case D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE: {
            UINT nr = v10 ? desc.Desc_1_0.pParameters[i].DescriptorTable.NumDescriptorRanges
                          : desc.Desc_1_1.pParameters[i].DescriptorTable.NumDescriptorRanges;
            wr32(rs, nr);
            wr32(rs, (uint32_t)rs.size() + 4);
            for (UINT r = 0; r < nr; r++) {
                if (v10) {
                    auto &d = desc.Desc_1_0.pParameters[i].DescriptorTable.pDescriptorRanges[r];
                    wr32(rs, d.RangeType); wr32(rs, d.NumDescriptors); wr32(rs, d.BaseShaderRegister);
                    wr32(rs, d.RegisterSpace); wr32(rs, d.OffsetInDescriptorsFromTableStart);
                } else {
                    auto &d = desc.Desc_1_1.pParameters[i].DescriptorTable.pDescriptorRanges[r];
                    wr32(rs, d.RangeType); wr32(rs, d.NumDescriptors); wr32(rs, d.BaseShaderRegister);
                    wr32(rs, d.RegisterSpace); wr32(rs, d.Flags); wr32(rs, d.OffsetInDescriptorsFromTableStart);
                }
            }
            break;
        }
        case D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS: {
            auto &c = v10 ? desc.Desc_1_0.pParameters[i].Constants
                          : desc.Desc_1_1.pParameters[i].Constants;
            wr32(rs, c.ShaderRegister); wr32(rs, c.RegisterSpace); wr32(rs, c.Num32BitValues);
            break;
        }
        case D3D12_ROOT_PARAMETER_TYPE_CBV:
        case D3D12_ROOT_PARAMETER_TYPE_SRV:
        case D3D12_ROOT_PARAMETER_TYPE_UAV:
            if (v10) {
                auto &d = desc.Desc_1_0.pParameters[i].Descriptor;
                wr32(rs, d.ShaderRegister); wr32(rs, d.RegisterSpace);
            } else {
                auto &d = desc.Desc_1_1.pParameters[i].Descriptor;
                wr32(rs, d.ShaderRegister); wr32(rs, d.RegisterSpace); wr32(rs, d.Flags);
            }
            break;
        default:
            return false;
        }
    }

    wr32_at(rs, 16, (uint32_t)rs.size());
    for (UINT i = 0; i < nsamplers; i++) {
        size_t at = rs.size();
        if (v12) {
            rs.resize(at + 56);
            std::memcpy(rs.data() + at, &desc_1_2(desc).pStaticSamplers[i], 56);
            continue;
        }
        const D3D12_STATIC_SAMPLER_DESC &s = v10 ? desc.Desc_1_0.pStaticSamplers[i] : desc.Desc_1_1.pStaticSamplers[i];
        rs.resize(at + 52);
        std::memcpy(rs.data() + at, &s, 52);
    }

    /* DXBC container: header, one part offset, part header, RTS0 data. */
    const uint32_t header = 32 + 4;
    out.clear();
    out.insert(out.end(), { 'D', 'X', 'B', 'C' });
    out.resize(20, 0);       /* checksum, filled last */
    wr32(out, 1);
    wr32(out, (uint32_t)(header + 8 + rs.size()));
    wr32(out, 1);
    wr32(out, header);
    wr32(out, fourcc('R', 'T', 'S', '0'));
    wr32(out, (uint32_t)rs.size());
    out.insert(out.end(), rs.begin(), rs.end());
    uint32_t sum[4];
    dxbc_checksum(out.data(), out.size(), sum);
    std::memcpy(out.data() + 4, sum, 16);
    return true;
}

/* Exposed for tests: recompute the checksum of an existing container. */
void dxbc_checksum_for_test(const uint8_t *dxbc, size_t size, uint32_t out[4]) { dxbc_checksum(dxbc, size, out); }

} // namespace m4dx
