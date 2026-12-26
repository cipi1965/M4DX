// SPDX-License-Identifier: LGPL-3.0-or-later
//! Compressed frame captures (`m4dx-replay --pack`): the record stream of capture.bin cut into blocks, each compressed
//! with the system's LZFSE (libcompression), packed and unpacked on several threads.
//!
//! File: "M4DXCAPZ", block size u32, block count u32; then per block raw length u32, stored length u32 (equal: stored
//! as is) and offset u64; then the blocks.
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::mpsc::{Receiver, sync_channel};
use std::sync::{Arc, Mutex};

pub const MAGIC: &[u8; 8] = b"M4DXCAPZ";
const BLOCK: usize = 4 << 20;
const LZFSE: i32 = 0x801;

#[link(name = "compression")]
unsafe extern "C" {
    fn compression_encode_buffer(dst: *mut u8, dst_size: usize, src: *const u8, src_size: usize, scratch: *mut u8, algorithm: i32) -> usize;
    fn compression_decode_buffer(dst: *mut u8, dst_size: usize, src: *const u8, src_size: usize, scratch: *mut u8, algorithm: i32) -> usize;
}

fn threads() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(2, 10)
}

fn compress(raw: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; raw.len()];
    let n = unsafe { compression_encode_buffer(out.as_mut_ptr(), out.len(), raw.as_ptr(), raw.len(), std::ptr::null_mut(), LZFSE) };
    if n == 0 || n >= raw.len() {
        return raw.to_vec();
    }
    out.truncate(n);
    out
}

/// Runs `make(i)` for i in 0..n on several threads and hands the results over in order, at most `ahead` unread.
fn ordered<T: Send + 'static>(n: usize, ahead: usize, make: impl Fn(usize) -> T + Send + Sync + 'static) -> Vec<Receiver<T>> {
    let k = threads().min(n.max(1));
    let make = Arc::new(make);
    // Thread j makes blocks j, j+k, j+2k ... into its own bounded channel.
    (0..k)
        .map(|j| {
            let (tx, rx) = sync_channel(ahead.div_ceil(k).max(1));
            let make = make.clone();
            std::thread::spawn(move || {
                let mut i = j;
                while i < n && tx.send(make(i)).is_ok() {
                    i += k;
                }
            });
            rx
        })
        .collect()
}

/// Packs `src` (a capture.bin) into `dst`; returns (raw, stored) bytes.
pub fn pack(src: &Path, dst: &Path) -> io::Result<(u64, u64)> {
    let f = File::open(src)?;
    let len = f.metadata()?.len();
    let n = len.div_ceil(BLOCK as u64) as usize;
    let mut out = File::create(dst)?;
    let mut table = vec![0u8; 16 + 16 * n];
    table[..8].copy_from_slice(MAGIC);
    table[8..12].copy_from_slice(&(BLOCK as u32).to_le_bytes());
    table[12..16].copy_from_slice(&(n as u32).to_le_bytes());
    out.write_all(&table)?;
    let rx = ordered(n, 32, move |i| {
        let off = i as u64 * BLOCK as u64;
        let mut raw = vec![0u8; (len - off).min(BLOCK as u64) as usize];
        f.read_exact_at(&mut raw, off).map(|_| (raw.len(), compress(&raw)))
    });
    let mut at = table.len() as u64;
    for i in 0..n {
        let (raw, z) = rx[i % rx.len()].recv().map_err(io::Error::other)??;
        let e = 16 + 16 * i;
        table[e..e + 4].copy_from_slice(&(raw as u32).to_le_bytes());
        table[e + 4..e + 8].copy_from_slice(&(z.len() as u32).to_le_bytes());
        table[e + 8..e + 16].copy_from_slice(&at.to_le_bytes());
        out.write_all(&z)?;
        at += z.len() as u64;
    }
    out.seek(SeekFrom::Start(0))?;
    out.write_all(&table)?;
    out.sync_all()?;
    Ok((len, at))
}

/// The record stream of a packed capture.
pub struct Unpack {
    rx: Vec<Receiver<io::Result<Vec<u8>>>>,
    next: usize,
    blocks: usize,
    cur: Vec<u8>,
    pos: usize,
}

/// Opens a capture directory's record stream: capture.binz (packed) or capture.bin.
pub fn open(dir: &Path) -> io::Result<Box<dyn Read>> {
    let z = dir.join("capture.binz");
    if !z.exists() {
        return Ok(Box::new(io::BufReader::with_capacity(16 << 20, File::open(dir.join("capture.bin"))?)));
    }
    let f = File::open(&z)?;
    let mut h = [0u8; 16];
    f.read_exact_at(&mut h, 0)?;
    if &h[..8] != MAGIC {
        return Err(io::Error::other("capture.binz: not a packed capture"));
    }
    let n = u32::from_le_bytes(h[12..16].try_into().unwrap()) as usize;
    let mut table = vec![0u8; 16 * n];
    f.read_exact_at(&mut table, 16)?;
    let table = Mutex::new(table);
    let rx = ordered(n, 48, move |i| {
        let e: [u8; 16] = table.lock().unwrap()[16 * i..16 * i + 16].try_into().unwrap();
        let raw = u32::from_le_bytes(e[..4].try_into().unwrap()) as usize;
        let stored = u32::from_le_bytes(e[4..8].try_into().unwrap()) as usize;
        let at = u64::from_le_bytes(e[8..].try_into().unwrap());
        let mut z = vec![0u8; stored];
        f.read_exact_at(&mut z, at)?;
        if raw == stored {
            return Ok(z);
        }
        let mut out = vec![0u8; raw];
        let got = unsafe { compression_decode_buffer(out.as_mut_ptr(), raw, z.as_ptr(), stored, std::ptr::null_mut(), LZFSE) };
        if got != raw {
            return Err(io::Error::other(format!("capture.binz: block {i} is damaged")));
        }
        Ok(out)
    });
    Ok(Box::new(Unpack { rx, next: 0, blocks: n, cur: Vec::new(), pos: 0 }))
}

impl Read for Unpack {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos == self.cur.len() {
            if self.next == self.blocks {
                return Ok(0);
            }
            self.cur = self.rx[self.next % self.rx.len()].recv().map_err(io::Error::other)??;
            self.pos = 0;
            self.next += 1;
        }
        let n = buf.len().min(self.cur.len() - self.pos);
        buf[..n].copy_from_slice(&self.cur[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let dir = std::env::temp_dir().join(format!("m4dx-pack-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Zeros, a pattern and noise over three blocks and a bit.
        let mut x = 1u32;
        let raw: Vec<u8> = (0..3 * BLOCK + 12345)
            .map(|i| match i / BLOCK {
                0 => 0,
                1 => (i / 7) as u8,
                _ => {
                    x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                    (x >> 24) as u8
                }
            })
            .collect();
        std::fs::write(dir.join("capture.bin"), &raw).unwrap();
        let (a, b) = pack(&dir.join("capture.bin"), &dir.join("capture.binz")).unwrap();
        assert_eq!(a, raw.len() as u64);
        assert!(b < a);
        std::fs::remove_file(dir.join("capture.bin")).unwrap();
        let mut got = Vec::new();
        open(&dir).unwrap().read_to_end(&mut got).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(got == raw);
    }
}
