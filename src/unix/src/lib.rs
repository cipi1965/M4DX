// SPDX-License-Identifier: LGPL-2.1-or-later
//! M4DX unix side, loaded by Wine's ntdll as `m4dxbridge.so` next to `m4dxbridge.dll`.
//!
//! Wine finds the entry points through the exported `__wine_unix_call_funcs` table:
//! the PE side calls entry N with a pointer to the parameter struct for call N.
#![allow(non_camel_case_types, non_upper_case_globals, non_snake_case, dead_code)]

use core::ffi::c_void;
use objc2_metal::{MTLCreateSystemDefaultDevice, MTLDevice, MTLGPUFamily};

pub mod wire {
    include!(concat!(env!("OUT_DIR"), "/unixcalls.rs"));
}

type NTSTATUS = u32;
const STATUS_SUCCESS: NTSTATUS = 0;
const STATUS_INVALID_PARAMETER: NTSTATUS = 0xC000_000D;
const STATUS_NOT_SUPPORTED: NTSTATUS = 0xC000_00BB;

type UnixEntry = unsafe extern "C" fn(*mut c_void) -> NTSTATUS;

unsafe extern "C" fn probe(args: *mut c_void) -> NTSTATUS {
    let Some(p) = (unsafe { (args as *mut wire::m4dx_probe_params).as_mut() }) else {
        return STATUS_INVALID_PARAMETER;
    };
    p.unix_wire_version = wire::M4DX_WIRE_VERSION;
    p.unix_arch = if cfg!(target_arch = "x86_64") { 1 } else if cfg!(target_arch = "aarch64") { 2 } else { 0 };
    p.device_name = [0; 128];
    let Some(dev) = MTLCreateSystemDefaultDevice() else {
        return STATUS_NOT_SUPPORTED;
    };
    p.metal4 = dev.supportsFamily(MTLGPUFamily::Metal4) as u32;
    let name = dev.name().to_string();
    let n = name.len().min(p.device_name.len() - 1);
    for (dst, src) in p.device_name.iter_mut().zip(name.as_bytes()[..n].iter()) {
        *dst = *src as _;
    }
    if p.wire_version != wire::M4DX_WIRE_VERSION { STATUS_NOT_SUPPORTED } else { STATUS_SUCCESS }
}

/// Wine's unix call table. Order must match `enum m4dx_unix_call` in unixcalls.h.
#[unsafe(no_mangle)]
pub static __wine_unix_call_funcs: [UnixEntry; wire::M4DX_CALL_COUNT as usize] = [probe];
