// SPDX-License-Identifier: LGPL-3.0-or-later
// msc_batch: run Apple Metal Shader Converter (Windows DLL, metalirconverter.dll) over a list of DXIL blobs.
//
// Input (TSV, one shader per line):  id <TAB> stage(vs|ps|cs|gs|hs|ds) <TAB> blob path <TAB> root signature blob path or "-"
//   The root signature blob is a serialized D3D12 root signature (as passed to CreateRootSignature). It is
//   deserialized with d3d12.dll's D3D12CreateVersionedRootSignatureDeserializer and handed to MSC as-is
//   (the IR root-signature structs mirror the D3D12 ones field for field).
// Output (TSV on stdout, one line per shader x flag set), see the header line printed first.
//
// Usage: msc_batch.exe list.tsv [reps=3] [metallib_out_dir]
// Build (MSVC x64): cl /O2 /EHsc /std:c++20 msc_batch.cpp /I <msc>/include metalirconverter.lib d3d12.lib
#include <windows.h>
#include <d3d12.h>
#include <metal_irconverter/metal_irconverter.h>

#include <algorithm>
#include <chrono>
#include <cstdio>
#include <fstream>
#include <sstream>
#include <string>
#include <vector>

static_assert(sizeof(IRRootParameter1) == sizeof(D3D12_ROOT_PARAMETER1));
static_assert(sizeof(IRDescriptorRange1) == sizeof(D3D12_DESCRIPTOR_RANGE1));
static_assert(sizeof(IRStaticSamplerDescriptor) == sizeof(D3D12_STATIC_SAMPLER_DESC));
static_assert(sizeof(IRVersionedRootSignatureDescriptor) == sizeof(D3D12_VERSIONED_ROOT_SIGNATURE_DESC));
static_assert(sizeof(IRRootParameter) == sizeof(D3D12_ROOT_PARAMETER));

static std::vector<uint8_t> readFile(const std::string& p) {
    std::ifstream f(p, std::ios::binary);
    return std::vector<uint8_t>((std::istreambuf_iterator<char>(f)), std::istreambuf_iterator<char>());
}

static IRShaderStage stageOf(const std::string& s) {
    if (s == "vs") return IRShaderStageVertex;
    if (s == "ps") return IRShaderStageFragment;
    if (s == "cs") return IRShaderStageCompute;
    if (s == "gs") return IRShaderStageGeometry;
    if (s == "hs") return IRShaderStageHull;
    if (s == "ds") return IRShaderStageDomain;
    return IRShaderStageInvalid;
}

static const char* errName(uint32_t c) {
    static const char* n[] = {"NoError", "ShaderRequiresRootSignature", "UnrecognizedRootSignatureDescriptor",
        "UnrecognizedParameterTypeInRootSignature", "ResourceNotReferencedByRootSignature",
        "ShaderIncompatibleWithDualSourceBlending", "UnsupportedWaveSize", "UnsupportedInstruction", "CompilationError",
        "FailedToSynthesizeStageInFunction", "FailedToSynthesizeStreamOutFunction",
        "FailedToSynthesizeIndirectIntersectionFunction", "UnableToVerifyModule", "UnableToLinkModule",
        "UnrecognizedDXILHeader", "InvalidRaytracingAttribute", "NullHullShaderInputOutputMismatch",
        "InvalidRaytracingUserAttributeSize", "IncorrectHitgroupType", "FP64Usage"};
    return c < sizeof(n) / sizeof(n[0]) ? n[c] : "Unknown";
}

static std::string clean(std::string s) {
    for (auto& ch : s) if (ch == '\t' || ch == '\n' || ch == '\r') ch = ' ';
    if (s.size() > 300) s.resize(300);
    return s;
}

struct Result {
    bool ok = false;
    std::string err;
    double ms = 0;
    size_t metallib = 0;
    size_t reflRes = 0, tlabBytes = 0;
    std::string reflTypes;  // per used resource: type:space:slot
    std::string json;
    std::vector<uint8_t> lib;
};

static Result convert(const std::vector<uint8_t>& dxil, IRShaderStage stage, IRRootSignature* rs, uint32_t flags, int reps) {
    Result R;
    std::vector<double> times;
    for (int r = 0; r < reps; ++r) {
        auto t0 = std::chrono::steady_clock::now();
        IRCompiler* c = IRCompilerCreate();
        IRCompilerSetMinimumGPUFamily(c, IRGPUFamilyMetal3);
        IRCompilerSetCompatibilityFlags(c, (IRCompatibilityFlags)flags);
        if (rs) IRCompilerSetGlobalRootSignature(c, rs);
        IRObject* in = IRObjectCreateFromDXIL(dxil.data(), dxil.size(), IRBytecodeOwnershipNone);
        IRError* e = nullptr;
        IRObject* out = IRCompilerAllocCompileAndLink(c, nullptr, in, &e);
        IRMetalLibBinary* lib = nullptr;
        if (out) {
            lib = IRMetalLibBinaryCreate();
            IRObjectGetMetalLibBinary(out, stage, lib);
        }
        auto t1 = std::chrono::steady_clock::now();
        times.push_back(std::chrono::duration<double, std::milli>(t1 - t0).count());
        if (r == reps - 1) {
            if (!out) {
                R.ok = false;
                uint32_t code = e ? IRErrorGetCode(e) : 0x7FFFFFFF;
                R.err = errName(code);
                if (e && IRErrorGetPayload(e)) {
                    const char* p = (const char*)IRErrorGetPayload(e);
                    if (code == 8 /*CompilationError*/ || code == 7 || code == 12 || code == 13) R.err += std::string(": ") + clean(p);
                }
            } else {
                R.ok = true;
                R.metallib = IRMetalLibGetBytecodeSize(lib);
                R.lib.resize(R.metallib);
                IRMetalLibGetBytecode(lib, R.lib.data());
                IRShaderReflection* refl = IRShaderReflectionCreate();
                if (IRObjectGetReflection(out, stage, refl)) {
                    R.reflRes = IRShaderReflectionGetResourceCount(refl);
                    std::vector<IRResourceLocation> loc(R.reflRes);
                    if (R.reflRes) IRShaderReflectionGetResourceLocations(refl, loc.data());
                    std::ostringstream ts;
                    for (auto& l : loc) {
                        R.tlabBytes = std::max<size_t>(R.tlabBytes, l.topLevelOffset + l.sizeBytes);
                        ts << (int)l.resourceType << ":" << l.space << ":" << l.slot << "@" << l.topLevelOffset << " ";
                    }
                    R.reflTypes = ts.str();
                    const char* js = IRShaderReflectionCopyJSONString(refl);
                    if (js) { R.json = js; IRShaderReflectionReleaseString(js); }
                }
                IRShaderReflectionDestroy(refl);
            }
        }
        if (lib) IRMetalLibBinaryDestroy(lib);
        if (out) IRObjectDestroy(out);
        if (e) IRErrorDestroy(e);
        IRObjectDestroy(in);
        IRCompilerDestroy(c);
    }
    std::sort(times.begin(), times.end());
    R.ms = times[times.size() / 2];
    return R;
}

int main(int argc, char** argv) {
    if (argc < 2) { fprintf(stderr, "usage: msc_batch list.tsv [reps] [outdir]\n"); return 2; }
    int reps = argc > 2 ? atoi(argv[2]) : 3;
    std::string outdir = argc > 3 ? argv[3] : "";
    std::ifstream lf(argv[1]);
    std::string line;
    printf("id\tstage\tflags\trootsig\trs_params\trs_resources\tok\terror\tms_median\tmetallib_bytes\trefl_resources\ttlab_bytes\trefl_locations\tsame_as_flag0\n");
    while (std::getline(lf, line)) {
        if (line.empty() || line[0] == '#') continue;
        std::istringstream ss(line);
        std::string id, st, blob, rsPath;
        std::getline(ss, id, '\t'); std::getline(ss, st, '\t'); std::getline(ss, blob, '\t'); std::getline(ss, rsPath, '\t');
        auto dxil = readFile(blob);
        IRShaderStage stage = stageOf(st);
        IRRootSignature* rs = nullptr;
        ID3D12VersionedRootSignatureDeserializer* des = nullptr;
        std::string rsNote = "default";
        int rsParams = -1;
        size_t rsRes = 0;
        if (rsPath != "-" && !rsPath.empty()) {
            auto rsb = readFile(rsPath);
            if (SUCCEEDED(D3D12CreateVersionedRootSignatureDeserializer(rsb.data(), rsb.size(), IID_PPV_ARGS(&des)))) {
                const D3D12_VERSIONED_ROOT_SIGNATURE_DESC* d = nullptr;
                // Ask for 1.1 so MSC always sees one layout (1.0 blobs are converted by the runtime).
                if (SUCCEEDED(des->GetRootSignatureDescAtVersion(D3D_ROOT_SIGNATURE_VERSION_1_1, &d)) && d) {
                    IRError* e = nullptr;
                    rs = IRRootSignatureCreateFromDescriptor(reinterpret_cast<const IRVersionedRootSignatureDescriptor*>(d), &e);
                    rsParams = (int)d->Desc_1_1.NumParameters;
                    if (rs) { rsNote = "captured"; rsRes = IRRootSignatureGetResourceCount(rs); }
                    else rsNote = std::string("rs_error:") + (e ? errName(IRErrorGetCode(e)) : "?");
                    if (e) IRErrorDestroy(e);
                }
            } else rsNote = "rs_deserialize_failed";
        }
        std::vector<uint8_t> lib0;
        for (uint32_t flags : {0u, (uint32_t)IRCompatibilityFlagForceTextureArray}) {
            Result R = convert(dxil, stage, rs, flags, reps);
            std::string same = "";
            if (flags == 0) lib0 = R.lib;
            else same = (R.ok && R.lib == lib0) ? "1" : "0";
            printf("%s\t%s\t0x%x\t%s\t%d\t%zu\t%d\t%s\t%.3f\t%zu\t%zu\t%zu\t%s\t%s\n", id.c_str(), st.c_str(), flags,
                   rsNote.c_str(), rsParams, rsRes, R.ok ? 1 : 0, R.err.c_str(), R.ms, R.metallib, R.reflRes, R.tlabBytes,
                   R.reflTypes.c_str(), same.c_str());
            if (!outdir.empty() && R.ok) {
                std::string base = outdir + "\\" + id + "." + st + (flags ? ".arr" : "");
                std::ofstream(base + ".metallib", std::ios::binary).write((const char*)R.lib.data(), R.lib.size());
                std::ofstream(base + ".refl.json") << R.json;
            }
            fflush(stdout);
        }
        if (rs) IRRootSignatureDestroy(rs);
        if (des) des->Release();
    }
    return 0;
}
