/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! `cxxabi.h` and the SjLj exception unwinder.
//!
//! Resources:
//! - [Itanium C++ ABI specification](https://itanium-cxx-abi.github.io/cxx-abi/abi.html)
//! - [SjLj-style exception unwinding overview](https://gcc.gnu.org/wiki/SjLjEH)

use crate::abi::{CallFromHost, GuestFunction, FRAME_POINTER};
use crate::cpu::Cpu;
use crate::dyld::{export_c_func, FunctionExports};
use crate::mem::{ConstPtr, ConstVoidPtr, GuestUSize, MutPtr, MutVoidPtr, Ptr};
use crate::Environment;
use std::sync::Mutex;

// === atexit / finalize ===

static ATEXIT_HANDLERS: Mutex<Vec<(GuestFunction, MutVoidPtr, MutVoidPtr)>> =
    Mutex::new(Vec::new());

fn __cxa_atexit(_env: &mut Environment, func: GuestFunction, p: MutVoidPtr, d: MutVoidPtr) -> i32 {
    if let Ok(mut handlers) = ATEXIT_HANDLERS.lock() {
        handlers.push((func, p, d));
        0
    } else {
        -1
    }
}

fn __cxa_finalize(_env: &mut Environment, d: MutVoidPtr) {
    let mut to_run = Vec::new();
    if let Ok(mut handlers) = ATEXIT_HANDLERS.lock() {
        if d.is_null() {
            to_run = handlers.drain(..).collect();
        } else {
            let mut i = 0;
            while i < handlers.len() {
                if handlers[i].2 == d {
                    to_run.push(handlers.remove(i));
                } else {
                    i += 1;
                }
            }
        }
    }
    for (_func, _p, _d) in to_run.into_iter().rev() {
        // touchHLE relies on host-process exit for cleanup; we just drop
        // the registered destructors.
    }
}

// === C++ Itanium ABI: guard variables for static initialisation ===
//
// `__cxa_guard_acquire(guard*)` returns 1 if the guarded static still
// needs to be initialised, 0 if it's already initialised. After a
// successful initialisation the caller invokes `__cxa_guard_release`.
//
// On 32-bit ARM the guard is a 64-bit object whose first byte is the
// "initialised" flag. touchHLE is single-threaded for static init so
// we don't need locking. We pre-mark it 1 so a re-entrant call sees
// "already done".

fn __cxa_guard_acquire(env: &mut Environment, guard: MutPtr<u8>) -> i32 {
    let initialized = env.mem.read(guard);
    if initialized != 0 {
        0
    } else {
        env.mem.write(guard, 1);
        1
    }
}

fn __cxa_guard_release(env: &mut Environment, guard: MutPtr<u8>) {
    env.mem.write(guard, 1);
}

fn __cxa_guard_abort(env: &mut Environment, guard: MutPtr<u8>) {
    env.mem.write(guard, 0);
}

// === SjLj exception bypass ===
//
// touchHLE has no real C++ unwinder. Implementing one means parsing
// .gcc_except_table LSDAs, walking the SjLj jmpbuf chain and dispatching
// to the right `catch` clause. That's a multi-week project.
//
// Instead, when a guest exception is thrown we walk the ARM frame-pointer
// chain looking for a return address that lives inside the user code
// segment (below 0x10000000 — guest binaries always load there; the
// system dylibs are mapped at >= 0x38000000). When we find one, we treat
// that frame as if it caught the exception: restore SP and FP for that
// frame, set R0=0 (the "no exception in flight" return) and branch to
// LR. Effectively we make the throwing function return to the first
// app-level frame above it.
//
// This is wrong in the strict sense — destructors of automatic objects
// in skipped frames don't run, the exception object leaks, and the
// caller's local state may be inconsistent — but it lets games that
// throw recoverable errors (parse failures, missing assets, etc.) keep
// running instead of crashing on a NULL-page indirect call.

const APP_CODE_LIMIT: u32 = 0x1000_0000;

fn unwind_to_app_frame(env: &mut Environment) -> bool {
    // The thread's stack typically lives at the top of the 4 GiB guest
    // address space (e.g. SP ≈ 0xffffee40). Use the recorded stack range
    // when available — otherwise fall back to "any non-zero, non-all-ones
    // address that's 4-byte aligned".
    let stack_range = env
        .threads
        .get(env.current_thread)
        .and_then(|t| t.stack.clone());

    let mut fp = env.cpu.regs()[FRAME_POINTER];
    let return_to_host = env.dyld.return_to_host_routine().addr_with_thumb_bit();
    let thread_exit = env.dyld.thread_exit_routine().addr_with_thumb_bit();

    for _ in 0..64 {
        if fp == 0 || fp == 0xffff_ffff || (fp & 3) != 0 {
            break;
        }
        if let Some(ref r) = stack_range {
            if !r.contains(&fp) {
                break;
            }
        }
        let prev_fp: u32 = env.mem.read(ConstPtr::<u32>::from_bits(fp));
        let lr: u32 = env.mem.read(ConstPtr::<u32>::from_bits(fp + 4));
        let lr_no_thumb = lr & !1;
        // Skip frames where LR is one of touchHLE's host trampoline
        // sentinels (return-to-host / thread-exit). Those mark the
        // boundary between host and guest code; unwinding past them
        // would dump us back into the wrong place.
        let is_host_trampoline = lr == return_to_host || lr == thread_exit;
        if !is_host_trampoline && lr_no_thumb > 0 && lr_no_thumb < APP_CODE_LIMIT {
            let regs = env.cpu.regs_mut();
            regs[FRAME_POINTER] = prev_fp;
            regs[Cpu::SP] = fp + 8;
            regs[0] = 0;
            env.cpu.branch(GuestFunction::from_addr_with_thumb_bit(lr));
            return true;
        }
        fp = prev_fp;
    }
    false
}

// === Exception-loop detection (shared) ===
//
// touchHLE's exception "bypass" can return control to a caller that
// immediately re-throws (classic example: `operator new` in a loop that
// keeps getting NULL from a refused huge `malloc`, throwing `bad_alloc`
// every iteration — see P. Harvest, which spins on malloc(0x4420000c)).
// Both the Itanium (`__cxa_throw`) and the SjLj (`_Unwind_SjLj_*`) entry
// points funnel through here so neither can hang the emulator forever.
//
// Returns the number of consecutive throws that share the same `key`.

const THROW_LOOP_LIMIT: u32 = 512;

fn note_exception_throw(key: &str) -> u32 {
    use std::sync::atomic::{AtomicU32, Ordering};
    static LAST_THROW_KEY: Mutex<String> = Mutex::new(String::new());
    static SAME_KEY_COUNT: AtomicU32 = AtomicU32::new(0);

    let mut last = LAST_THROW_KEY.lock().unwrap();
    if *last == key {
        SAME_KEY_COUNT.fetch_add(1, Ordering::Relaxed) + 1
    } else {
        *last = key.to_owned();
        SAME_KEY_COUNT.store(1, Ordering::Relaxed);
        1
    }
}

// === C++ Itanium ABI: exception machinery ===
//
// We allocate the requested storage prefixed by a fake __cxa_exception
// header, so that pointer arithmetic in the app's exception-handling
// code (ABI offsets, exception_class field, etc.) lands inside live
// memory. We never actually free the storage — exceptions are extremely
// rare and the leak is bounded.

const CXA_EXCEPTION_HEADER_SIZE: GuestUSize = 0x60;

fn __cxa_allocate_exception(env: &mut Environment, thrown_size: GuestUSize) -> MutVoidPtr {
    let block: MutVoidPtr = env.mem.alloc(CXA_EXCEPTION_HEADER_SIZE + thrown_size);
    Ptr::from_bits(block.to_bits() + CXA_EXCEPTION_HEADER_SIZE)
}

fn __cxa_free_exception(_env: &mut Environment, _thrown: MutVoidPtr) {
    // Leak — see comment above.
}

fn __cxa_throw(env: &mut Environment, _exc: MutVoidPtr, tinfo: ConstVoidPtr, _dtor: GuestFunction) {
    // Itanium type_info layout (32-bit):
    //   +0  vptr
    //   +4  const char *name
    let type_name = if !tinfo.is_null() {
        let name_field: ConstPtr<ConstPtr<u8>> = tinfo.cast();
        let name_ptr: ConstPtr<u8> = env.mem.read(name_field + 1);
        if !name_ptr.is_null() {
            env.mem
                .cstr_at_utf8(name_ptr)
                .unwrap_or("(non-utf8)")
                .to_owned()
        } else {
            "(unknown)".to_owned()
        }
    } else {
        "(null type_info)".to_owned()
    };

    // Throw-rate limiter: if the app enters an exception loop (e.g. because
    // our SjLj bypass returns it to a `while (true) new X;` path that throws
    // again the next iteration), we'll silently burn CPU forever. Track the
    // rate of throws of the same type and abort after a reasonable ceiling so
    // the emulator stays responsive.
    let count = note_exception_throw(&type_name);

    if count <= 3 || count.is_multiple_of(64) {
        log!(
            "Guest threw a C++ exception of type {:?} (consecutive #{}): \
             touchHLE has no real unwinder, so we unwind to the nearest \
             app-level frame via the frame-pointer chain.",
            type_name,
            count
        );
    }
    if count >= THROW_LOOP_LIMIT {
        log!(
            "Warning: Exception loop detected: {} threw {} times in a row. \
             touchHLE's SjLj bypass is returning into a caller that re-throws \
             every iteration. Returning to caller to break the loop; the \
             guest will likely abort on its own shortly.",
            type_name,
            count
        );
        return;
    }

    if !unwind_to_app_frame(env) {
        log!(
            "Warning: Could not unwind past C++ exception ({}); no app-level \
             frame on the stack. Returning to caller; guest will likely abort.",
            type_name
        );
    }
}

fn __cxa_rethrow(env: &mut Environment) {
    log!("__cxa_rethrow — bypassing");
    if !unwind_to_app_frame(env) {
        log!(
            "Warning: Could not unwind past __cxa_rethrow; no app-level frame. \
             Returning to caller; guest will likely abort."
        );
    }
}

fn __cxa_begin_catch(_env: &mut Environment, exception_obj: MutVoidPtr) -> MutVoidPtr {
    // Return the exception object unchanged. Combined with the unwind
    // bypass above, no frame ever actually reaches __cxa_begin_catch
    // unless someone called it manually; in that case keep the value
    // sane.
    exception_obj
}

fn __cxa_end_catch(_env: &mut Environment) {}

fn __cxa_pure_virtual(env: &mut Environment) {
    log!("Pure virtual function called — vtable slot was NULL. Bypassing.");
    if !unwind_to_app_frame(env) {
        log!(
            "Warning: Pure virtual function called and no recoverable frame; \
             returning to caller. Guest will likely abort."
        );
    }
}

/// `__cxa_uncaught_exception` (Itanium C++ ABI; also re-exported by
/// libc++abi). Returns whether an exception is currently in flight
/// ("thrown but not yet caught"). touchHLE's exception bypass never
/// leaves an exception in flight after `__cxa_throw` returns control to
/// an app frame, so the truthful answer is `false`. libstdc++/libc++
/// use this in `std::uncaught_exception()` and in stream/destructor
/// guards.
fn __cxa_uncaught_exception(_env: &mut Environment) -> bool {
    false
}

fn __cxa_call_unexpected(env: &mut Environment, _exc: MutVoidPtr) {
    log!("__cxa_call_unexpected — bypassing");
    if !unwind_to_app_frame(env) {
        log!(
            "Warning: __cxa_call_unexpected with no recoverable frame; \
             returning to caller. Guest will likely abort."
        );
    }
}

/// Itanium ABI `__dynamic_cast`:
///
/// ```c
/// void *__dynamic_cast(const void *src,
///                      const __class_type_info *src_type,
///                      const __class_type_info *dst_type,
///                      ptrdiff_t src2dst_offset);
/// ```
///
/// Returns the casted pointer on success, or NULL on failure (the cast
/// does not apply / a `dynamic_cast<T*>` should evaluate to nullptr).
///
/// touchHLE has no real RTTI walk because every Itanium type_info vtable
/// is stubbed (see [crate::dyld::do_non_lazy_linking]). We can't ever
/// say "yes this is the right cast", so always returning NULL is the
/// only safe answer — it matches the language semantics for failed
/// casts. Apps that rely on dynamic_cast to *succeed* (rather than just
/// using it as a defensive nullptr check) will still misbehave, but
/// they were already going to crash on the broken vtables anyway.
fn __dynamic_cast(
    _env: &mut Environment,
    _src: ConstVoidPtr,
    _src_type: ConstVoidPtr,
    _dst_type: ConstVoidPtr,
    _src2dst_offset: i32,
) -> ConstVoidPtr {
    log_dbg!("__dynamic_cast: returning NULL (RTTI vtables are stubbed)");
    Ptr::null()
}

// === SjLj unwinder entry points ===
//
// `_Unwind_SjLj_Register/Unregister` push and pop a jmpbuf onto the
// thread-local SjLj exception chain. We never actually consult the
// chain (because __cxa_throw doesn't walk it), so register/unregister
// are no-ops. `_Unwind_SjLj_RaiseException` and `_Unwind_SjLj_Resume`
// fall through to the same frame-pointer bypass as __cxa_throw.

// A function context ("fc") is the guest-built record of one SjLj frame:
//   +0 prev, +4 call_site, +8 data[4], +24 personality, +28 lsda,
//   +32 jbuf[0]=fp, +36 jbuf[1]=resume pc, +40 jbuf[2]=sp
// `_Unwind_SjLj_Register` pushes it on a per-thread chain; the personality
// routine of each frame decides whether it catches or cleans up. The
// `_Unwind_Context` handed to personalities is a pointer to a cell that
// holds the fc address, so the accessors below can resolve it.

const FC_CALL_SITE: u32 = 4;
const FC_DATA: u32 = 8;
const FC_PERSONALITY: u32 = 24;
const FC_LSDA: u32 = 28;
const FC_JBUF: u32 = 32;
const EXC_PRIVATE_1: u32 = 12;
const EXC_PRIVATE_2: u32 = 16;
const EXC_CLEANUP: u32 = 8;

const URC_FATAL_PHASE2_ERROR: u32 = 2;
const URC_FATAL_PHASE1_ERROR: u32 = 3;
const URC_END_OF_STACK: u32 = 5;
const URC_HANDLER_FOUND: u32 = 6;
const URC_INSTALL_CONTEXT: u32 = 7;
const URC_CONTINUE_UNWIND: u32 = 8;
const UA_SEARCH_PHASE: u32 = 1;
const UA_CLEANUP_PHASE: u32 = 2;
const UA_HANDLER_FRAME: u32 = 4;

static SJLJ_HEADS: Mutex<Vec<(usize, u32)>> = Mutex::new(Vec::new());
static SJLJ_CONTEXT_CELL: Mutex<u32> = Mutex::new(0);

fn sjlj_head(thread: usize) -> u32 {
    let heads = SJLJ_HEADS.lock().unwrap();
    heads.iter().find(|(t, _)| *t == thread).map_or(0, |(_, h)| *h)
}

fn set_sjlj_head(thread: usize, fc: u32) {
    let mut heads = SJLJ_HEADS.lock().unwrap();
    if let Some(entry) = heads.iter_mut().find(|(t, _)| *t == thread) {
        entry.1 = fc;
    } else {
        heads.push((thread, fc));
    }
}

fn read_word(env: &Environment, addr: u32) -> u32 {
    env.mem.read(ConstPtr::<u32>::from_bits(addr))
}

fn write_word(env: &mut Environment, addr: u32, value: u32) {
    env.mem.write(MutPtr::<u32>::from_bits(addr), value);
}

/// A chain entry is trusted only when it lies on the current thread's stack
/// and sits above (at a higher address than) the frame before it. Frames
/// skipped by `longjmp` or by the frame-pointer bypass leave stale entries;
/// this keeps them from being followed.
fn valid_fc(env: &Environment, fc: u32, below: u32) -> bool {
    if fc == 0 || fc & 3 != 0 || fc <= below {
        return false;
    }
    match env.threads.get(env.current_thread).and_then(|t| t.stack.clone()) {
        Some(range) => range.contains(&fc) && range.contains(&(fc + FC_JBUF + 12)),
        None => true,
    }
}

fn call_personality(env: &mut Environment, fc: u32, actions: u32, exc: u32) -> u32 {
    let personality = read_word(env, fc + FC_PERSONALITY);
    let class: u64 = {
        let lo = read_word(env, exc) as u64;
        let hi = read_word(env, exc + 4) as u64;
        lo | (hi << 32)
    };
    let cell = {
        let mut cell = SJLJ_CONTEXT_CELL.lock().unwrap();
        if *cell == 0 {
            let block: MutVoidPtr = env.mem.alloc(16);
            *cell = block.to_bits();
        }
        *cell
    };
    write_word(env, cell, fc);
    GuestFunction::from_addr_with_thumb_bit(personality).call_from_host(
        env,
        (1u32, actions, class, exc, cell),
    )
}

/// Phase 2: run cleanups from the chain head and jump into the first landing
/// pad the personality installs. Returns only if unwinding fails.
fn sjlj_phase2(env: &mut Environment, exc: u32) -> u32 {
    let thread = env.current_thread;
    let handler = read_word(env, exc + EXC_PRIVATE_2);
    for _ in 0..4096 {
        let fc = sjlj_head(thread);
        if !valid_fc(env, fc, 0) {
            return URC_END_OF_STACK;
        }
        if read_word(env, fc + FC_PERSONALITY) != 0 {
            let actions = UA_CLEANUP_PHASE | if fc == handler { UA_HANDLER_FRAME } else { 0 };
            match call_personality(env, fc, actions, exc) {
                URC_INSTALL_CONTEXT => {
                    let fp = read_word(env, fc + FC_JBUF);
                    let pc = read_word(env, fc + FC_JBUF + 4);
                    let sp = read_word(env, fc + FC_JBUF + 8);
                    log_dbg!("SjLj landing: fc={:#x} pc={:#x} sp={:#x} fp={:#x}", fc, pc, sp, fp);
                    let regs = env.cpu.regs_mut();
                    regs[FRAME_POINTER] = fp;
                    regs[Cpu::SP] = sp;
                    env.cpu.branch(GuestFunction::from_addr_with_thumb_bit(pc));
                    return 0;
                }
                URC_CONTINUE_UNWIND => {}
                _ => return URC_FATAL_PHASE2_ERROR,
            }
        }
        // Pop the frame we are unwinding through.
        let prev = read_word(env, fc);
        set_sjlj_head(thread, prev);
    }
    URC_FATAL_PHASE2_ERROR
}

/// Two-phase raise. Returns `None` after jumping into a landing pad, or
/// `Some(code)` when no handler took the exception.
fn sjlj_raise(env: &mut Environment, exc: u32) -> Option<u32> {
    let thread = env.current_thread;
    let mut fc = sjlj_head(thread);
    let mut last = 0;
    let mut handler = 0;
    while valid_fc(env, fc, last) {
        if read_word(env, fc + FC_PERSONALITY) != 0 {
            match call_personality(env, fc, UA_SEARCH_PHASE, exc) {
                URC_HANDLER_FOUND => {
                    handler = fc;
                    break;
                }
                URC_CONTINUE_UNWIND => {}
                _ => return Some(URC_FATAL_PHASE1_ERROR),
            }
        }
        last = fc;
        fc = read_word(env, fc);
    }
    if handler == 0 {
        return Some(URC_END_OF_STACK);
    }
    write_word(env, exc + EXC_PRIVATE_1, 0);
    write_word(env, exc + EXC_PRIVATE_2, handler);
    match sjlj_phase2(env, exc) {
        0 => None,
        code => Some(code),
    }
}

#[allow(non_snake_case)]
fn _Unwind_SjLj_Register(env: &mut Environment, fc: MutVoidPtr) {
    let thread = env.current_thread;
    let head = sjlj_head(thread);
    write_word(env, fc.to_bits(), head);
    set_sjlj_head(thread, fc.to_bits());
}

#[allow(non_snake_case)]
fn _Unwind_SjLj_Unregister(env: &mut Environment, fc: MutVoidPtr) {
    let prev = read_word(env, fc.to_bits());
    set_sjlj_head(env.current_thread, prev);
}

#[allow(non_snake_case)]
fn _Unwind_GetLanguageSpecificData(env: &mut Environment, ctx: ConstPtr<u32>) -> u32 {
    let fc = read_word(env, ctx.to_bits());
    read_word(env, fc + FC_LSDA)
}

#[allow(non_snake_case)]
fn _Unwind_GetRegionStart(_env: &mut Environment, _ctx: ConstPtr<u32>) -> u32 {
    0
}

#[allow(non_snake_case)]
fn _Unwind_GetIP(env: &mut Environment, ctx: ConstPtr<u32>) -> u32 {
    let fc = read_word(env, ctx.to_bits());
    read_word(env, fc + FC_CALL_SITE) + 1
}

#[allow(non_snake_case)]
fn _Unwind_GetIPInfo(env: &mut Environment, ctx: ConstPtr<u32>, ip_before: MutPtr<i32>) -> u32 {
    env.mem.write(ip_before, 0);
    _Unwind_GetIP(env, ctx)
}

#[allow(non_snake_case)]
fn _Unwind_SetIP(env: &mut Environment, ctx: ConstPtr<u32>, value: u32) {
    let fc = read_word(env, ctx.to_bits());
    write_word(env, fc + FC_CALL_SITE, value.wrapping_sub(1));
}

#[allow(non_snake_case)]
fn _Unwind_GetGR(env: &mut Environment, ctx: ConstPtr<u32>, index: i32) -> u32 {
    let fc = read_word(env, ctx.to_bits());
    read_word(env, fc + FC_DATA + 4 * (index as u32 & 3))
}

#[allow(non_snake_case)]
fn _Unwind_SetGR(env: &mut Environment, ctx: ConstPtr<u32>, index: i32, value: u32) {
    let fc = read_word(env, ctx.to_bits());
    write_word(env, fc + FC_DATA + 4 * (index as u32 & 3), value);
}

#[allow(non_snake_case)]
fn _Unwind_GetCFA(_env: &mut Environment, _ctx: ConstPtr<u32>) -> u32 {
    0
}

#[allow(non_snake_case)]
fn _Unwind_GetDataRelBase(_env: &mut Environment, _ctx: ConstPtr<u32>) -> u32 {
    0
}

#[allow(non_snake_case)]
fn _Unwind_GetTextRelBase(_env: &mut Environment, _ctx: ConstPtr<u32>) -> u32 {
    0
}

#[allow(non_snake_case)]
fn _Unwind_DeleteException(env: &mut Environment, exc: MutVoidPtr) {
    let cleanup = read_word(env, exc.to_bits() + EXC_CLEANUP);
    if cleanup != 0 {
        // _URC_FOREIGN_EXCEPTION_CAUGHT
        let _: () = GuestFunction::from_addr_with_thumb_bit(cleanup)
            .call_from_host(env, (1u32, exc.to_bits()));
    }
}

#[allow(non_snake_case)]
fn _Unwind_SjLj_RaiseException(env: &mut Environment, exc: MutVoidPtr) -> i32 {
    // Break runaway exception loops (e.g. `operator new` retrying a refused
    // huge allocation and re-throwing bad_alloc every iteration). Key on the
    // throwing call site (LR) so unrelated throws don't share a counter.
    let site = env.cpu.regs()[Cpu::LR];
    {
        // DIAG: find the thrown type name. Scan the words before the unwind header for a
        // pointer to a type_info whose name field points at a mangled type name.
        let base = exc.to_bits();
        for i in 1..=24u32 {
            let a = base.wrapping_sub(i * 4);
            let w: u32 = env.mem.read(MutPtr::<u32>::from_bits(a));
            if w < 0x1000 || w >= 0x4000_0000 || w & 3 != 0 {
                continue;
            }
            let np: u32 = env.mem.read(MutPtr::<u32>::from_bits(w + 4));
            if np < 0x1000 || np >= 0x4000_0000 {
                continue;
            }
            if let Ok(s) = env.mem.cstr_at_utf8(ConstPtr::<u8>::from_bits(np)) {
                if !s.is_empty() && s.len() < 120 && s.chars().all(|c| c.is_ascii_graphic()) {
                    log!("[DIAG-EXC] raise site={:#x} exc={:#x} word[-{}]={:#x} type name {:?}", site, base, i, w, s);
                    break;
                }
            }
        }
    }
    let count = note_exception_throw(&format!("sjlj:{:#x}", site));
    if count <= 3 || count.is_multiple_of(64) {
        log!(
            "_Unwind_SjLj_RaiseException — bypassing (site={:#x}, consecutive #{})",
            site,
            count
        );
    }
    if count >= THROW_LOOP_LIMIT {
        log!(
            "Warning: SjLj exception loop detected (site={:#x} raised {} times \
             in a row). Returning _URC_FATAL_PHASE1_ERROR to break the loop; \
             the guest will likely abort on its own shortly.",
            site,
            count
        );
        // _URC_FATAL_PHASE1_ERROR
        return 3;
    }
    match sjlj_raise(env, exc.to_bits()) {
        None => {
            if count <= 3 {
                log!("_Unwind_SjLj_RaiseException — unwound into a landing pad (site={:#x})", site);
            }
            return 0;
        }
        Some(code) => {
            crate::libc::stdlib::diag_heap_scan(env);
            log!(
            "_Unwind_SjLj_RaiseException — real unwind failed (code {}, site={:#x}); \
             falling back to the frame-pointer bypass",
            code,
            site
        );
        }
    }
    if !unwind_to_app_frame(env) {
        log!(
            "Warning: _Unwind_SjLj_RaiseException with no recoverable frame; \
             returning _URC_FATAL_PHASE1_ERROR to caller."
        );
        // _URC_FATAL_PHASE1_ERROR
        return 3;
    }
    0
}

#[allow(non_snake_case)]
fn _Unwind_SjLj_Resume(env: &mut Environment, exc: MutVoidPtr) {
    match sjlj_phase2(env, exc.to_bits()) {
        0 => return,
        code => log!("_Unwind_SjLj_Resume — phase 2 failed (code {}); bypassing", code),
    }
    if !unwind_to_app_frame(env) {
        log!(
            "Warning: _Unwind_SjLj_Resume with no recoverable frame; returning \
             to caller. Guest will likely abort."
        );
    }
}

#[allow(non_snake_case)]
fn _Unwind_SjLj_Resume_or_Rethrow(env: &mut Environment, exc: MutVoidPtr) -> i32 {
    // A non-forced exception is re-raised from scratch (two phases).
    if read_word(env, exc.to_bits() + EXC_PRIVATE_1) == 0 {
        match sjlj_raise(env, exc.to_bits()) {
            None => return 0,
            Some(code) => log!("_Unwind_SjLj_Resume_or_Rethrow — real rethrow failed (code {})", code),
        }
    }
    log!("_Unwind_SjLj_Resume_or_Rethrow — bypassing");
    if !unwind_to_app_frame(env) {
        log!(
            "Warning: _Unwind_SjLj_Resume_or_Rethrow with no recoverable frame; \
             returning _URC_FATAL_PHASE2_ERROR."
        );
        // _URC_FATAL_PHASE2_ERROR
        return 2;
    }
    0
}

pub const FUNCTIONS: FunctionExports = &[
    export_c_func!(__cxa_atexit(_, _, _)),
    export_c_func!(__cxa_finalize(_)),
    export_c_func!(__cxa_guard_acquire(_)),
    export_c_func!(__cxa_guard_release(_)),
    export_c_func!(__cxa_guard_abort(_)),
    export_c_func!(__cxa_allocate_exception(_)),
    export_c_func!(__cxa_free_exception(_)),
    export_c_func!(__cxa_throw(_, _, _)),
    export_c_func!(__cxa_rethrow()),
    export_c_func!(__cxa_begin_catch(_)),
    export_c_func!(__cxa_end_catch()),
    export_c_func!(__cxa_pure_virtual()),
    export_c_func!(__cxa_call_unexpected(_)),
    export_c_func!(__cxa_uncaught_exception()),
    export_c_func!(__dynamic_cast(_, _, _, _)),
    export_c_func!(_Unwind_SjLj_Register(_)),
    export_c_func!(_Unwind_SjLj_Unregister(_)),
    export_c_func!(_Unwind_SjLj_RaiseException(_)),
    export_c_func!(_Unwind_SjLj_Resume(_)),
    export_c_func!(_Unwind_SjLj_Resume_or_Rethrow(_)),
    export_c_func!(_Unwind_GetLanguageSpecificData(_)),
    export_c_func!(_Unwind_GetRegionStart(_)),
    export_c_func!(_Unwind_GetIP(_)),
    export_c_func!(_Unwind_GetIPInfo(_, _)),
    export_c_func!(_Unwind_SetIP(_, _)),
    export_c_func!(_Unwind_GetGR(_, _)),
    export_c_func!(_Unwind_SetGR(_, _, _)),
    export_c_func!(_Unwind_GetCFA(_)),
    export_c_func!(_Unwind_GetDataRelBase(_)),
    export_c_func!(_Unwind_GetTextRelBase(_)),
    export_c_func!(_Unwind_DeleteException(_)),
];
