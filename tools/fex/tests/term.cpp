// SPDX-License-Identifier: LGPL-3.0-or-later
// term.cpp: TerminateThread while the threads make requests to Wine's server. usage: term.exe <seconds> handles|files|maps|churn
//   handles: new event, wait, close (ntdll's fd_cache_mutex); maps: map and unmap a view (virtual_mutex); files: handle of a file (get_handle_fd)
//   churn:   threads start and end by themselves all the time, nobody is killed
// The victims take no lock of their own (no heap, no loader), so killing them is legal here. Exit code 99 = hung, 98 = wrong result.
#include <windows.h>
#include <stdio.h>
#include <atomic>
static std::atomic<int> ready, stop_all; static std::atomic<long long> beat, ops; static HANDLE map_, file_; static int mode; static volatile const char* where = "";
static bool op() {
  if (mode == 0 || mode == 3) { HANDLE e = CreateEventA(0, 1, 1, 0); if (!e) return false; DWORD w = WaitForSingleObject(e, 0); BOOL c = CloseHandle(e); return w == 0 && c; }
  if (mode == 1) { HANDLE d; if (!DuplicateHandle(GetCurrentProcess(), file_, GetCurrentProcess(), &d, 0, 0, DUPLICATE_SAME_ACCESS)) return false; char b[4]; DWORD n = 0; OVERLAPPED o = {}; BOOL r = ReadFile(d, b, 4, &n, &o); BOOL c = CloseHandle(d); return r && n == 4 && c; }
  void* v = MapViewOfFile(map_, FILE_MAP_READ, 0, 0, 0); if (!v) return false; char x = *(volatile char*)v; (void)x; return UnmapViewOfFile(v);
}
static DWORD WINAPI victim(void*) { ready++; for (;;) { op(); ops++; } }
static DWORD WINAPI shortlife(void*) { return op() ? 0 : 1; }
static DWORD WINAPI watchdog(void*) { long long l = -1; int same = 0; for (;;) { Sleep(1000); long long b = beat; if (b == l) { if (++same == 8) { char t[80]; DWORD n; wsprintfA(t, "HANG at %s after %d rounds\n", (const char*)where, (int)b); WriteFile(GetStdHandle(STD_OUTPUT_HANDLE), t, lstrlenA(t), &n, 0); TerminateProcess(GetCurrentProcess(), 99); } } else same = 0; l = b; } }
static bool step_(const char*& s) {   // op() for "maps", tells which call failed
  s = "map"; void* v = MapViewOfFile(map_, FILE_MAP_READ, 0, 0, 0); if (!v) return false; s = "unmap"; return UnmapViewOfFile(v); }
int main(int argc, char** argv) {
  int secs = argc > 1 ? atoi(argv[1]) : 5; const char* m = argc > 2 ? argv[2] : "handles"; mode = !strcmp(m, "handles") ? 0 : !strcmp(m, "files") ? 1 : !strcmp(m, "maps") ? 2 : 3;
  char self[MAX_PATH]; GetModuleFileNameA(0, self, sizeof self); file_ = CreateFileA(self, GENERIC_READ, FILE_SHARE_READ, 0, OPEN_EXISTING, 0, 0); map_ = CreateFileMappingA(file_, 0, PAGE_READONLY, 0, 0, 0);
  if (file_ == INVALID_HANDLE_VALUE || !map_ || !op()) { printf("setup failed %lu\n", GetLastError()); return 97; }
  CloseHandle(CreateThread(0, 0, watchdog, 0, 0, 0)); DWORD t0 = GetTickCount(); unsigned s = 12345; int bad = 0;
  while (GetTickCount() - t0 < secs * 1000u) { const int N = mode == 3 ? 8 : 4; HANDLE t[8]; ready = 0; where = "start";
    for (int i = 0; i < N; i++) { t[i] = CreateThread(0, 0x10000, mode == 3 ? shortlife : victim, 0, STACK_SIZE_PARAM_IS_A_RESERVATION, 0); if (!t[i]) { printf("CreateThread %lu after %d rounds\n", GetLastError(), (int)beat); return 96; } }
    if (mode != 3) { where = "ready"; while (ready < N) Sleep(0); s = s * 1664525 + 1013904223; for (unsigned k = (s >> 8) % 20000; k; k--) YieldProcessor(); where = "kill"; for (int i = 0; i < N; i++) TerminateThread(t[i], 7); }
    where = "join"; for (int i = 0; i < N; i++) { WaitForSingleObject(t[i], INFINITE); DWORD c = 1; GetExitCodeThread(t[i], &c); if (c != (mode == 3 ? 0u : 7u)) bad++; }
    where = "own operation"; for (int i = 0; i < 4; i++) { const char* s = "op"; if (!(mode == 2 ? step_(s) : op())) { if (!bad++) { DWORD e = GetLastError(); long n = ((long (WINAPI*)())GetProcAddress(GetModuleHandleA("ntdll"), "RtlGetLastNtStatus"))(); printf("first failure: %s, error %lu, status %08lx, round %d\n", s, e, n, (int)beat); fflush(stdout); } } }
    where = "close"; for (int i = 0; i < N; i++) CloseHandle(t[i]); beat++; }
  printf("ok %s: %lld rounds, %lld operations, %d wrong\n", m, (long long)beat, (long long)ops, bad); fflush(stdout); return bad ? 98 : 0; }
