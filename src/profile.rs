/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! Opt-in time-split profiler for the emulator run loop.
//!
//! Enabled by `TOUCHHLE_PROFILE=1`. Every [WINDOW] it logs how wall time was
//! divided between guest code (the JIT), host functions called by the guest,
//! and everything else (scheduler, compositor, waiting), plus the process CPU
//! use and the slowest host functions. Disabled, each hook is one relaxed load.
//!
//! Only the emulator thread calls the hooks; the mutex is uncontended.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(5);
const TOP_FUNCTIONS: usize = 8;

static ENABLED: AtomicBool = AtomicBool::new(false);
/// Nanoseconds already attributed to guest slices or host calls (exclusive of
/// nested work). A host call that re-enters the guest, as `objc_msgSend`
/// does, subtracts what happened inside it so the split adds up to 100%.
static ACCOUNTED_NS: AtomicU64 = AtomicU64::new(0);
static STATE: Mutex<Option<State>> = Mutex::new(None);

struct State {
    window_start: Instant,
    cpu_start: Duration,
    thread_cpu_start: Duration,
    frames_start: u32,
    guest_ns: u64,
    host_ns: u64,
    guest_ticks: u64,
    slices: u64,
    /// Indexed by linked host function: (nanoseconds, calls).
    per_function: Vec<(u64, u32)>,
    /// Slow host-implemented Objective-C methods, by "Class selector".
    methods: std::collections::HashMap<String, (u64, u32)>,
    fast_method_ns: u64,
    fast_method_calls: u32,
}

impl State {
    fn new() -> Self {
        State {
            window_start: Instant::now(),
            cpu_start: process_cpu_time(),
            thread_cpu_start: thread_cpu_time(),
            frames_start: crate::gles::present::GAME_FRAMES.load(Relaxed),
            guest_ns: 0,
            host_ns: 0,
            guest_ticks: 0,
            slices: 0,
            per_function: Vec::new(),
            methods: std::collections::HashMap::new(),
            fast_method_ns: 0,
            fast_method_calls: 0,
        }
    }
}

/// Read `TOUCHHLE_PROFILE` and reset the counters. Call at session start.
pub fn init() {
    let on = std::env::var_os("TOUCHHLE_PROFILE").is_some_and(|v| v == "1");
    ENABLED.store(on, Relaxed);
    *STATE.lock().unwrap() = on.then(State::new);
}

/// Start of a timed section, or `None` when profiling is off.
#[inline(always)]
pub fn start() -> Option<(Instant, u64)> {
    if ENABLED.load(Relaxed) {
        Some((Instant::now(), ACCOUNTED_NS.load(Relaxed)))
    } else {
        None
    }
}

/// End of a guest-code slice that executed `ticks` ticks.
#[inline(always)]
pub fn end_guest(t0: Option<(Instant, u64)>, ticks: u64) {
    if let Some((t0, _)) = t0 {
        end_guest_slow(t0, ticks);
    }
}

#[inline(never)]
fn end_guest_slow(t0: Instant, ticks: u64) {
    let ns = t0.elapsed().as_nanos() as u64;
    ACCOUNTED_NS.fetch_add(ns, Relaxed);
    if let Some(s) = STATE.lock().unwrap().as_mut() {
        s.guest_ns += ns;
        s.guest_ticks += ticks;
        s.slices += 1;
    }
}

/// End of a host function call. `index` is the linked host function index.
#[inline(always)]
pub fn end_host(t0: Option<(Instant, u64)>, index: u32) {
    if let Some((t0, accounted_before)) = t0 {
        end_host_slow(t0, accounted_before, index);
    }
}

#[inline(never)]
fn end_host_slow(t0: Instant, accounted_before: u64, index: u32) {
    let nested = ACCOUNTED_NS.load(Relaxed).saturating_sub(accounted_before);
    let ns = (t0.elapsed().as_nanos() as u64).saturating_sub(nested);
    ACCOUNTED_NS.fetch_add(ns, Relaxed);
    if let Some(s) = STATE.lock().unwrap().as_mut() {
        s.host_ns += ns;
        let i = index as usize;
        if s.per_function.len() <= i {
            s.per_function.resize(i + 1, (0, 0));
        }
        let e = &mut s.per_function[i];
        e.0 += ns;
        e.1 += 1;
    }
}

/// Host-implemented Objective-C methods faster than this are lumped together.
const SLOW_METHOD_NS: u64 = 50_000;

/// End of a host-implemented Objective-C method called through `objc_msgSend`.
/// `label` builds "Class selector" and runs only for slow calls.
#[inline(always)]
pub fn end_method(t0: Option<(Instant, u64)>, label: impl FnOnce() -> String) {
    if let Some((t0, accounted_before)) = t0 {
        end_method_slow(t0, accounted_before, label);
    }
}

#[inline(never)]
fn end_method_slow(t0: Instant, accounted_before: u64, label: impl FnOnce() -> String) {
    let nested = ACCOUNTED_NS.load(Relaxed).saturating_sub(accounted_before);
    let ns = (t0.elapsed().as_nanos() as u64).saturating_sub(nested);
    ACCOUNTED_NS.fetch_add(ns, Relaxed);
    let key = (ns >= SLOW_METHOD_NS).then(label);
    if let Some(s) = STATE.lock().unwrap().as_mut() {
        s.host_ns += ns;
        match key {
            Some(key) => {
                let e = s.methods.entry(key).or_insert((0, 0));
                e.0 += ns;
                e.1 += 1;
            }
            None => {
                s.fast_method_ns += ns;
                s.fast_method_calls += 1;
            }
        }
    }
}

/// End of a named section inside a host call, shown beside the methods as
/// `[section] name`. Its time is removed from the enclosing call's own time.
#[inline(always)]
pub fn end_section(t0: Option<(Instant, u64)>, label: &'static str) {
    end_method(t0, || format!("[section] {label}"));
}

/// Log and reset the window if it is due. `name` resolves a function index.
pub fn report_if_due(name: impl Fn(u32) -> Option<&'static str>) {
    if !ENABLED.load(Relaxed) {
        return;
    }
    let mut guard = STATE.lock().unwrap();
    let Some(s) = guard.as_mut() else { return };
    let wall = s.window_start.elapsed();
    if wall < WINDOW {
        return;
    }
    let wall_ns = wall.as_nanos() as f64;
    let cpu = process_cpu_time().saturating_sub(s.cpu_start);
    let thread_cpu = thread_cpu_time().saturating_sub(s.thread_cpu_start);
    let frames = crate::gles::present::GAME_FRAMES.load(Relaxed).wrapping_sub(s.frames_start);
    let guest_pct = s.guest_ns as f64 / wall_ns * 100.0;
    let host_pct = s.host_ns as f64 / wall_ns * 100.0;
    let other_pct = (100.0 - guest_pct - host_pct).max(0.0);
    let secs = wall.as_secs_f64();
    let guest_secs = (s.guest_ns as f64 / 1e9).max(1e-9);
    log!(
        "[PROF] {:.1}s: guest {:.0}% | host calls {:.0}% | other {:.0}% | process CPU {:.0}% of one core | {:.1} game frames/s | {:.0}k slices/s | {:.0}M guest ticks per guest-second",
        secs,
        guest_pct,
        host_pct,
        other_pct,
        cpu.as_secs_f64() / secs * 100.0,
        frames as f64 / secs,
        s.slices as f64 / secs / 1000.0,
        s.guest_ticks as f64 / guest_secs / 1e6,
    );
    log!(
        "[PROF]   emulator thread CPU {:.0}% of one core | other threads (GL driver, audio, ...) {:.0}%",
        thread_cpu.as_secs_f64() / secs * 100.0,
        cpu.saturating_sub(thread_cpu).as_secs_f64() / secs * 100.0,
    );
    let mut top: Vec<(u32, u64, u32)> = s
        .per_function
        .iter()
        .enumerate()
        .filter(|(_, e)| e.1 > 0)
        .map(|(i, e)| (i as u32, e.0, e.1))
        .collect();
    top.sort_by(|a, b| b.1.cmp(&a.1));
    for (index, ns, calls) in top.into_iter().take(TOP_FUNCTIONS) {
        log!(
            "[PROF]   {:>6.1} ms/s (own time)  {:>8.0} calls/s  {:>7.1} us/call  {}",
            ns as f64 / 1e6 / secs,
            calls as f64 / secs,
            ns as f64 / 1e3 / calls as f64,
            name(index).unwrap_or("?"),
        );
    }
    let mut methods: Vec<(&String, &(u64, u32))> = s.methods.iter().collect();
    methods.sort_by(|a, b| b.1 .0.cmp(&a.1 .0));
    for (label, (ns, calls)) in methods.into_iter().take(TOP_FUNCTIONS) {
        log!(
            "[PROF]   method {:>6.1} ms/s  {:>6.1} calls/s  {:>8.1} us/call  {}",
            *ns as f64 / 1e6 / secs,
            *calls as f64 / secs,
            *ns as f64 / 1e3 / *calls as f64,
            label,
        );
    }
    log!(
        "[PROF]   method (calls under {} us, lumped) {:.1} ms/s  {:.0} calls/s",
        SLOW_METHOD_NS / 1000,
        s.fast_method_ns as f64 / 1e6 / secs,
        s.fast_method_calls as f64 / secs,
    );
    *s = State::new();
}

/// CPU time used by the calling thread so far. The hooks run on the emulator
/// thread, so this is the emulator thread's share of [process_cpu_time].
fn thread_cpu_time() -> Duration {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) } != 0 {
        return Duration::ZERO;
    }
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

/// User plus system CPU time used by this process so far.
fn process_cpu_time() -> Duration {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) } != 0 {
        return Duration::ZERO;
    }
    let tv = |t: libc::timeval| Duration::new(t.tv_sec as u64, (t.tv_usec as u32) * 1000);
    tv(usage.ru_utime) + tv(usage.ru_stime)
}
