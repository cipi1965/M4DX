// SPDX-License-Identifier: LGPL-3.0-or-later
// M4DX frame-planner prototype (PLAN.md 3.7, step 5c of section 8). Portable C++20, no Metal.
//
// Input: a recorded frame in the text IR of tools/planner/export_ir.py (HZD frames from PIX captures).
// Output: the Metal 4 encoders, load/store actions, barriers and waits the planner would emit, checked against every
// dependency of the frame, plus a cost estimate from research/cost_model.md. Three modes are compared:
//   straight : 1 D3D12 node = 1 encoder, clears as their own encoders, every attachment Load/Store, linear wait chain
//              (roughly what a naive layer does; D3DMetal merges some passes, see the README)
//   plan     : merge + clear folding + load/store inference + minimal waits (no reordering)
//   reorder  : plan + conservative reordering of render passes toward earlier passes on the same attachments
//
// Build: c++ -std=c++20 -O2 -Wall -o planner/planner planner/planner.cpp
// Run:   planner/planner frame.ir [--model m2pro|m5max] [--dump out.json] [--verbose]
#include <algorithm>
#include <cmath>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fstream>
#include <map>
#include <set>
#include <sstream>
#include <string>
#include <unordered_map>
#include <vector>

using std::string;
using std::vector;

// ------------------------------------------------------------------------------------------------ IR
struct Res { long w = 0, h = 0, d = 1; int mips = 1; double bpp = 4; string dim, fmt; };
struct Acc { bool write; int res; string via, stage; int lo, hi; };
struct Node {
    int id = 0; string kind; int queue = 1, ecl = 0; string list; int ndraws = 0;
    vector<Acc> acc; vector<std::pair<string, int>> barriers;
    int window = 0;                    // planning window: queue ops (signal/wait/present) separate windows
};
struct Frame { string scene; std::unordered_map<int, Res> res; vector<Node> nodes; int queueOps = 0; };

static Frame load(const char *path) {
    Frame f; std::ifstream in(path); if (!in) { fprintf(stderr, "cannot open %s\n", path); exit(1); }
    string line; int window = 0; std::unordered_map<int, int> idx;
    while (std::getline(in, line)) {
        if (line.empty()) continue;
        std::istringstream s(line); string t; s >> t;
        if (t == "#") { string w; while (s >> w) if (w == "scene") { s >> f.scene; if (!f.scene.empty() && f.scene.back() == ',') f.scene.pop_back(); } }
        else if (t == "R") { int id; Res r; s >> id >> r.w >> r.h >> r.d >> r.mips >> r.bpp >> r.dim >> r.fmt; f.res[id] = r; }
        else if (t == "S") { window++; f.queueOps++; }
        else if (t == "E") { /* ECL boundary: suspend/resume can span command buffers of one commit; kept within a window */ }
        else if (t == "N") { Node n; s >> n.id >> n.kind >> n.queue >> n.ecl >> n.list >> n.ndraws; n.window = window; idx[n.id] = (int)f.nodes.size(); f.nodes.push_back(n); }
        else if (t == "A") { int id; string rw; Acc a; s >> id >> rw >> a.res >> a.via >> a.stage >> a.lo >> a.hi; a.write = rw == "w"; f.nodes[idx.at(id)].acc.push_back(a); }
        else if (t == "B") { int id; string ty; int r; s >> id >> ty >> r; f.nodes[idx.at(id)].barriers.push_back({ty, r}); }
    }
    return f;
}

// ------------------------------------------------------------------------------------------------ helpers
static bool isAttachmentWrite(const string &v) { return v == "rtv" || v == "dsv"; }
static bool isTileRead(const string &v) { return v == "rtv_load" || v == "dsv_load" || v == "rtv_blend" || v == "dsv_test"; }
static bool isFullOverwrite(const string &v) { return v == "clear_rt" || v == "clear_ds" || v == "discard" || v == "copy_dst" || v == "clear_uav"; }
enum Stage { ST_VERTEX = 0, ST_FRAGMENT = 1, ST_COMPUTE = 2, ST_BLIT = 3, ST_NONE = 4 };
static Stage stageOf(const string &s) {
    if (s == "vs" || s == "ia") return ST_VERTEX;
    if (s == "ps" || s == "om") return ST_FRAGMENT;
    if (s == "cs") return ST_COMPUTE;
    if (s == "blit") return ST_BLIT;
    return ST_NONE;
}
static const char *stageName[] = {"vertex", "fragment", "compute", "blit", "none"};

struct Edge { int from, to; string type; Stage pst, cst; string pvia, cvia; int res; };

// Mip expansion: -1 = whole resource. Capped at 16 mips (all HZD targets fit).
static void mipsOf(const Frame &f, const Acc &a, vector<int> &out) {
    out.clear();
    int n = 1; auto it = f.res.find(a.res); if (it != f.res.end()) n = std::max(1, std::min(it->second.mips, 16));
    int lo = a.lo < 0 ? 0 : a.lo, hi = a.hi < 0 ? n - 1 : std::min(a.hi, 15);
    for (int m = lo; m <= hi; m++) out.push_back(m);
}

// Dependency analysis at (resource, mip) granularity, in recorded order. Same rules as the worker's deps.py:
// raw (incl. tile reads = "load"), war, waw. Discards and aliasing barriers make contents undefined.
static vector<Edge> dependencies(const Frame &f, const vector<int> &order) {
    struct W { int node = -1; Stage st = ST_NONE; string via; };
    std::map<std::pair<int, int>, W> lastW; std::map<std::pair<int, int>, vector<std::pair<int, Stage>>> readers;
    std::set<std::tuple<int, int, string, int>> seen; vector<Edge> E; vector<int> ms;
    for (int i : order) {
        const Node &n = f.nodes[i];
        for (const Acc &a : n.acc) if (!a.write) {
            mipsOf(f, a, ms);
            for (int m : ms) {
                auto key = std::make_pair(a.res, m); auto w = lastW.find(key);
                if (w != lastW.end() && w->second.node != i) {
                    string ty = isTileRead(a.via) ? "load" : "raw";
                    if (seen.insert({w->second.node, i, ty, a.res}).second)
                        E.push_back({w->second.node, i, ty, w->second.st, stageOf(a.stage), w->second.via, a.via, a.res});
                }
                readers[key].push_back({i, stageOf(a.stage)});
            }
        }
        for (const Acc &a : n.acc) if (a.write) {
            mipsOf(f, a, ms);
            for (int m : ms) {
                auto key = std::make_pair(a.res, m);
                auto w = lastW.find(key);
                if (w != lastW.end() && w->second.node != i && seen.insert({w->second.node, i, "waw", a.res}).second)
                    E.push_back({w->second.node, i, "waw", w->second.st, stageOf(a.stage), w->second.via, a.via, a.res});
                for (auto [r, rst] : readers[key])
                    if (r != i && seen.insert({r, i, "war", a.res}).second) E.push_back({r, i, "war", rst, stageOf(a.stage), "read", a.via, a.res});
                lastW[key] = {i, stageOf(a.stage), a.via}; readers[key].clear();
            }
        }
    }
    return E;
}

// ------------------------------------------------------------------------------------------------ cost model
struct Model {
    const char *name; double renderFixed, computeFixed, tileTBs, wait, vvBarrier, csBarrier;
};
// M2 Pro hot and M5 Max hot (compute cold) from research/cost_model.md; tileTBs = effective load+store bandwidth fitted from B2 splits
// (compressible content: real frames are slower, so tile costs are lower bounds).
static const Model kModels[] = {
    {"m2pro", 12.0, 8.0, 1.3, 5.0, 3.3, 1.2},
    {"m5max", 2.0, 7.0, 3.8, 3.0, 2.7, 0.7},  // hot re-run (--heat 2) except compute (cold)
};

// ------------------------------------------------------------------------------------------------ planning
enum LoadAct { L_LOAD, L_CLEAR, L_DONTCARE };
struct Attach { int res, mip; bool depth; LoadAct load = L_LOAD; bool store = true; double bytes = 0; };
struct Encoder {
    string type;                 // render / compute / clear (render encoder with Clear and no draws) / copyq
    int queue = 1, window = 0; vector<int> nodes; vector<Attach> att; int draws = 0;
    int vvBarriers = 0, csBarriers = 0; std::set<string> lists;
    vector<std::pair<int, Stage>> waits;   // (producer encoder, wait-before stage) after transitive reduction
    int rawProducers = 0;
};
struct Plan { vector<Encoder> enc; vector<int> encOf; int violations = 0; vector<string> violationText; };

static vector<std::pair<int, int>> attachmentsOf(const Node &n, vector<bool> *isDepth = nullptr) {
    vector<std::pair<int, int>> a;
    for (const Acc &x : n.acc) if (x.write && isAttachmentWrite(x.via)) {
        a.push_back({x.res, x.lo < 0 ? 0 : x.lo});
        if (isDepth) isDepth->push_back(x.via == "dsv");
    }
    std::sort(a.begin(), a.end());
    return a;
}

// Can node v join the open render encoder (nodes `cur`)? Implements the merge rules measured in Phase 0:
// tile reads (load/blend/depth test) are ordered by the tile; VS-write -> VS-read needs a V->V barrier (honoured, ~3 us);
// anything produced by the fragment stage and consumed by a later draw's VS or PS through memory forces a split
// (F->V barriers are not honoured, bench/fvbarrier.m; F->F not verified, so split). WAR/WAW on memory: split unless VS-only.
static bool canMerge(const vector<Edge> &in, const std::set<int> &cur, int &vv) {
    int need = 0;
    for (const Edge &e : in) {
        if (!cur.count(e.from)) continue;
        if (e.type == "load") continue;                                   // attachment through tile memory
        if (e.type == "waw" && isAttachmentWrite(e.pvia) && isAttachmentWrite(e.cvia)) continue;  // same attachment, raster order
        if (e.type == "war" && isAttachmentWrite(e.cvia) && e.cst == ST_FRAGMENT && isTileRead(e.pvia)) continue;
        if (e.pst == ST_VERTEX && e.cst == ST_VERTEX) { need = 1; continue; }  // V->V barrier
        return false;
    }
    vv += need;
    return true;
}

static Plan plan(const Frame &f, const vector<int> &order, const vector<Edge> &E, bool fold, bool merge) {
    Plan P; P.encOf.assign(f.nodes.size(), -1);
    vector<vector<Edge>> inE(f.nodes.size());
    for (const Edge &e : E) inE[e.to].push_back(e);
    vector<int> pos(f.nodes.size()); for (size_t k = 0; k < order.size(); k++) pos[order[k]] = (int)k;
    std::map<int, int> openEnc;                       // queue -> open encoder index (or absent)
    std::map<int, std::set<int>> sinceBarrier;        // compute encoder -> nodes since its last barrier
    std::map<std::pair<int, int>, bool> pendingClear; // (res, mip) cleared and folded into the next render encoder
    auto close = [&](int q) { openEnc.erase(q); };
    for (size_t k = 0; k < order.size(); k++) {
        int i = order[k]; const Node &n = f.nodes[i];
        int q = n.queue;
        auto it = openEnc.find(q);
        Encoder *cur = it == openEnc.end() ? nullptr : &P.enc[it->second];
        if (cur && cur->window != n.window) { close(q); cur = nullptr; }
        if (n.kind == "discard") {  // no GPU work: marks contents undefined (used by load inference)
            if (cur && cur->type == "render") for (const Acc &a : n.acc) for (auto &at : cur->att) if (at.res == a.res) { close(q); cur = nullptr; break; }
            continue;
        }
        if (fold && (n.kind == "clear_rt" || n.kind == "clear_ds")) {
            // fold into the next render encoder that uses the target as an attachment, if nothing touches it in between
            const Acc *ca = nullptr; for (const Acc &a : n.acc) if (a.write) ca = &a;
            bool folded = false;
            if (ca) for (size_t j = k + 1; j < order.size(); j++) {
                const Node &m = f.nodes[order[j]]; if (m.window != n.window || m.queue != q) break;
                bool touches = false, asAtt = false;
                for (const Acc &a : m.acc) if (a.res == ca->res) { touches = true; if (a.write && isAttachmentWrite(a.via)) asAtt = true; }
                if (!touches) continue;
                folded = asAtt && m.kind == "render";
                break;
            }
            if (folded) { pendingClear[{ca->res, ca->lo < 0 ? 0 : ca->lo}] = true; P.encOf[i] = -2; continue; }
        }
        bool isRender = n.kind == "render", isClear = n.kind == "clear_rt" || n.kind == "clear_ds";
        string type = isRender ? "render" : isClear ? "clear" : (q != 1 ? "copyq" : "compute");
        int vv = 0;
        bool join = false;
        if (merge && cur && cur->type == type && type == "render") {
            vector<std::pair<int, int>> a = attachmentsOf(n), b;
            for (auto &x : cur->att) b.push_back({x.res, x.mip});
            std::sort(b.begin(), b.end());
            if (a == b) { std::set<int> cs(cur->nodes.begin(), cur->nodes.end()); join = canMerge(inE[i], cs, vv); }
        } else if (merge && cur && cur->type == type && (type == "compute" || type == "copyq")) {
            join = true;
            auto &since = sinceBarrier[openEnc[q]];
            bool dep = false; for (const Edge &e : inE[i]) if (since.count(e.from)) dep = true;
            if (dep) { cur->csBarriers++; since.clear(); }
        }
        if (!join) {
            close(q);
            Encoder e; e.type = type; e.queue = q; e.window = n.window;
            if (isRender || isClear) {
                vector<bool> dep; auto a = attachmentsOf(n, &dep);
                if (isClear) for (const Acc &x : n.acc) if (x.write) { a = {{x.res, x.lo < 0 ? 0 : x.lo}}; dep = {n.kind == "clear_ds"}; }
                for (size_t z = 0; z < a.size(); z++) {
                    Attach at; at.res = a[z].first; at.mip = a[z].second; at.depth = dep[z];
                    auto r = f.res.find(at.res);
                    if (r != f.res.end()) at.bytes = std::max(1L, r->second.w >> at.mip) * (double)std::max(1L, r->second.h >> at.mip) * r->second.bpp;
                    if (isClear) at.load = L_CLEAR;
                    auto pc = pendingClear.find({at.res, at.mip});
                    if (pc != pendingClear.end()) { at.load = L_CLEAR; pendingClear.erase(pc); }
                    e.att.push_back(at);
                }
            }
            P.enc.push_back(e); openEnc[q] = (int)P.enc.size() - 1;
            if (type == "compute" || type == "copyq") sinceBarrier[openEnc[q]].clear();
            cur = &P.enc.back();
        }
        cur->nodes.push_back(i); cur->draws += n.ndraws; cur->vvBarriers += vv; cur->lists.insert(n.list);
        P.encOf[i] = openEnc[q];
        if (cur->type == "compute" || cur->type == "copyq") sinceBarrier[openEnc[q]].insert(i);
    }
    // folded clears belong to the encoder that consumed them (for dependency checking)
    for (size_t k = 0; k < order.size(); k++) {
        int i = order[k]; if (P.encOf[i] != -2) continue;
        const Acc *ca = nullptr; for (const Acc &a : f.nodes[i].acc) if (a.write) ca = &a;
        for (size_t j = k + 1; j < order.size() && ca; j++) {
            int m = order[j]; bool t = false; for (const Acc &a : f.nodes[m].acc) if (a.res == ca->res) t = true;
            if (t) { P.encOf[i] = P.encOf[m]; break; }
        }
    }
    return P;
}

// Load/store inference. Load: Clear (folded), DontCare if contents are undefined (discard / aliasing before first use),
// else Load. Store: DontCare if the next access in frame order (wrapping to the frame start: the next frame) is a full
// overwrite (clear / discard / copy destination / aliasing), else Store.
static void inferLoadStore(const Frame &f, const vector<int> &order, Plan &P, bool infer) {
    if (!infer) return;
    vector<int> pos(f.nodes.size()); for (size_t k = 0; k < order.size(); k++) pos[order[k]] = (int)k;
    std::map<int, vector<std::pair<int, std::pair<string, bool>>>> acc;  // res -> (position, (via, write))
    std::set<std::pair<int, int>> aliasAt;                                 // (res, position) aliasing barrier
    for (size_t k = 0; k < order.size(); k++) {
        const Node &n = f.nodes[order[k]];
        for (auto &b : n.barriers) if (b.first == "aliasing") aliasAt.insert({b.second, (int)k});
        for (const Acc &a : n.acc) acc[a.res].push_back({(int)k, {a.via, a.write}});
    }
    for (Encoder &e : P.enc) {
        if (e.type != "render" && e.type != "clear") continue;
        int first = INT32_MAX, last = -1; for (int i : e.nodes) { first = std::min(first, pos[i]); last = std::max(last, pos[i]); }
        for (Attach &at : e.att) {
            auto &v = acc[at.res];
            if (at.load == L_LOAD) {  // previous access before the encoder
                int prevPos = -1; string prevVia;
                for (auto &[p, vw] : v) if (p < first && p > prevPos) { prevPos = p; prevVia = vw.first; }
                bool aliased = false; for (auto &[r, p] : aliasAt) if (r == at.res && p <= first && p > prevPos) aliased = true;
                if (prevVia == "discard" || aliased) at.load = L_DONTCARE;
            }
            // next access after the encoder, wrapping around
            string nextVia; bool nextWrite = false, found = false;
            for (auto &[p, vw] : v) if (p > last) { nextVia = vw.first; nextWrite = vw.second; found = true; break; }
            if (!found) for (auto &[p, vw] : v) if (p < first) { nextVia = vw.first; nextWrite = vw.second; found = true; break; }
            bool aliasedAfter = false; for (auto &[r, p] : aliasAt) if (r == at.res && p > last) aliasedAfter = true;
            at.store = !(found && nextWrite && isFullOverwrite(nextVia)) && !aliasedAfter;
        }
    }
}

// Minimal waits: for each encoder, its producer encoders (raw/load/war/waw edges), the earliest consumer stage per
// producer, then a transitive reduction assuming every encoder signals after its last stage.
static void syncPlan(const Frame &f, const vector<Edge> &E, Plan &P, bool chain) {
    size_t n = P.enc.size();
    vector<std::map<int, int>> prod(n);   // encoder -> producer -> min stage
    for (const Edge &e : E) {
        int a = P.encOf[e.from], b = P.encOf[e.to];
        if (a < 0 || b < 0 || a == b) continue;
        int st = std::min<int>(e.cst == ST_NONE ? ST_FRAGMENT : e.cst, ST_BLIT);
        auto it = prod[b].find(a); if (it == prod[b].end() || st < it->second) prod[b][a] = st;
    }
    vector<vector<bool>> reach(n, vector<bool>(n, false));
    for (size_t b = 0; b < n; b++) {
        Encoder &e = P.enc[b]; e.waits.clear(); e.rawProducers = (int)prod[b].size();
        if (chain) {
            if (b > 0) { e.waits.push_back({(int)b - 1, ST_VERTEX}); reach[b] = reach[b - 1]; reach[b][b - 1] = true; }
            continue;
        }
        vector<std::pair<int, int>> ps(prod[b].begin(), prod[b].end());
        std::sort(ps.begin(), ps.end(), [](auto &x, auto &y) { return x.first > y.first; });
        for (auto [p, st] : ps) {
            bool covered = reach[b][p];
            if (!covered) { e.waits.push_back({p, (Stage)st}); reach[b][p] = true; for (size_t z = 0; z < n; z++) if (reach[p][z]) reach[b][z] = true; }
        }
    }
    // invariant: every cross-encoder edge is ordered and covered by a wait path; same-encoder edges obey the merge rules
    P.violations = 0;
    for (const Edge &e : E) {
        int a = P.encOf[e.from], b = P.encOf[e.to];
        if (a < 0 || b < 0) continue;
        if (a == b) continue;  // checked by construction in canMerge / compute barriers
        if (a > b && P.enc[a].queue == P.enc[b].queue) { P.violations++; P.violationText.push_back("order " + std::to_string(e.from) + "->" + std::to_string(e.to)); continue; }
        if (!reach[b][a]) { P.violations++; P.violationText.push_back("unsynced " + std::to_string(e.from) + "->" + std::to_string(e.to) + " " + e.type); }
    }
}

// Conservative reordering: move a render node backward to just after the latest earlier run of render nodes with
// identical attachments in the same window and queue, if no node it would pass has any dependency edge into it.
static vector<int> reorder(const Frame &f, const vector<Edge> &E, int &moves) {
    vector<int> order(f.nodes.size()); for (size_t i = 0; i < order.size(); i++) order[i] = (int)i;
    std::set<std::pair<int, int>> edge; for (const Edge &e : E) edge.insert({e.from, e.to});
    moves = 0;
    for (size_t k = 1; k < order.size(); k++) {
        int v = order[k]; const Node &n = f.nodes[v]; if (n.kind != "render") continue;
        auto av = attachmentsOf(n);
        int target = -1;
        for (int j = (int)k - 1; j >= 0; j--) {
            const Node &m = f.nodes[order[j]];
            if (m.window != n.window) break;
            if (edge.count({order[j], v})) {      // can't pass a producer; but if it is a same-attachment render node, join it
                if (m.kind == "render" && m.queue == n.queue && attachmentsOf(m) == av) target = j;
                break;
            }
            if (m.kind == "render" && m.queue == n.queue && attachmentsOf(m) == av) { target = j; break; }
        }
        if (target < 0 || target == (int)k - 1) continue;
        // only move when it actually joins a run (the node right after the target isn't already the same attachments)
        order.erase(order.begin() + k);
        order.insert(order.begin() + target + 1, v);
        moves++;
    }
    return order;
}

// ------------------------------------------------------------------------------------------------ report
struct Summary {
    int render = 0, clearEnc = 0, compute = 0, copyq = 0, waits = 0, waitV = 0, waitF = 0, waitC = 0, vv = 0, cs = 0;
    int loadLoad = 0, loadClear = 0, loadDC = 0, storeStore = 0, storeDC = 0, memoryless = 0; double tileMB = 0, us = 0, fixedUs = 0, tileUs = 0, syncUs = 0;
};
static Summary summarize(const Plan &P, const Model &M, bool allLoadStore) {
    Summary s;
    for (const Encoder &e : P.enc) {
        if (e.type == "render") s.render++; else if (e.type == "clear") s.clearEnc++; else if (e.type == "compute") s.compute++; else s.copyq++;
        s.vv += e.vvBarriers; s.cs += e.csBarriers;
        for (auto &w : e.waits) { s.waits++; if (w.second == ST_VERTEX) s.waitV++; else if (w.second == ST_FRAGMENT) s.waitF++; else s.waitC++; }
        bool rend = e.type == "render" || e.type == "clear";
        s.fixedUs += rend ? M.renderFixed : M.computeFixed;
        for (const Attach &a : e.att) {
            LoadAct l = allLoadStore && e.type == "render" ? L_LOAD : a.load; bool st = allLoadStore ? true : a.store;
            if (l == L_LOAD) { s.loadLoad++; s.tileMB += a.bytes / 1e6; } else if (l == L_CLEAR) s.loadClear++; else s.loadDC++;
            if (st) { s.storeStore++; s.tileMB += a.bytes / 1e6; } else s.storeDC++;
            if (l != L_LOAD && !st) s.memoryless++;
        }
    }
    s.tileUs = s.tileMB / (M.tileTBs * 1e6) * 1e6;
    s.syncUs = s.waits * M.wait + s.vv * M.vvBarrier + s.cs * M.csBarrier;
    s.us = s.fixedUs + s.tileUs + s.syncUs;
    return s;
}

static void dumpJson(const char *path, const Frame &f, const Plan &P) {
    FILE *o = fopen(path, "w"); if (!o) return;
    const char *ln[] = {"load", "clear", "dontcare"};
    fprintf(o, "{\"scene\":\"%s\",\"encoders\":[\n", f.scene.c_str());
    for (size_t k = 0; k < P.enc.size(); k++) {
        const Encoder &e = P.enc[k];
        fprintf(o, "%s{\"i\":%zu,\"type\":\"%s\",\"queue\":%d,\"window\":%d,\"draws\":%d,\"lists\":%zu,\"vv\":%d,\"csb\":%d,\"nodes\":[", k ? ",\n" : "", k, e.type.c_str(), e.queue, e.window, e.draws, e.lists.size(), e.vvBarriers, e.csBarriers);
        for (size_t z = 0; z < e.nodes.size(); z++) fprintf(o, "%s%d", z ? "," : "", f.nodes[e.nodes[z]].id);
        fprintf(o, "],\"att\":[");
        for (size_t z = 0; z < e.att.size(); z++) { auto &a = e.att[z]; fprintf(o, "%s{\"res\":%d,\"mip\":%d,\"load\":\"%s\",\"store\":%s,\"bytes\":%.0f}", z ? "," : "", a.res, a.mip, ln[a.load], a.store ? "true" : "false", a.bytes); }
        fprintf(o, "],\"waits\":[");
        for (size_t z = 0; z < e.waits.size(); z++) fprintf(o, "%s[%d,\"%s\"]", z ? "," : "", e.waits[z].first, stageName[e.waits[z].second]);
        fprintf(o, "]}");
    }
    fprintf(o, "\n]}\n"); fclose(o);
}

int main(int argc, char **argv) {
    if (argc < 2) { fprintf(stderr, "usage: planner frame.ir [--model m2pro|m5max] [--dump out.json] [--verbose]\n"); return 2; }
    const Model *M = &kModels[0]; const char *dump = nullptr; bool verbose = false;
    for (int i = 2; i < argc; i++) {
        if (!strcmp(argv[i], "--model") && i + 1 < argc) { string m = argv[++i]; for (auto &x : kModels) if (m == x.name) M = &x; }
        else if (!strcmp(argv[i], "--dump") && i + 1 < argc) dump = argv[++i];
        else if (!strcmp(argv[i], "--verbose")) verbose = true;
    }
    Frame f = load(argv[1]);
    vector<int> order(f.nodes.size()); for (size_t i = 0; i < order.size(); i++) order[i] = (int)i;
    vector<Edge> E = dependencies(f, order);
    std::map<string, int> et; for (auto &e : E) et[e.type]++;
    int moves = 0; vector<int> ro = reorder(f, E, moves);
    vector<Edge> E2 = dependencies(f, ro);

    Plan straight = plan(f, order, E, false, false); syncPlan(f, E, straight, true);
    Plan merged = plan(f, order, E, true, true); inferLoadStore(f, order, merged, true); syncPlan(f, E, merged, false);
    Plan reord = plan(f, ro, E, true, true); inferLoadStore(f, ro, reord, true); syncPlan(f, E, reord, false);
    // the reordered plan must also satisfy the ORIGINAL order's dependencies (E): reordering may not invert any edge
    Summary s0 = summarize(straight, *M, true), s1 = summarize(merged, *M, false), s2 = summarize(reord, *M, false);

    printf("scene %s: %zu nodes, %d queue ops; edges raw %d load %d war %d waw %d (reorder: %d moves, %zu edges after)\n",
           f.scene.c_str(), f.nodes.size(), f.queueOps, et["raw"], et["load"], et["war"], et["waw"], moves, E2.size());
    printf("%-9s %6s %5s %7s %6s | %5s %5s %5s %5s | %4s %4s | %7s %5s %5s | %8s | %6s %6s %6s %7s | %s\n", "mode", "render", "clear", "compute", "copyq",
           "waits", "vtx", "frag", "cs", "V>V", "csb", "loads", "clrs", "dcare", "tile MB", "fixed", "tile", "sync", "est us", "violations");
    auto row = [&](const char *name, const Summary &s, const Plan &p) {
        printf("%-9s %6d %5d %7d %6d | %5d %5d %5d %5d | %4d %4d | %7d %5d %5d | %8.0f | %6.0f %6.0f %6.0f %7.0f | %d\n", name, s.render, s.clearEnc, s.compute, s.copyq,
               s.waits, s.waitV, s.waitF, s.waitC, s.vv, s.cs, s.loadLoad, s.loadClear, s.loadDC, s.tileMB, s.fixedUs, s.tileUs, s.syncUs, s.us, p.violations);
    };
    row("straight", s0, straight); row("plan", s1, merged); row("reorder", s2, reord);
    printf("stores: plan %d store / %d dontcare (memoryless candidates %d); reorder %d / %d (%d). Model %s.\n",
           s1.storeStore, s1.storeDC, s1.memoryless, s2.storeStore, s2.storeDC, s2.memoryless, M->name);
    if (verbose) for (auto &t : reord.violationText) printf("  violation: %s\n", t.c_str());
    if (dump) dumpJson(dump, f, reord);
    return (merged.violations || reord.violations) ? 1 : 0;
}
