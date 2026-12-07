//! A line-protocol memory reader for a 32-bit game, driven by probe.py.
//!
//! Reading is the bottleneck when looking for a car's position triple in a
//! 678 MB process, and an injected scripting agent pays a heavy price for it.
//! This tool uses `ReadProcessMemory` directly, in 4 MB chunks, and scans the
//! chunks in a tight loop. It holds no dependencies beyond the Win32 API, and
//! timestamps with `QueryPerformanceCounter`, the same system-wide counter the
//! telemetry logger uses, so its samples line up with the datagrams exactly.
//!
//! Commands (one per line on stdin, replies on stdout, flushed per command):
//!
//! ```text
//! regions                      -> ok <count> <megabytes>
//! scan <x> <y> <z> <tolerance> -> hit <address> <x> <y> <z> ... ; ok <count>
//! read <address>[,<address>..] -> val <address> <x> <y> <z> <qpc> ...
//! peek <address> <bytes>       -> hex <bytes> ; ok
//! quit
//! ```
//!
//! `scan` finds 4-byte-aligned float triples within `tolerance` of the given
//! point. Addresses are hexadecimal.

use std::io::{self, BufRead, BufWriter, Write};
use std::mem::size_of;

type Handle = *mut core::ffi::c_void;

const PROCESS_VM_READ: u32 = 0x0010;
const PROCESS_QUERY_INFORMATION: u32 = 0x0400;
const PROCESS_SUSPEND_RESUME: u32 = 0x0800;

const MEM_COMMIT: u32 = 0x1000;
const PAGE_NOACCESS: u32 = 0x01;
const PAGE_GUARD: u32 = 0x100;

const CHUNK: usize = 4 * 1024 * 1024;

/// A scan near small numbers (the tile-local frame) can match tens of
/// millions of floats. Cap the list so a broad search cannot flood the
/// caller with gigabytes of text.
const MAX_HITS: usize = 4096;

#[repr(C)]
struct MemoryBasicInformation {
    base_address: *mut u8,
    allocation_base: *mut u8,
    allocation_protect: u32,
    partition_id: u16,
    region_size: usize,
    state: u32,
    protect: u32,
    typ: u32,
}

extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
    fn CloseHandle(handle: Handle) -> i32;
    fn VirtualQueryEx(
        process: Handle,
        address: *const u8,
        information: *mut MemoryBasicInformation,
        length: usize,
    ) -> usize;
    fn ReadProcessMemory(
        process: Handle,
        address: *const u8,
        buffer: *mut u8,
        size: usize,
        read: *mut usize,
    ) -> i32;
    fn QueryPerformanceCounter(value: *mut i64) -> i32;
    fn QueryPerformanceFrequency(value: *mut i64) -> i32;
}

#[link(name = "ntdll")]
extern "system" {
    fn NtSuspendProcess(process: Handle) -> i32;
    fn NtResumeProcess(process: Handle) -> i32;
}

fn qpc() -> i64 {
    let mut value = 0i64;
    unsafe {
        QueryPerformanceCounter(&mut value);
    }
    value
}

fn readable(protect: u32) -> bool {
    if protect & PAGE_GUARD != 0 {
        return false;
    }
    let base = protect & 0xff;
    base != PAGE_NOACCESS
}

struct Region {
    base: usize,
    size: usize,
    state: u32,
    protect: u32,
}

fn regions(process: Handle) -> Vec<Region> {
    let mut out = Vec::new();
    let mut address: usize = 0;
    loop {
        let mut information = MemoryBasicInformation {
            base_address: core::ptr::null_mut(),
            allocation_base: core::ptr::null_mut(),
            allocation_protect: 0,
            partition_id: 0,
            region_size: 0,
            state: 0,
            protect: 0,
            typ: 0,
        };
        let length = unsafe {
            VirtualQueryEx(
                process,
                address as *const u8,
                &mut information,
                size_of::<MemoryBasicInformation>(),
            )
        };
        if length == 0 {
            break;
        }
        let base = information.base_address as usize;
        let size = information.region_size;
        if information.state == MEM_COMMIT && readable(information.protect) && size > 0 {
            out.push(Region {
                base,
                size,
                state: information.state,
                protect: information.protect,
            });
        }
        let next = base.saturating_add(size);
        if next <= address {
            break;
        }
        address = next;
    }
    out
}

fn scan(
    process: Handle,
    regions: &[Region],
    cx: f32,
    cy: f32,
    cz: f32,
    tolerance: f32,
    max_hits: usize,
) -> Vec<(usize, f32, f32, f32)> {
    let mut hits = Vec::new();
    let mut buffer = vec![0u8; CHUNK];
    'regions: for region in regions {
        let mut offset = 0usize;
        while offset < region.size {
            let want = (region.size - offset).min(CHUNK);
            let address = region.base + offset;
            let mut read = 0usize;
            let ok = unsafe {
                ReadProcessMemory(
                    process,
                    address as *const u8,
                    buffer.as_mut_ptr(),
                    want,
                    &mut read,
                )
            };
            if read >= 12 {
                // Floats are 4-byte aligned in the target, wherever the region
                // starts. ReadProcessMemory can return a partial tail, so scan
                // only what was actually read.
                let start = (4 - (address & 3)) & 3;
                let mut index = start;
                while index + 12 <= read {
                    // SAFETY: the buffer has `read` initialised bytes.
                    let value = unsafe {
                        let pointer = buffer.as_ptr().add(index) as *const f32;
                        core::ptr::read_unaligned(pointer)
                    };
                    if (value - cx).abs() <= tolerance && value.is_finite() {
                        let y = unsafe {
                            core::ptr::read_unaligned(buffer.as_ptr().add(index + 4) as *const f32)
                        };
                        if (y - cy).abs() <= tolerance && y.is_finite() {
                            let z = unsafe {
                                core::ptr::read_unaligned(
                                    buffer.as_ptr().add(index + 8) as *const f32
                                )
                            };
                            if (z - cz).abs() <= tolerance && z.is_finite() {
                                hits.push((address + index, value, y, z));
                                if hits.len() >= max_hits {
                                    break 'regions;
                                }
                            }
                        }
                    }
                    index += 4;
                }
            }
            let advance = if ok != 0 || read > 0 { read } else { want.min(64 * 1024) };
            offset += advance.max(1);
        }
    }
    hits
}

fn find_bytes(process: Handle, regions: &[Region], needle: &[u8], max: usize) -> Vec<usize> {
    let mut out = Vec::new();
    if needle.is_empty() {
        return out;
    }
    let mut buffer = vec![0u8; CHUNK];
    'regions: for region in regions {
        let mut offset = 0usize;
        while offset < region.size {
            let want = (region.size - offset).min(CHUNK);
            let address = region.base + offset;
            let mut read = 0usize;
            let ok = unsafe {
                ReadProcessMemory(
                    process,
                    address as *const u8,
                    buffer.as_mut_ptr(),
                    want,
                    &mut read,
                )
            };
            if read >= needle.len() {
                let haystack = &buffer[..read];
                let last = haystack.len() - needle.len();
                for index in 0..=last {
                    if &haystack[index..index + needle.len()] == needle {
                        out.push(address + index);
                        if out.len() >= max {
                            break 'regions;
                        }
                    }
                }
            }
            let advance = if ok != 0 || read > 0 { read } else { want.min(64 * 1024) };
            offset += advance.max(1);
        }
    }
    out
}

fn read_triples(process: Handle, addresses: &[usize]) -> Vec<(usize, f32, f32, f32)> {
    let mut values = Vec::with_capacity(addresses.len());
    let mut buffer = [0u8; 12];
    for &address in addresses {
        let mut read = 0usize;
        let ok = unsafe {
            ReadProcessMemory(
                process,
                address as *const u8,
                buffer.as_mut_ptr(),
                12,
                &mut read,
            )
        };
        if ok != 0 && read == 12 {
            let x = f32::from_ne_bytes(buffer[0..4].try_into().unwrap());
            let y = f32::from_ne_bytes(buffer[4..8].try_into().unwrap());
            let z = f32::from_ne_bytes(buffer[8..12].try_into().unwrap());
            values.push((address, x, y, z));
        }
    }
    values
}

fn parse_address(text: &str) -> Option<usize> {
    usize::from_str_radix(text.trim_start_matches("0x"), 16).ok()
}

fn main() {
    let mut arguments = std::env::args().skip(1);
    let pid: u32 = match arguments.next().and_then(|text| text.parse().ok()) {
        Some(pid) => pid,
        None => {
            eprintln!("usage: memscan <pid>");
            std::process::exit(2);
        }
    };
    let process = unsafe {
        OpenProcess(
            PROCESS_VM_READ | PROCESS_QUERY_INFORMATION | PROCESS_SUSPEND_RESUME,
            0,
            pid,
        )
    };
    if process.is_null() {
        eprintln!("OpenProcess failed for pid {pid}");
        std::process::exit(1);
    }

    let mut frequency = 0i64;
    unsafe {
        QueryPerformanceFrequency(&mut frequency);
    }
    println!("ok pid {pid} qpc {frequency}");
    io::stdout().flush().ok();

    let mut current = regions(process);
    let stdin = io::stdin();
    let mut out = BufWriter::new(io::stdout().lock());

    for line in stdin.lock().lines() {
        let line = match line {
            Ok(line) => line,
            Err(_) => break,
        };
        let mut words = line.split_whitespace();
        match words.next().unwrap_or("") {
            "regions" => {
                current = regions(process);
                let verbose = words.next().is_some();
                if verbose {
                    for region in &current {
                        writeln!(out, "region {:x} {} {:x} {:x}", region.base, region.size, region.state, region.protect).ok();
                    }
                }
                let bytes: usize = current.iter().map(|region| region.size).sum();
                writeln!(out, "ok {} {}", current.len(), bytes >> 20).ok();
            }
            "scan" => {
                let mut parsed: Vec<f32> = Vec::new();
                let mut freeze = false;
                for word in words.by_ref() {
                    if word == "freeze" {
                        freeze = true;
                    } else if let Ok(value) = word.parse() {
                        parsed.push(value);
                    }
                }
                if parsed.len() < 4 {
                    writeln!(out, "error usage: scan <x> <y> <z> <tolerance> [freeze] [max_hits]").ok();
                } else {
                    let max_hits = parsed
                        .get(4)
                        .map(|value| *value as usize)
                        .unwrap_or(MAX_HITS)
                        .max(1);
                    if freeze {
                        unsafe {
                            NtSuspendProcess(process);
                        }
                    }
                    let hits = scan(
                        process,
                        &current,
                        parsed[0],
                        parsed[1],
                        parsed[2],
                        parsed[3],
                        max_hits,
                    );
                    if freeze {
                        unsafe {
                            NtResumeProcess(process);
                        }
                    }
                    for (address, x, y, z) in &hits {
                        writeln!(out, "hit {address:x} {x} {y} {z}").ok();
                    }
                    writeln!(out, "ok {}", hits.len()).ok();
                }
            }
            "suspend" => {
                let status = unsafe { NtSuspendProcess(process) };
                writeln!(out, "ok {status}").ok();
            }
            "resume" => {
                let status = unsafe { NtResumeProcess(process) };
                writeln!(out, "ok {status}").ok();
            }
            "find" => {
                let hex = words.next().unwrap_or("");
                let needle: Vec<u8> = (0..hex.len() / 2)
                    .filter_map(|index| u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).ok())
                    .collect();
                if needle.is_empty() {
                    writeln!(out, "error usage: find <hex bytes>").ok();
                } else {
                    let hits = find_bytes(process, &current, &needle, 2000);
                    for address in &hits {
                        writeln!(out, "at {address:x}").ok();
                    }
                    writeln!(out, "ok {}", hits.len()).ok();
                }
            }
            "read" => {
                let addresses: Vec<usize> = words.filter_map(parse_address).collect();
                let timestamp = qpc();
                for (address, x, y, z) in read_triples(process, &addresses) {
                    writeln!(out, "val {address:x} {x} {y} {z} {timestamp}").ok();
                }
                writeln!(out, "ok {}", addresses.len()).ok();
            }
            "peek" => {
                let address = words.next().and_then(parse_address);
                let count: usize = words.next().and_then(|word| word.parse().ok()).unwrap_or(64);
                let count = count.min(4096);
                match address {
                    Some(address) => {
                        let mut buffer = vec![0u8; count];
                        let mut read = 0usize;
                        let ok = unsafe {
                            ReadProcessMemory(
                                process,
                                address as *const u8,
                                buffer.as_mut_ptr(),
                                count,
                                &mut read,
                            )
                        };
                        if ok != 0 {
                            let hex: String =
                                buffer[..read].iter().map(|byte| format!("{byte:02x}")).collect();
                            writeln!(out, "hex {hex}").ok();
                        }
                        writeln!(out, "ok {read}").ok();
                    }
                    None => {
                        writeln!(out, "error usage: peek <address> <bytes>").ok();
                    }
                }
            }
            "quit" | "" => break,
            other => {
                writeln!(out, "error unknown command {other}").ok();
            }
        }
        out.flush().ok();
    }

    unsafe {
        CloseHandle(process);
    }
}
