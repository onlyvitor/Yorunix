//! CPU exception handlers (vectors 0–31) — the policy layer under the
//! `i686_ISR_handler` dispatch in `arch/x86/cpu/idt.rs`.
//!
//! Per-vector policy, fixed once and reused by every handler:
//!
//! - **Return only when resuming is meaningful: #DB (1) and #BP (3).**
//!   These traps resume past the instruction, which is what single-step and
//!   `int3` debugging need.
//! - **Everything else: dump + halt.** For a fault, `iret` re-executes the
//!   faulting instruction and loops — there is no paging, no user mode, and
//!   no consumer of `into`/`bound`/FPU to recover into.
//! - **`ERR=` only for the CPU error-code group** (8, 10–14, 17, 30);
//!   elsewhere the NASM stub pushes a dummy `0` that would mislead.
//! - Known limitation: #DF (8) runs on the same stack that may have caused
//!   the fault — the dump itself can fault again (triple fault). Fixing it
//!   needs a task gate / TSS (plan.md Phase 5).
//!
//! Output goes through `dump_exception` (VGA today; a serial sink later plugs
//! in there without touching handlers); fatal handlers end in `halt`.

use crate::arch::x86::cpu::idt::InterruptFrame;
use crate::kernel::drivers::serial;
use crate::kernel::drivers::vga;
use core::arch::asm;
use core::fmt::Write;

/// Parks the CPU forever: mask interrupts, then halt in a loop.
///
/// Fatal handlers call this after dumping state: for a fault, `iret` would
/// return to the faulting instruction and loop. Any NMI can still wake `hlt`
/// (it ignores `cli`), hence the loop re-halts. Same shape as the kernel
/// `panic` halt loop in `lib.rs`.
pub fn halt() -> ! {
    loop {
        unsafe {
            asm!("cli", "hlt", options(nomem, nostack, preserves_flags));
        }
    }
}

/// Columns where `put_hex_at` starts each value: always the length of its
/// label. Locked by tests so the dump layout cannot silently drift.
const COL_EIP: usize = 4; // len("EIP=")
const COL_CS: usize = 3; // len("CS=")
const COL_EFLAGS: usize = 7; // len("EFLAGS=")
const COL_ERR: usize = 4; // len("ERR=")
const COL_CR2: usize = 4; // len("CR2=")

/// Fixed buffer for the dump's single `putstr` call (title + labels).
/// Longest title today ("SIMD floating point exception (#XF)!") is 36 bytes;
/// 80 leaves headroom. Overflow truncates, same policy as `putstr`.
const DUMP_BUF_LEN: usize = 80;

/// Pure composition of the dump's one `putstr` payload:
/// `title` + `\n` + labels (`ERR=` only for error-code vectors).
///
/// `putstr` always restarts at (0,0), so the title and all labels MUST be a
/// single string. No alloc/fmt (`no_std`): fixed buffer + manual byte copy,
/// deliberately avoiding `copy_from_slice` (it can lower to `memcpy`, see
/// vga.rs). Returns `(buffer, used_len)`; testable on the host.
fn build_dump_text(title: &str, show_error_code: bool) -> ([u8; DUMP_BUF_LEN], usize) {
    /// Pushes `b`, truncating silently when the buffer is full.
    fn push_byte(buf: &mut [u8; DUMP_BUF_LEN], len: &mut usize, b: u8) {
        if *len < DUMP_BUF_LEN {
            buf[*len] = b;
            *len += 1;
        }
    }

    const LABELS: &str = "EIP=\nCS=\nEFLAGS=\n";
    const LABELS_ERR: &str = "EIP=\nCS=\nEFLAGS=\nERR=\n";
    let labels = if show_error_code { LABELS_ERR } else { LABELS };
    let mut buf = [0u8; DUMP_BUF_LEN];
    let mut len = 0usize;
    for &b in title.as_bytes() {
        push_byte(&mut buf, &mut len, b);
    }
    // Separator between the title row and the first label row.
    push_byte(&mut buf, &mut len, b'\n');
    for &b in labels.as_bytes() {
        push_byte(&mut buf, &mut len, b);
    }
    (buf, len)
}

/// Shared exception dump: clears the screen, prints `title` on row 0, then
/// `EIP`, `CS`, `EFLAGS` (and `ERR` for vectors whose CPU pushes an error
/// code — the ASM dummy `0` elsewhere would be misleading).
///
/// `cr2` is printed only for page faults (vector 14); other handlers pass
/// `None`.
///
/// Single output seam for all handlers: both VGA and serial sinks are written
/// here, so individual handlers never need to change when a new sink is added.
fn dump_exception(title: &str, frame: &InterruptFrame, show_error_code: bool, cr2: Option<u32>) {
    // Copy fields first: `frame` points into the ASM stack while the dump
    // performs volatile MMIO; locals avoid surprising re-reads.
    let eip = frame.eip;
    let cs = frame.cs;
    let eflags = frame.eflags;
    let err = frame.error_code;

    // --- VGA sink ---
    vga::clear_screen();
    let (buf, len) = build_dump_text(title, show_error_code);
    // Bytes are pure ASCII by construction, so `from_utf8` cannot fail; the
    // fallback keeps the labels readable even if composition ever changes.
    let text = core::str::from_utf8(&buf[..len]).unwrap_or("EIP=\nCS=\nEFLAGS=\n");
    vga::putstr(text);
    vga::put_hex_at(eip, 1, COL_EIP);
    vga::put_hex_at(cs, 2, COL_CS);
    vga::put_hex_at(eflags, 3, COL_EFLAGS);
    if show_error_code {
        vga::put_hex_at(err, 4, COL_ERR);
    }
    if let Some(cr2) = cr2 {
        vga::put_hex_at(cr2, 5, COL_CR2);
    }

    // --- Serial sink ---
    serial_dump(title, eip, cs, eflags, show_error_code, err, cr2);
}

/// Serial exception dump. Mirrors the VGA dump so CI and headless runs can
/// observe diagnostics without a framebuffer.
fn serial_dump(
    title: &str,
    eip: u32,
    cs: u32,
    eflags: u32,
    show_error_code: bool,
    err: u32,
    cr2: Option<u32>,
) {
    let mut w = serial::SerialWriter;
    let _ = writeln!(w, "{}", title);
    let _ = write!(
        w,
        "EIP=0x{:08X} CS=0x{:04X} EFLAGS=0x{:08X}",
        eip, cs, eflags
    );
    if show_error_code {
        let _ = write!(w, " ERR=0x{:08X}", err);
    }
    if let Some(cr2) = cr2 {
        let _ = write!(w, " CR2=0x{:08X}", cr2);
    }
    let _ = writeln!(w);
}

// #DE — Divide Error, vector 0, fault, no error code (ISR_NOERRCODE).
// Triggered by `div`/`idiv` with a zero divisor or a quotient that does not fit
// in the destination register (e.g. `mov ax, 0xFFFF / mov bl, 0 / div bl`).
// Fatal: `iret` would return to the same `eip` and redo the division in a
// loop, so dump and HALT. Never return here.
pub extern "C" fn divide_error(frame: &InterruptFrame) {
    dump_exception("Divide Error (#DE)!", frame, false, None);
    halt();
}

//#DB — vector 1, fault, no error code (ISR_NOERRCODE).
// Recoverable: dump and RETURN (`iret` resumes; single-step / hardware
// breakpoints keep running). Never `cli/hlt` here, otherwise single-step
// / hardware breakpoint hangs the kernel.
pub fn debug(frame: &InterruptFrame) {
    dump_exception("Debug Exception (#DB)!", frame, false, None);
}

// NMI vector 2 — Non-Maskable Interrupt (ignores IF; can arrive even under
// `cli`). Asynchronous, so returning would be legal, but with no NMI source
// registered the safest response is to freeze with a dump.
pub fn no_maskable_interrupt(frame: &InterruptFrame) {
    dump_exception("Non-Maskable Interrupt (NMI)!", frame, false, None);
    halt();
}

//#BP vector 3 — Breakpoint, raised by the INT3 instruction.
// Traps after the instruction, so returning resumes normally; debug software
// plants INT3 as a breakpoint. Same dump shape as `debug` — and a title that
// names the right exception (it was copy-pasted as "#DB" before).
pub fn breakpoint(frame: &InterruptFrame) {
    dump_exception("Breakpoint Exception (#BP)!", frame, false, None);
}

//#OF vector 4 — Overflow, trap raised by INTO when OF=1.
// The kernel never executes INTO, so reaching here means something deeply
// unexpected: dump and halt instead of resuming into unknown state.
pub fn overflow(frame: &InterruptFrame) {
    dump_exception("Overflow Exception (#OF)!", frame, false, None);
    halt();
}

//#BR vector 5 — Bound Range Exceeded, raised by BOUND with an out-of-range index.
// No consumer of BOUND exists; dump and halt.
pub fn bound_range_exceeded(frame: &InterruptFrame) {
    dump_exception("Bound Range Exceeded (#BR)!", frame, false, None);
    halt();
}

//#UD vector 6 — Invalid Opcode, fault on an undefined/invalid instruction.
// Fatal: `iret` re-executes the same invalid instruction in a loop.
pub fn invalid_opcode(frame: &InterruptFrame) {
    dump_exception("Invalid Opcode (#UD)!", frame, false, None);
    halt();
}

//#NM vector 7 — Device Not Available, fault on x87 use with CR0.EM/TS set.
// Returning would re-execute the FPU instruction; proper lazy FPU handling
// is far future, so dump and halt.
pub fn device_not_available(frame: &InterruptFrame) {
    dump_exception("Device Not Available (#NM)!", frame, false, None);
    halt();
}

//#DF vector 8 — Double Fault, abort-class; the CPU always pushes an error
// code (0) and the NASM stub uses the ERRCODE form.
// KNOWN LIMITATION: there is no task gate / separate stack, so the handler
// runs on the same stack that may itself have caused the fault — the dump
// can fault again (triple fault). Fixing it needs a TSS (plan.md Phase 5).
pub fn double_fault(frame: &InterruptFrame) {
    dump_exception("Double Fault (#DF)!", frame, true, None);
    halt();
}

//#CSO vector 9 — Coprocessor Segment Overrun (legacy 286/386 fault).
// Fatal; no recovery path exists on modern hardware anyway.
pub fn coprocessor_segment_overrun(frame: &InterruptFrame) {
    dump_exception("Coprocessor Segment Overrun (#CSO)!", frame, false, None);
    halt();
}

//#TS vector 10 — Invalid TSS, fault; error code = the offending selector/index.
pub fn invalid_tss(frame: &InterruptFrame) {
    dump_exception("Invalid TSS (#TS)!", frame, true, None);
    halt();
}

//#NP vector 11 — Segment Not Present, fault; error code = the selector.
pub fn segment_not_present(frame: &InterruptFrame) {
    dump_exception("Segment Not Present (#NP)!", frame, true, None);
    halt();
}

//#SS vector 12 — Stack-Segment Fault, fault; error code = selector or 0.
pub fn stack_segment_fault(frame: &InterruptFrame) {
    dump_exception("Stack Segment Fault (#SS)!", frame, true, None);
    halt();
}

//#GP vector 13 — General Protection, fault; error code = selector or 0.
// The "something illegal happened" catch-all: bad selector, privileged
// instruction, null-DS load in 32-bit mode, ...
pub fn general_protection_fault(frame: &InterruptFrame) {
    dump_exception("General Protection Fault (#GP)!", frame, true, None);
    halt();
}

//#PF vector 14 — Page Fault, fault; error code describes the access.
// Recoverable once paging exists (plan.md Phase 4); until then it is fatal —
// `iret` would re-execute the same invalid access. The faulting linear
// address is read from `CR2` and printed in the dump.
pub fn page_fault(frame: &InterruptFrame) {
    let cr2 = fault_cr2();
    dump_exception("Page Fault (#PF)!", frame, true, cr2);
    halt();
}

/// Faulting linear address from `CR2`, only available on the real target.
#[cfg(not(test))]
fn fault_cr2() -> Option<u32> {
    let mut val: u32 = 0;
    // SAFETY: `CR2` holds the faulting linear address on a #PF and is always
    // readable; no memory is touched.
    unsafe {
        asm!("mov {0:e}, cr2", out(reg) val, options(nomem, nostack, preserves_flags));
    }
    Some(val)
}

/// Host tests cannot read `CR2` (privileged instruction, ring 0 only).
#[cfg(test)]
fn fault_cr2() -> Option<u32> {
    None
}

//#MF vector 16 — x87 FPU Error (fired on FWAIT/FNINIT when CR0.NE=0).
// Fatal; `iret` would re-execute the x87 instruction.
pub fn floating_point_error(frame: &InterruptFrame) {
    dump_exception("x87 Floating Point Exception (#MF)!", frame, false, None);
    halt();
}

//#AC vector 17 — Alignment Check, fault (CR0.AM + EFLAGS.AC, CPL 3 mostly);
// the CPU pushes an error code (always 0). Fatal today.
pub fn alignment_check(frame: &InterruptFrame) {
    dump_exception("Alignment Check (#AC)!", frame, true, None);
    halt();
}

//#MC vector 18 — Machine Check, abort-class hardware error.
// State is not trustworthy: dump what is safe and halt.
pub fn machine_check(frame: &InterruptFrame) {
    dump_exception("Machine Check (#MC)!", frame, false, None);
    halt();
}

//#XM/XF vector 19 — SIMD Floating Point Exception (SSE fault).
// Fatal; `iret` would re-execute the SSE instruction.
pub fn simd_floating_point(frame: &InterruptFrame) {
    dump_exception("SIMD Floating Point Exception (#XM)!", frame, false, None);
    halt();
}

//#VE vector 20 — Virtualization Exception (requires VMX; cannot fire on this
// bare-metal/legacy target, but the gate is wired for completeness).
pub fn virtualization(frame: &InterruptFrame) {
    dump_exception("Virtualization Exception (#VE)!", frame, false, None);
    halt();
}

//#CP vector 21 — Control Protection (CET: shadow stack / IBT violations).
// NOTE: the NASM stub keeps this vector in the NOERR group (idt.asm), so an
// error code pushed by a real CET event would misalign this frame. CET does
// not exist on the i686 target, and `int $21` pushes no error code, so the
// dump stays consistent. See the annotation in idt.asm.
pub fn control_protection(frame: &InterruptFrame) {
    dump_exception("Control Protection Exception (#CP)!", frame, false, None);
    halt();
}

//#SX vector 30 — Security Exception (AMD; newer CPUs push an error code).
// The NASM stub uses the ERRCODE form here (idt.asm).
pub fn security_exception(frame: &InterruptFrame) {
    dump_exception("Security Exception (#SX)!", frame, true, None);
    halt();
}

// Reserved vectors 15 and 22–31 (minus 30, see security_exception) — the CPU
// never raises them, but every gate is PRESENT, so `int $n` software
// interrupts DO reach here. Reaching this handler means either a stray `int`
// or corruption: dump and halt.
pub fn reserved(frame: &InterruptFrame) {
    dump_exception("Reserved Vector (15, 22-29, 31)!", frame, false, None);
    halt();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the pure composition and returns the payload as a string.
    fn text(title: &str, show_error_code: bool) -> String {
        let (buf, len) = build_dump_text(title, show_error_code);
        String::from_utf8_lossy(&buf[..len]).into_owned()
    }

    #[test]
    fn dump_text_without_error_code() {
        assert_eq!(
            text("Divide Error (#DE)!", false),
            "Divide Error (#DE)!\nEIP=\nCS=\nEFLAGS=\n"
        );
    }

    #[test]
    fn dump_text_with_error_code() {
        assert_eq!(
            text("General Protection Fault (#GP)!", true),
            "General Protection Fault (#GP)!\nEIP=\nCS=\nEFLAGS=\nERR=\n"
        );
    }

    #[test]
    fn dump_text_truncates_overlong_title() {
        // Must not panic and must fill exactly the buffer capacity.
        let (_, len) = build_dump_text(&"x".repeat(200), false);
        assert_eq!(len, DUMP_BUF_LEN);
    }

    #[test]
    fn columns_match_label_lengths() {
        // `put_hex_at` starts each value right after its label; these
        // constants are the layout contract between `build_dump_text`
        // labels and the `put_hex_at` call sites.
        assert_eq!(COL_EIP, "EIP=".len());
        assert_eq!(COL_CS, "CS=".len());
        assert_eq!(COL_EFLAGS, "EFLAGS=".len());
        assert_eq!(COL_ERR, "ERR=".len());
    }
}
