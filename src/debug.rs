/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! Built-in debugger (armed reports, host-call ring, stall detector), plus
//! helper functions that are "dead code" you can use in debug hacks.
#![allow(dead_code)]

use std::fs::File;

use crate::cpu::Cpu;
use crate::environment::Environment;
use crate::options::Options;
use crate::paths;
use std::fmt::Write as _;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// Built-in debugger. Everything here is inert unless the debugger is armed
// (`--debug-armed` or `TOUCHHLE_DEBUG_ARMED=1`). When it is off, each hook
// costs one relaxed atomic load.

/// Bit in [FLAGS]: verbose logging for the modules in [VERBOSE_MODULES].
const VERBOSE: u32 = 1 << 0;
/// Bit in [FLAGS]: the debugger is armed.
const ARMED: u32 = 1 << 1;
/// Bit in [FLAGS]: a snapshot was requested by the host shell.
const SNAPSHOT_REQ: u32 = 1 << 2;
/// Bit in [FLAGS]: an automatic report was already written this session.
const REPORT_WRITTEN: u32 = 1 << 3;

/// Host-call ring capacity: the most recent calls are kept.
const RING_LEN: usize = 128;
/// Words per host-call ring slot: linked function index, LR, r0, r1.
const RING_FIELDS: usize = 4;
/// Snapshots are written at most this often.
const SNAPSHOT_MIN_INTERVAL: Duration = Duration::from_secs(5);
/// Bytes of `touchHLE_log.txt` copied into each report.
const LOG_TAIL_BYTES: u64 = 64 * 1024;
/// Stop walking a corrupt frame-pointer chain after this many frames.
const MAX_BACKTRACE_FRAMES: usize = 256;
/// Verbose modules when `--debug-verbose-modules` is not given.
const DEFAULT_VERBOSE_MODULES: &[&str] = &["touchHLE::dyld", "touchHLE::objc"];

static FLAGS: AtomicU32 = AtomicU32::new(0);
/// Total host calls recorded while armed. Slot = count % [RING_LEN].
static RING_COUNT: AtomicU32 = AtomicU32::new(0);
static RING: [AtomicU32; RING_LEN * RING_FIELDS] =
    [const { AtomicU32::new(0) }; RING_LEN * RING_FIELDS];
/// Run-loop iterations while armed, for the slices/s figure.
static PROGRESS: AtomicU32 = AtomicU32::new(0);
/// Frames presented, for the stall detector and frames/s.
pub static FRAMES: AtomicU32 = AtomicU32::new(0);
/// Set by mem.rs on the first access to the null page; read by [service].
static NULL_PAGE_PENDING: AtomicBool = AtomicBool::new(false);
static NULL_PAGE_ADDR: AtomicU32 = AtomicU32::new(0);

static VERBOSE_MODULES: Mutex<Vec<String>> = Mutex::new(Vec::new());
static LAST_REPORT: Mutex<Option<PathBuf>> = Mutex::new(None);

/// State used only by [service] and [configure]. Not touched when disarmed.
struct Session {
    stall_secs: u64,
    last_frames: u32,
    /// When [FRAMES] last changed. `None` until the first frame, so a game
    /// that never presents is not reported as stalled.
    last_frame_at: Option<Instant>,
    stall_latched: bool,
    last_snapshot: Option<Instant>,
}

static SESSION: Mutex<Session> = Mutex::new(Session {
    stall_secs: 10,
    last_frames: 0,
    last_frame_at: None,
    stall_latched: false,
    last_snapshot: None,
});

/// Why a report is being written.
#[derive(Clone, Copy, Debug)]
pub enum FaultKind {
    UndefinedInstruction,
    MemoryError,
    /// Carries the first guest address that touched the null page.
    NullPage(u32),
    Panic,
    Stall,
    Snapshot,
}

impl FaultKind {
    fn label(self) -> &'static str {
        match self {
            FaultKind::UndefinedInstruction => "undefined-instruction",
            FaultKind::MemoryError => "memory-error",
            FaultKind::NullPage(_) => "null-page",
            FaultKind::Panic => "panic",
            FaultKind::Stall => "stall",
            FaultKind::Snapshot => "snapshot",
        }
    }

    /// Automatic reports are written once per session; snapshots are not.
    fn is_automatic(self) -> bool {
        !matches!(self, FaultKind::Snapshot)
    }
}

/// Apply the debugger options at the start of a session.
pub fn configure(options: &Options) {
    if options.debug_armed {
        FLAGS.fetch_or(ARMED, Relaxed);
    } else {
        FLAGS.fetch_and(!ARMED, Relaxed);
    }
    FLAGS.fetch_and(!REPORT_WRITTEN, Relaxed);
    RING_COUNT.store(0, Relaxed);
    PROGRESS.store(0, Relaxed);
    FRAMES.store(0, Relaxed);
    NULL_PAGE_PENDING.store(false, Relaxed);
    *VERBOSE_MODULES.lock().unwrap() = match &options.debug_verbose_modules {
        Some(modules) => modules.clone(),
        None => DEFAULT_VERBOSE_MODULES.iter().map(|m| m.to_string()).collect(),
    };
    let mut session = SESSION.lock().unwrap();
    *session = Session {
        stall_secs: u64::from(options.debug_stall_secs),
        last_frames: 0,
        last_frame_at: None,
        stall_latched: false,
        last_snapshot: None,
    };
}

/// Set and clear verbose logging. Only [VERBOSE] can change from the host
/// shell; the other bits are owned by the emulator.
pub fn set_flags(set_mask: u32, clear_mask: u32) {
    FLAGS.fetch_or(set_mask & VERBOSE, Relaxed);
    FLAGS.fetch_and(!(clear_mask & VERBOSE), Relaxed);
}

/// The current flag bits, for the host shell.
pub fn flags() -> u32 {
    FLAGS.load(Relaxed)
}

/// Ask [service] to write a snapshot at the next run-loop iteration.
pub fn request_snapshot() {
    FLAGS.fetch_or(SNAPSHOT_REQ, Relaxed);
}

/// Path of the most recent report written this process, if any.
pub fn last_report() -> Option<PathBuf> {
    LAST_REPORT.lock().unwrap().clone()
}

#[inline(always)]
pub fn armed() -> bool {
    FLAGS.load(Relaxed) & ARMED != 0
}

/// Whether `log_dbg!` should print for `module`.
#[inline(always)]
pub fn verbose_for(module: &str) -> bool {
    FLAGS.load(Relaxed) & VERBOSE != 0
        && VERBOSE_MODULES
            .lock()
            .unwrap()
            .iter()
            .any(|m| m == module)
}

/// Record a call to a linked host function. Called from the SVC dispatch on
/// the emulator thread, the only thread that makes these calls.
#[inline(always)]
pub fn note_host_call(linked_index: u32, cpu: &Cpu) {
    if !armed() {
        return;
    }
    record_host_call(linked_index, cpu);
}

#[inline(never)]
fn record_host_call(linked_index: u32, cpu: &Cpu) {
    let regs = cpu.regs();
    let count = RING_COUNT.load(Relaxed);
    let slot = (count as usize % RING_LEN) * RING_FIELDS;
    RING[slot].store(linked_index, Relaxed);
    RING[slot + 1].store(regs[Cpu::LR], Relaxed);
    RING[slot + 2].store(regs[0], Relaxed);
    RING[slot + 3].store(regs[1], Relaxed);
    RING_COUNT.store(count.wrapping_add(1), Relaxed);
}

/// Note the first guest access to the null page. Called from mem.rs, which has
/// no access to the environment, so the report is written by [service].
#[cold]
pub fn note_null_page(addr: u32) {
    if armed() {
        NULL_PAGE_ADDR.store(addr, Relaxed);
        NULL_PAGE_PENDING.store(true, Relaxed);
    }
}

/// Ring slot offsets for the last `count` host calls, oldest first.
fn ring_slots(count: u32) -> impl Iterator<Item = usize> {
    let start = count.saturating_sub(RING_LEN as u32);
    (start..count).map(|i| (i as usize % RING_LEN) * RING_FIELDS)
}

/// Run once per emulator run-loop iteration. Handles snapshot requests, a
/// pending null-page access, and the stall detector.
#[inline(always)]
pub fn service(env: &Environment) {
    if !armed() {
        return;
    }
    service_armed(env);
}

#[inline(never)]
fn service_armed(env: &Environment) {
    PROGRESS.fetch_add(1, Relaxed);
    let now = Instant::now();
    let frames = FRAMES.load(Relaxed);
    let snapshot_requested = FLAGS.fetch_and(!SNAPSHOT_REQ, Relaxed) & SNAPSHOT_REQ != 0;

    // Decide under the lock, but call [on_fault] after releasing it:
    // writing a report may log, and must not re-enter this lock.
    let mut stall = false;
    let mut snapshot = false;
    {
        let mut session = SESSION.lock().unwrap();
        if frames != session.last_frames {
            session.last_frames = frames;
            session.last_frame_at = Some(now);
            session.stall_latched = false;
        } else if let Some(last) = session.last_frame_at {
            let limit = Duration::from_secs(session.stall_secs);
            if !session.stall_latched && now.duration_since(last) >= limit {
                session.stall_latched = true;
                stall = true;
            }
        }
        if snapshot_requested
            && session
                .last_snapshot
                .is_none_or(|t| now.duration_since(t) >= SNAPSHOT_MIN_INTERVAL)
        {
            session.last_snapshot = Some(now);
            snapshot = true;
        }
    }

    if NULL_PAGE_PENDING.swap(false, Relaxed) {
        let addr = NULL_PAGE_ADDR.load(Relaxed);
        on_fault(env, FaultKind::NullPage(addr));
    }
    if stall {
        on_fault(env, FaultKind::Stall);
    }
    if snapshot {
        on_fault(env, FaultKind::Snapshot);
    }
}

/// Write a report for `kind`. Automatic kinds are latched to one report per
/// session. Callers on the crash path must wrap this in `catch_unwind`.
pub fn on_fault(env: &Environment, kind: FaultKind) {
    if kind.is_automatic() && FLAGS.fetch_or(REPORT_WRITTEN, Relaxed) & REPORT_WRITTEN != 0 {
        return;
    }
    write_report(env, kind);
}

fn write_report(env: &Environment, kind: FaultKind) {
    let bundle_id: String = env
        .bundle
        .bundle_identifier()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let stamp = format_utc_stamp(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64),
    );
    let path = paths::user_data_base_path().join(format!(
        "applesauce_debug_{}_{}_{}.txt",
        bundle_id,
        stamp,
        kind.label()
    ));
    let text = build_report(env, kind, &bundle_id);
    match std::fs::write(&path, text) {
        Ok(()) => {
            echo!("touchHLE debugger: wrote {}", path.display());
            *LAST_REPORT.lock().unwrap() = Some(path);
        }
        Err(e) => echo!("touchHLE debugger: could not write {}: {}", path.display(), e),
    }
}

/// Format Unix seconds as a UTC `yyyymmdd-hhmmss` stamp.
fn format_utc_stamp(secs: i64) -> String {
    // Civil date from days since 1970-01-01 (H. Hinnant's algorithm).
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        year,
        month,
        day,
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Guest addresses of one thread's stack: PC, LR, then the saved frame-pointer
/// chain. The walk ends after a thread-exit address, which is included. It
/// also ends when the frame pointer leaves the thread's stack.
fn guest_backtrace(env: &Environment, tid: usize) -> Vec<u32> {
    let Some(thread) = env.threads.get(tid) else {
        return Vec::new();
    };
    let Some(stack) = thread.stack.clone() else {
        return Vec::new();
    };
    let (regs, cpsr) = if env.current_thread == tid {
        (*env.cpu.regs(), env.cpu.cpsr())
    } else {
        match thread.guest_context.as_ref() {
            Some(ctx) => (ctx.regs, ctx.cpsr),
            None => return Vec::new(),
        }
    };
    let thumb = (cpsr & Cpu::CPSR_THUMB) == Cpu::CPSR_THUMB;
    let pc = regs[Cpu::PC] | u32::from(thumb);
    let thread_exit = env.dyld.thread_exit_routine().addr_with_thumb_bit();
    let mut frames = vec![pc, regs[Cpu::LR]];
    if regs[Cpu::LR] == thread_exit {
        return frames;
    }
    let mut fp: crate::mem::ConstPtr<u8> =
        crate::mem::Ptr::from_bits(regs[crate::abi::FRAME_POINTER]);
    while stack.contains(&fp.to_bits()) && frames.len() < MAX_BACKTRACE_FRAMES {
        let lr: u32 = env.mem.read((fp + 4).cast());
        fp = env.mem.read(fp.cast());
        frames.push(lr);
        if lr == thread_exit {
            break;
        }
    }
    frames
}

/// Exported guest symbols sorted by address, for nearest-symbol lookup.
struct SymbolIndex<'a> {
    /// (start, end, image name), one per loaded image.
    images: Vec<(u32, u32, &'a str)>,
    /// (address without the Thumb bit, symbol name, image index).
    symbols: Vec<(u32, &'a str, usize)>,
}

impl<'a> SymbolIndex<'a> {
    fn new(env: &'a Environment) -> Self {
        let mut images = Vec::new();
        let mut symbols = Vec::new();
        for bin in &env.bins {
            let lo = bin.sections.iter().map(|s| s.addr).min();
            let hi = bin.sections.iter().map(|s| s.addr + s.size).max();
            let Some((lo, hi)) = lo.zip(hi) else {
                continue;
            };
            let index = images.len();
            images.push((lo, hi, bin.name.as_str()));
            for (name, &addr) in &bin.exported_symbols {
                symbols.push((addr & !1, name.as_str(), index));
            }
        }
        symbols.sort_unstable_by_key(|&(addr, _, _)| addr);
        SymbolIndex { images, symbols }
    }

    /// `image name`, `symbol+0xoff` or `[host function]` for one address.
    fn describe(&self, env: &Environment, addr: u32) -> String {
        if addr == env.dyld.return_to_host_routine().addr_with_thumb_bit() {
            return "[host function]".to_string();
        }
        if addr == env.dyld.thread_exit_routine().addr_with_thumb_bit() {
            return "[thread exit]".to_string();
        }
        let addr = addr & !1;
        let Some(image) = self
            .images
            .iter()
            .position(|&(lo, hi, _)| addr >= lo && addr < hi)
        else {
            return "(no image)".to_string();
        };
        let image_name = self.images[image].2;
        let nearest = self.symbols.partition_point(|&(a, _, _)| a <= addr);
        match self.symbols[..nearest]
            .iter()
            .rev()
            .find(|&&(_, _, i)| i == image)
        {
            Some(&(start, name, _)) => format!("{} {}+{:#x}", image_name, name, addr - start),
            None => format!("{image_name} (no export)"),
        }
    }
}

/// The text of one report: header, registers, backtraces, host calls, image
/// map and the tail of the log. Snapshot screenshots are not included.
fn build_report(env: &Environment, kind: FaultKind, bundle_id: &str) -> String {
    let mut out = String::new();
    let elapsed = env.startup_time.elapsed().as_secs_f64().max(f64::EPSILON);
    let frames = FRAMES.load(Relaxed);
    let slices = PROGRESS.load(Relaxed);
    #[cfg(target_os = "ios")]
    let host_fps = format!("{:.1}", crate::host_fps());
    #[cfg(not(target_os = "ios"))]
    let host_fps = "n/a".to_string();

    let _ = writeln!(out, "== header");
    let _ = writeln!(out, "kind: {kind:?}");
    let _ = writeln!(out, "build: touchHLE {}", env!("CARGO_PKG_VERSION"));
    let _ = writeln!(out, "bundle: {bundle_id}");
    let _ = writeln!(
        out,
        "options: fps_limit={:?} popup_errors={} debug_armed={} stall_secs={}",
        env.options.fps_limit,
        env.options.popup_errors,
        env.options.debug_armed,
        env.options.debug_stall_secs
    );
    let _ = writeln!(out, "elapsed: {elapsed:.1} s");
    let _ = writeln!(out, "fps (host, last reported): {host_fps}");
    let _ = writeln!(out, "frames: {} ({:.2}/s)", frames, f64::from(frames) / elapsed);
    let _ = writeln!(out, "run-loop slices: {} ({:.1}/s)", slices, f64::from(slices) / elapsed);
    let _ = writeln!(out, "current thread: {}", env.current_thread);

    let _ = writeln!(out, "\n== registers");
    for (tid, thread) in env.threads.iter().enumerate() {
        if !thread.active {
            continue;
        }
        let (regs, cpsr) = if env.current_thread == tid {
            (*env.cpu.regs(), env.cpu.cpsr())
        } else {
            match thread.guest_context.as_ref() {
                Some(ctx) => (ctx.regs, ctx.cpsr),
                None => continue,
            }
        };
        let _ = writeln!(
            out,
            "thread {tid} (blocked by {:?}) cpsr={cpsr:#010x}",
            thread.blocked_by
        );
        for (i, chunk) in regs.chunks(4).enumerate() {
            let line: Vec<String> = chunk
                .iter()
                .enumerate()
                .map(|(j, v)| format!("r{:<2}={:#010x}", i * 4 + j, v))
                .collect();
            let _ = writeln!(out, "  {}", line.join("  "));
        }
    }

    let symbols = SymbolIndex::new(env);
    let _ = writeln!(out, "\n== backtraces (raw address, then symbol)");
    for (tid, thread) in env.threads.iter().enumerate() {
        if !thread.active {
            continue;
        }
        let _ = writeln!(out, "thread {tid}:");
        for (i, addr) in guest_backtrace(env, tid).into_iter().enumerate() {
            let _ = writeln!(out, "  {:2}. {:#010x}  {}", i, addr, symbols.describe(env, addr));
        }
    }

    let count = RING_COUNT.load(Relaxed);
    let _ = writeln!(out, "\n== last host calls (oldest first, {} recorded)", count);
    for slot in ring_slots(count) {
        let index = RING[slot].load(Relaxed);
        let name = env.dyld.linked_host_function_name(index).unwrap_or("?");
        let _ = writeln!(
            out,
            "  {name}  lr={:#010x} r0={:#010x} r1={:#010x}",
            RING[slot + 1].load(Relaxed),
            RING[slot + 2].load(Relaxed),
            RING[slot + 3].load(Relaxed),
        );
    }

    let _ = writeln!(out, "\n== images");
    for (lo, hi, name) in &symbols.images {
        let _ = writeln!(out, "  {name}  {lo:#010x}..{hi:#010x}");
    }

    let _ = writeln!(out, "\n== touchHLE_log.txt (last {} bytes)", LOG_TAIL_BYTES);
    out.push_str(&log_tail());
    out
}

/// The last [LOG_TAIL_BYTES] bytes of `touchHLE_log.txt`, read from disk.
fn log_tail() -> String {
    let path = paths::user_data_base_path().join("touchHLE_log.txt");
    let Ok(mut file) = File::open(&path) else {
        return format!("(could not open {})\n", path.display());
    };
    let len = file.metadata().map_or(0, |m| m.len());
    let mut buf = Vec::new();
    if file.seek(SeekFrom::Start(len.saturating_sub(LOG_TAIL_BYTES))).is_err()
        || file.read_to_end(&mut buf).is_err()
    {
        return format!("(could not read {})\n", path.display());
    }
    String::from_utf8_lossy(&buf).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_stamp_matches_known_epoch_values() {
        assert_eq!(format_utc_stamp(0), "19700101-000000");
        assert_eq!(format_utc_stamp(1_000_000_000), "20010909-014640");
    }

    #[test]
    fn ring_yields_last_128_slots_oldest_first() {
        let slots: Vec<usize> = ring_slots(130).collect();
        assert_eq!(slots.len(), RING_LEN);
        assert_eq!(slots[0], 2 * RING_FIELDS);
        assert_eq!(slots[RING_LEN - 1], 129 % RING_LEN * RING_FIELDS);
        assert_eq!(ring_slots(3).collect::<Vec<_>>(), vec![0, 4, 8]);
    }
}

/// Dump RGB8 pixel data to a file in PPM format.
pub fn write_ppm(path: &str, width: u32, height: u32, pixels: &[u8]) {
    use std::io::Write;

    let mut file = File::create(path).unwrap();
    writeln!(file, "P6 {width} {height} 255").unwrap();
    file.write_all(pixels).unwrap();
}

/// Convert RGBA8 pixel data to RGB8 pixel data by discarding alpha component.
/// Useful with [write_ppm] for example.
pub fn rgba8_to_rgb8(pixels: &[u8]) -> Vec<u8> {
    assert!(pixels.len().is_multiple_of(4));
    let mut res = Vec::with_capacity((pixels.len() / 4) * 3);
    for rgba in pixels.chunks(4) {
        res.extend_from_slice(&rgba[..3]);
    }
    res
}

/// Dump a region of the current OpenGL ES framebuffer to a file.
pub fn dump_framebuffer(
    path: &str,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    gles: &mut dyn crate::gles::GLES,
) {
    let mut rgba8_pixels = Vec::<u8>::with_capacity(width as usize * height as usize * 4);
    // 0x7F grey chosen to make missing data obvious: it's more likely to
    // contrast with typical backgrounds like black or white
    rgba8_pixels.resize(rgba8_pixels.capacity(), 0x7F);
    unsafe {
        gles.ReadPixels(
            x.try_into().unwrap(),
            y.try_into().unwrap(),
            width.try_into().unwrap(),
            height.try_into().unwrap(),
            crate::gles::gles11_raw::RGBA,
            crate::gles::gles11_raw::UNSIGNED_BYTE,
            rgba8_pixels.as_mut_ptr() as *mut _,
        );
        rgba8_pixels.set_len(rgba8_pixels.capacity());
    }
    write_ppm(path, width, height, &rgba8_to_rgb8(&rgba8_pixels));
}
