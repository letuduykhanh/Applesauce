/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! Stack Smashing Protection (SSP)

use crate::dyld::{export_c_func, ConstantExports, FunctionExports, HostConstant};
use crate::environment::Environment;

// Если защита стека поймает переполнение (буфер оверфлоу), игра вызовет эту
// функцию.
// На реальном iOS этот вызов аборт-ит гостевой процесс, а не хост. Чтобы не
// ронять весь эмулятор из-за бага в одной игре, логируем громко и
// возвращаемся: пусть гость продолжит работу до следующей фатальной ошибки
// (которая, если что, тоже будет защищена аналогичной обработкой).
pub fn __stack_chk_fail(env: &mut Environment) {
    {
        let regs = env.cpu.regs();
        {
            use crate::mem::{MutPtr, Ptr};
            let sp = regs[13];
            let r6 = regs[6];
            let guard: u32 = env.mem.read(MutPtr::<u32>::from_bits(r6));
            let mut words = String::new();
            for i in 0..24u32 {
                let w: u32 = env.mem.read(MutPtr::<u32>::from_bits(sp + 0x330 + i * 4));
                words.push_str(&format!(" {:08x}", w));
            }
            let mut near = String::new();
            for i in 0..16u32 {
                let w: u32 = env.mem.read(MutPtr::<u32>::from_bits(r6 - 0x20 + i * 4));
                near.push_str(&format!(" {:08x}", w));
            }
            log!("[DIAG-SSP2] words around guard (r6-0x20..):{}", near);
            let sp64: u32 = env.mem.read(MutPtr::<u32>::from_bits(sp + 0x64));
            let mut hdr = String::new();
            for i in 0..8u32 {
                let w: u32 = env.mem.read(MutPtr::<u32>::from_bits(sp64.wrapping_sub(12) + i * 4));
                hdr.push_str(&format!(" {:08x}", w));
            }
            log!("[DIAG-SSP2] [sp+0x64]={:#x} words from p-12:{}", sp64, hdr);
            log!("[DIAG-SSP] r6={:#x} [r6]={:#x} slot[sp+0x35c]={:#x} frame sp+0x330..:{}",
                 r6, guard, env.mem.read(MutPtr::<u32>::from_bits(sp + 0x35c)), words);
        }
        log!(
            "[DIAG-SSP] lr={:#x} sp={:#x} r4={:#x} r7={:#x}",
            regs[14],
            regs[13],
            regs[4],
            regs[7]
        );
    }
    log!(
        "*** __stack_chk_fail: stack smashing detected in guest! The guest's stack canary was \
         corrupted. This usually means the app has a real buffer overflow bug. On real iOS this \
         would abort the process; the emulator will keep running but the app may behave \
         unpredictably from this point on."
    );
}

pub const FUNCTIONS: FunctionExports = &[
    // Экспортируем функцию. Макрос автоматически добавит нужное подчеркивание
    // для C.
    export_c_func!(__stack_chk_fail()),
];

pub const CONSTANTS: ConstantExports = &[
    // Используем гарантированно существующий вариант.
    // Игра получит валидный указатель на 0x00000000 и использует его как
    // канарейку.
    ("___stack_chk_guard", HostConstant::NullPtr),
];
