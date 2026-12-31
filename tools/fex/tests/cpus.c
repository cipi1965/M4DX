// SPDX-License-Identifier: LGPL-3.0-or-later
// x86-64: do CPUID, GetSystemInfo and GetLogicalProcessorInformationEx name the same number of processors?
#include <windows.h>
#include <stdio.h>
#include <cpuid.h>
int main(void)
{
    unsigned a, b, c, d, n = 0; SYSTEM_INFO si; DWORD len = 0; char *buf, *p;
    __cpuid( 1, a, b, c, d ); GetSystemInfo( &si );
    GetLogicalProcessorInformationEx( RelationProcessorCore, NULL, &len ); buf = malloc( len );
    GetLogicalProcessorInformationEx( RelationProcessorCore, (void *)buf, &len );
    for (p = buf; p < buf + len; p += ((SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX *)p)->Size)
        n += __builtin_popcountll( ((SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX *)p)->Processor.GroupMask[0].Mask );
    printf( "cpuid %u, GetSystemInfo %lu (mask %llx), processor information %u, active %lu\n", (b >> 16) & 255, si.dwNumberOfProcessors,
            (unsigned long long)si.dwActiveProcessorMask, n, GetActiveProcessorCount( ALL_PROCESSOR_GROUPS ) );
    return si.dwNumberOfProcessors != n;
}
