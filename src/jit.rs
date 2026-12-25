//! Method JIT for lua514rs: compiles Lua bytecode protos to x64 machine code.
//!
//! Design:
//! - Whole-proto compilation on first call (cached in `Proto::jit_fn`).
//! - Bytecode registers stay in the interpreter stack frame (memory), just
//!   like a baseline JIT; arithmetic uses SSE registers as temporaries.
//! - Every supported op has exact Lua 5.1.4 semantics: fast numeric paths
//!   with runtime guards, slow paths calling the same Rust helpers as the
//!   interpreter (metamethods, string coercion, table growth, calls).
//! - Unsupported opcodes compile to a deopt stub that returns to the
//!   interpreter at that exact pc with all registers materialized.
//! - Protos containing no deopt stub (`jit_clean`) can be called directly
//!   from compiled code without an interpreter wrapper.

use crate::object::*;
use crate::opcode::{self, Instr, Op};
use crate::state::State;
use crate::vm::CallFrame;
use crate::value::*;

// ---------------- x64 assembler ----------------

pub struct Asm {
    pub buf: Vec<u8>,
    pub fixups: Vec<(String, usize)>,
    pub labels: std::collections::HashMap<String, usize>,
}

const RAX: u8 = 0;
const RCX: u8 = 1;
const RDX: u8 = 2;
const RBX: u8 = 3;
const RSI: u8 = 6;
const RDI: u8 = 7;
const RBP: u8 = 5;
const R8: u8 = 8;
const R9: u8 = 9;
const R10: u8 = 10;
const R11: u8 = 11;
const R12: u8 = 12;
const R13: u8 = 13;
const R14: u8 = 14;
const R15: u8 = 15;
const XMM0: u8 = 0;
const XMM1: u8 = 1;
const XMM2: u8 = 2;
const XMM3: u8 = 3;

const CC_B: u8 = 2;  // CF=1 (below)
const CC_AE: u8 = 3; // CF=0 (above or equal)
const CC_E: u8 = 4;  // ZF=1
const CC_NE: u8 = 5; // ZF=0
const CC_BE: u8 = 6; // CF=1 or ZF=1
const CC_A: u8 = 7;  // CF=0 and ZF=0
const CC_S: u8 = 8;  // SF=1
const CC_JP: u8 = 10; // parity=1 (unordered for ucomisd)
const CC_NP: u8 = 11; // parity=0 (ordered)
const CC_L: u8 = 12;  // signed less
const CC_GE: u8 = 13; // signed greater/equal
const CC_LE: u8 = 14; // signed less/equal
const CC_G: u8 = 15;  // signed greater

impl Asm {
    pub fn new() -> Asm {
        Asm { buf: Vec::with_capacity(4096), fixups: Vec::new(), labels: std::collections::HashMap::new() }
    }
    pub fn label(&mut self, name: &str) {
        self.labels.insert(name.to_string(), self.buf.len());
    }
    pub fn nop(&mut self) { self.buf.push(0x90); }
    /// Pad with multi-byte NOPs so the next emitted byte starts at a
    /// multiple of `align` while executing as few instructions as possible.
    pub fn align(&mut self, align: usize) {
        const LONG: [&[u8]; 9] = [
            &[0x90],
            &[0x66, 0x90],
            &[0x0f, 0x1f, 0x00],
            &[0x0f, 0x1f, 0x40, 0x00],
            &[0x0f, 0x1f, 0x44, 0x00, 0x00],
            &[0x66, 0x0f, 0x1f, 0x44, 0x00, 0x00],
            &[0x0f, 0x1f, 0x80, 0x00, 0x00, 0x00, 0x00],
            &[0x0f, 0x1f, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
            &[0x66, 0x0f, 0x1f, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
        ];
        while self.buf.len() % align != 0 {
            let rem = align - self.buf.len() % align;
            let n = rem.min(9);
            self.buf.extend_from_slice(LONG[n - 1]);
        }
    }
    /// Emit exactly `n` bytes of NOP padding (multi-byte where possible).
    pub fn pad_bytes(&mut self, mut n: usize) {
        const LONG: [&[u8]; 9] = [
            &[0x90],
            &[0x66, 0x90],
            &[0x0f, 0x1f, 0x00],
            &[0x0f, 0x1f, 0x40, 0x00],
            &[0x0f, 0x1f, 0x44, 0x00, 0x00],
            &[0x66, 0x0f, 0x1f, 0x44, 0x00, 0x00],
            &[0x0f, 0x1f, 0x80, 0x00, 0x00, 0x00, 0x00],
            &[0x0f, 0x1f, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
            &[0x66, 0x0f, 0x1f, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
        ];
        while n > 0 {
            let k = n.min(9);
            self.buf.extend_from_slice(LONG[k - 1]);
            n -= k;
        }
    }
    fn b(&mut self, x: u8) { self.buf.push(x); }
    fn w32(&mut self, x: u32) { self.buf.extend_from_slice(&x.to_le_bytes()); }
    fn rex(&mut self, w: bool, r: bool, x: bool, b: bool) {
        let mut v = 0x40u8;
        if w { v |= 8; }
        if r { v |= 4; }
        if x { v |= 2; }
        if b { v |= 1; }
        if v != 0x40 { self.b(v); }
    }
    pub fn mov_imm64(&mut self, r: u8, imm: u64) {
        if r >= 8 { self.b(0x49); } else { self.b(0x48); }
        self.b(0xb8 + (r & 7));
        self.buf.extend_from_slice(&imm.to_le_bytes());
    }
    pub fn mov_r64_r64(&mut self, dst: u8, src: u8) {
        self.rex(true, src >= 8, false, dst >= 8);
        self.b(0x89);
        self.b(0xc0 | ((src & 7) << 3) | (dst & 7));
    }
    fn mem_modrm_disp(&mut self, reg: u8, base: u8, disp: i32) {
        let r = (reg & 7) << 3;
        let b = base & 7;
        if disp == 0 && b != 5 {
            self.b(r | b);
            if b == 4 { self.b(0x24); }
        } else if (-128..=127).contains(&disp) {
            self.b(0x40 | r | b);
            if b == 4 { self.b(0x24); }
            self.b(disp as u8);
        } else {
            self.b(0x80 | r | b);
            if b == 4 { self.b(0x24); }
            self.w32(disp as u32);
        }
    }
    pub fn mov_r64_mem(&mut self, dst: u8, base: u8, disp: i32) {
        self.rex(true, dst >= 8, false, base >= 8);
        self.b(0x8b);
        self.mem_modrm_disp(dst, base, disp);
    }
    pub fn mov_r32_imm32(&mut self, reg: u8, imm: u32) {
        if reg >= 8 { self.buf.push(0x41); }
        self.buf.push(0xB8 + (reg & 7));
        self.buf.extend_from_slice(&imm.to_le_bytes());
    }
    pub fn mov_mem_r32_r32(&mut self, base: u8, disp: i32, src: u8) {
        let mut rex = 0u8;
        if src >= 8 { rex |= 0x44; }
        if base >= 8 { rex |= 0x41; }
        if rex != 0 { self.buf.push(rex); }
        self.buf.push(0x89);
        self.mem_modrm_disp(src, base, disp);
    }
    pub fn lea_rip_disp(&mut self, dst: u8, disp: i32) {
        if dst >= 8 { self.buf.push(0x4C); } else { self.buf.push(0x48); }
        self.buf.push(0x8D);
        self.buf.push(0x05 | ((dst & 7) << 3));
        self.buf.extend_from_slice(&disp.to_le_bytes());
    }
    pub fn cpuid(&mut self) {
        self.buf.push(0x0F); self.buf.push(0xA2);
    }
    pub fn mov_r64_mem_disp32(&mut self, dst: u8, base: u8, disp: i32) {
        self.rex(true, dst >= 8, false, base >= 8);
        self.b(0x8b);
        self.b(0x80 | ((dst & 7) << 3) | (base & 7));
        self.w32(disp as u32);
    }
    pub fn mov_mem_disp32_r64(&mut self, base: u8, disp: i32, src: u8) {
        self.rex(true, src >= 8, false, base >= 8);
        self.b(0x89);
        self.b(0x80 | ((src & 7) << 3) | (base & 7));
        self.w32(disp as u32);
    }
    pub fn movsd_xmm_mem_disp32(&mut self, x: u8, base: u8, disp: i32) {
        self.b(0xf2);
        self.rex(false, x >= 8, false, base >= 8);
        self.b(0x0f);
        self.b(0x10);
        self.b(0x80 | ((x & 7) << 3) | (base & 7));
        self.w32(disp as u32);
    }
    pub fn movsd_mem_disp32_xmm(&mut self, base: u8, disp: i32, x: u8) {
        self.b(0xf2);
        self.rex(false, x >= 8, false, base >= 8);
        self.b(0x0f);
        self.b(0x11);
        self.b(0x80 | ((x & 7) << 3) | (base & 7));
        self.w32(disp as u32);
    }
    pub fn bt_r64_imm(&mut self, reg: u8, bit: u8) {
        self.rex(true, false, false, reg >= 8);
        self.b(0x0f); self.b(0xba);
        self.b(0xe0 | (reg & 7));
        self.b(bit);
    }
    pub fn mov_mem_r64(&mut self, base: u8, disp: i32, src: u8) {
        self.rex(true, src >= 8, false, base >= 8);
        self.b(0x89);
        self.mem_modrm_disp(src, base, disp);
    }
    pub fn movsd_xmm_mem(&mut self, x: u8, base: u8, disp: i32) {
        self.b(0xf2);
        self.rex(false, x >= 8, false, base >= 8);
        self.b(0x0f);
        self.b(0x10);
        self.mem_modrm_disp(x, base, disp);
    }
    pub fn movsd_xmm_xmm(&mut self, dst: u8, src: u8) {
        if dst == src { return; }
        // Full 128-bit movaps register move; avoids false loop-carried
        // dependencies and matches the zero-prefix encoding the CPU can
        // eliminate at rename.
        self.rex(false, dst >= 8, false, src >= 8);
        self.b(0x0f);
        self.b(0x28);
        self.b(0xc0 | ((dst & 7) << 3) | (src & 7));
    }
    pub fn movsd_mem_xmm(&mut self, base: u8, disp: i32, x: u8) {
        self.b(0xf2);
        self.rex(false, x >= 8, false, base >= 8);
        self.b(0x0f);
        self.b(0x11);
        self.mem_modrm_disp(x, base, disp);
    }
    pub fn movsd_mem_idx_xmm(&mut self, base: u8, idx: u8, disp: i32, x: u8) {
        self.b(0xf2);
        self.rex(false, x >= 8, idx >= 8, base >= 8);
        self.b(0x0f);
        self.b(0x11);
        self.mem_idx_modrm_disp(x, base, idx, disp);
    }
    pub fn movsd_xmm_mem_idx(&mut self, x: u8, base: u8, idx: u8, disp: i32) {
        self.b(0xf2);
        self.rex(false, x >= 8, idx >= 8, base >= 8);
        self.b(0x0f);
        self.b(0x10);
        self.mem_idx_modrm_disp(x, base, idx, disp);
    }
    fn xmm_binop_mem_idx(&mut self, op: u8, dst: u8, base: u8, idx: u8, disp: i32) {
        self.b(0xf2);
        self.rex(false, dst >= 8, idx >= 8, base >= 8);
        self.b(0x0f);
        self.b(op);
        self.mem_idx_modrm_disp(dst, base, idx, disp);
    }
    pub fn addsd_mem_idx(&mut self, dst: u8, base: u8, idx: u8, disp: i32) { self.xmm_binop_mem_idx(0x58, dst, base, idx, disp); }
    pub fn subsd_mem_idx(&mut self, dst: u8, base: u8, idx: u8, disp: i32) { self.xmm_binop_mem_idx(0x5c, dst, base, idx, disp); }
    pub fn mulsd_mem_idx(&mut self, dst: u8, base: u8, idx: u8, disp: i32) { self.xmm_binop_mem_idx(0x59, dst, base, idx, disp); }
    pub fn divsd_mem_idx(&mut self, dst: u8, base: u8, idx: u8, disp: i32) { self.xmm_binop_mem_idx(0x5e, dst, base, idx, disp); }
    fn xmm_binop_mem(&mut self, op: u8, dst: u8, base: u8, disp: i32) {
        self.b(0xf2);
        self.rex(false, dst >= 8, false, base >= 8);
        self.b(0x0f);
        self.b(op);
        self.mem_modrm_disp(dst, base, disp);
    }
    pub fn addsd_mem(&mut self, d: u8, base: u8, disp: i32) { self.xmm_binop_mem(0x58, d, base, disp); }
    pub fn subsd_mem(&mut self, d: u8, base: u8, disp: i32) { self.xmm_binop_mem(0x5c, d, base, disp); }
    pub fn mulsd_mem(&mut self, d: u8, base: u8, disp: i32) { self.xmm_binop_mem(0x59, d, base, disp); }
    pub fn divsd_mem(&mut self, d: u8, base: u8, disp: i32) { self.xmm_binop_mem(0x5e, d, base, disp); }
    fn xmm_binop_mem_disp32(&mut self, op: u8, dst: u8, base: u8, disp: i32) {
        self.b(0xf2);
        self.rex(false, dst >= 8, false, base >= 8);
        self.b(0x0f);
        self.b(op);
        self.b(0x80 | ((dst & 7) << 3) | (base & 7));
        if base & 7 == 4 { self.b(0x24); }
        self.w32(disp as u32);
    }
    pub fn addsd_mem_disp32(&mut self, d: u8, base: u8, disp: i32) { self.xmm_binop_mem_disp32(0x58, d, base, disp); }
    pub fn subsd_mem_disp32(&mut self, d: u8, base: u8, disp: i32) { self.xmm_binop_mem_disp32(0x5c, d, base, disp); }
    pub fn mulsd_mem_disp32(&mut self, d: u8, base: u8, disp: i32) { self.xmm_binop_mem_disp32(0x59, d, base, disp); }
    pub fn divsd_mem_disp32(&mut self, d: u8, base: u8, disp: i32) { self.xmm_binop_mem_disp32(0x5e, d, base, disp); }
    pub fn movq_xmm_r64(&mut self, x: u8, r: u8) {
        self.b(0x66);
        self.rex(true, x >= 8, false, r >= 8);
        self.b(0x0f);
        self.b(0x6e);
        self.b(0xc0 | ((x & 7) << 3) | (r & 7));
    }
    pub fn movq_r64_xmm(&mut self, r: u8, x: u8) {
        self.b(0x66);
        self.rex(true, x >= 8, false, r >= 8);
        self.b(0x0f);
        self.b(0x7e);
        self.b(0xc0 | ((x & 7) << 3) | (r & 7));
    }
    fn xmm_binop(&mut self, op: u8, dst: u8, src: u8) {
        self.b(0xf2);
        self.rex(false, dst >= 8, false, src >= 8);
        self.b(0x0f);
        self.b(op);
        self.b(0xc0 | ((dst & 7) << 3) | (src & 7));
    }
    pub fn addsd(&mut self, d: u8, s: u8) { self.xmm_binop(0x58, d, s); }
    pub fn subsd(&mut self, d: u8, s: u8) { self.xmm_binop(0x5c, d, s); }
    pub fn mulsd(&mut self, d: u8, s: u8) { self.xmm_binop(0x59, d, s); }
    pub fn divsd(&mut self, d: u8, s: u8) { self.xmm_binop(0x5e, d, s); }
    pub fn sqrtsd(&mut self, d: u8, s: u8) { self.xmm_binop(0x51, d, s); }
    pub fn pxor(&mut self, d: u8, s: u8) {
        self.b(0x66);
        self.rex(false, d >= 8, false, s >= 8);
        self.b(0x0f);
        self.b(0xef);
        self.b(0xc0 | ((d & 7) << 3) | (s & 7));
    }
    pub fn add_imm(&mut self, r: u8, imm: i32) {
        self.rex(true, false, false, r >= 8);
        self.b(0x81);
        self.b(0xc0 | (r & 7));
        self.w32(imm as u32);
    }
    pub fn lea_r64_disp8(&mut self, dst: u8, base: u8, disp: i8) {
        self.rex(true, dst >= 8, false, base >= 8);
        self.b(0x8d);
        self.b(0x40 | ((dst & 7) << 3) | (base & 7));
        if base & 7 == 4 { self.b(0x24); }
        self.b(disp as u8);
    }
    pub fn add_rsp_imm(&mut self, imm: i32) {
        self.b(0x48);
        self.b(0x81);
        self.b(0xc4);
        self.w32(imm as u32);
    }
    pub fn sub_rsp_imm(&mut self, imm: i32) {
        self.b(0x48);
        self.b(0x81);
        self.b(0xec);
        self.w32(imm as u32);
    }
    pub fn cmp_imm(&mut self, r: u8, imm: i32) {
        self.rex(true, false, false, r >= 8);
        self.b(0x81);
        self.b(0xf8 | (r & 7));
        self.w32(imm as u32);
    }
    pub fn cmp_word_mem_idx_imm(&mut self, base: u8, idx: u8, disp: i32, imm: u16) {
        self.b(0x66);
        self.rex(false, false, idx >= 8, base >= 8);
        self.b(0x81);
        let r = 7u8 << 3;
        let b = base & 7;
        let i = idx & 7;
        let sib = (3 << 6) | (i << 3) | b;
        if (-128..=127).contains(&disp) {
            self.b(0x40 | r | 4);
            self.b(sib);
            self.b(disp as u8);
        } else {
            self.b(0x80 | r | 4);
            self.b(sib);
            self.w32(disp as u32);
        }
        self.b((imm & 0xff) as u8);
        self.b((imm >> 8) as u8);
    }
    pub fn cmp_r64_mem(&mut self, a: u8, base: u8, disp: i32) {
        self.rex(true, a >= 8, false, base >= 8);
        self.b(0x3b);
        self.mem_modrm_disp(a, base, disp);
    }
    pub fn cmp_r64_r64(&mut self, a: u8, b: u8) {
        // cmp a, b  (flags = a - b): 39 /r is CMP r/m64, r64
        self.rex(true, b >= 8, false, a >= 8);
        self.b(0x39);
        self.b(0xc0 | ((b & 7) << 3) | (a & 7));
    }
    pub fn test_r64_r64(&mut self, a: u8, b: u8) {
        self.rex(true, b >= 8, false, a >= 8);
        self.b(0x85);
        self.b(0xc0 | ((b & 7) << 3) | (a & 7));
    }
    pub fn or_r64_r64(&mut self, dst: u8, src: u8) {
        self.rex(true, src >= 8, false, dst >= 8);
        self.b(0x09);
        self.b(0xc0 | ((src & 7) << 3) | (dst & 7));
    }
    pub fn and_r64_r64(&mut self, dst: u8, src: u8) {
        self.rex(true, src >= 8, false, dst >= 8);
        self.b(0x21);
        self.b(0xc0 | ((src & 7) << 3) | (dst & 7));
    }
    pub fn xor_r64_r64(&mut self, dst: u8, src: u8) {
        self.rex(true, src >= 8, false, dst >= 8);
        self.b(0x31);
        self.b(0xc0 | ((src & 7) << 3) | (dst & 7));
    }
    pub fn add_r64_r64(&mut self, dst: u8, src: u8) {
        self.rex(true, src >= 8, false, dst >= 8);
        self.b(0x01);
        self.b(0xc0 | ((src & 7) << 3) | (dst & 7));
    }
    pub fn shl_r64_imm(&mut self, dst: u8, imm: u8) {
        self.rex(true, false, false, dst >= 8);
        self.b(0xc1);
        self.b(0xc0 | (4 << 3) | (dst & 7));
        self.b(imm);
    }
    pub fn sar_r64_imm(&mut self, dst: u8, imm: u8) {
        self.rex(true, false, false, dst >= 8);
        self.b(0xc1);
        self.b(0xf8 | (dst & 7));
        self.b(imm);
    }
    pub fn shr_r64_imm(&mut self, dst: u8, imm: u8) {
        self.rex(true, false, false, dst >= 8);
        self.b(0xc1);
        self.b(0xc0 | (5 << 3) | (dst & 7));
        self.b(imm);
    }
    pub fn movzx_r64_mem8(&mut self, dst: u8, base: u8, disp: i32) {
        self.rex(true, dst >= 8, false, base >= 8);
        self.b(0x0f);
        self.b(0xb6);
        self.mem_modrm_disp(dst, base, disp);
    }
    pub fn movzx_r64_r64(&mut self, dst: u8, src: u8) {
        // movzx dst, src8
        self.rex(true, dst >= 8, false, src >= 8);
        self.b(0x0f);
        self.b(0xb6);
        self.b(0xc0 | ((dst & 7) << 3) | (src & 7));
    }
    pub fn imul_r64_r64(&mut self, dst: u8, src: u8) {
        self.rex(true, dst >= 8, false, src >= 8);
        self.b(0x0f);
        self.b(0xaf);
        self.b(0xc0 | ((dst & 7) << 3) | (src & 7));
    }
    fn mem_idx_modrm_disp(&mut self, reg: u8, base: u8, idx: u8, disp: i32) {
        let r = (reg & 7) << 3;
        let b = base & 7;
        let i = idx & 7;
        let sib = (3 << 6) | (i << 3) | b;
        if disp == 0 && b != 5 {
            self.b(r | 4);
            self.b(sib);
        } else if (-128..=127).contains(&disp) {
            self.b(0x40 | r | 4);
            self.b(sib);
            self.b(disp as u8);
        } else {
            self.b(0x80 | r | 4);
            self.b(sib);
            self.w32(disp as u32);
        }
    }
    pub fn mov_r64_mem_idx(&mut self, dst: u8, base: u8, idx: u8, disp: i32) {
        self.rex(true, dst >= 8, idx >= 8, base >= 8);
        self.b(0x8b);
        self.mem_idx_modrm_disp(dst, base, idx, disp);
    }
    pub fn mov_mem_idx_r64(&mut self, base: u8, idx: u8, disp: i32, src: u8) {
        self.rex(true, src >= 8, idx >= 8, base >= 8);
        self.b(0x89);
        self.mem_idx_modrm_disp(src, base, idx, disp);
    }
    pub fn jmp_label(&mut self, name: &str) {
        self.b(0xe9);
        let pos = self.buf.len();
        self.w32(0);
        self.fixups.push((name.to_string(), pos));
    }
    pub fn call_label(&mut self, name: &str) {
        self.b(0xe8);
        let pos = self.buf.len();
        self.w32(0);
        self.fixups.push((name.to_string(), pos));
    }
    pub fn jcc_label(&mut self, cc: u8, name: &str) {
        self.b(0x0f);
        self.b(0x80 + cc);
        let pos = self.buf.len();
        self.w32(0);
        self.fixups.push((name.to_string(), pos));
    }
    pub fn cmovp_r64_r64(&mut self, dst: u8, src: u8) {
        self.rex(true, dst >= 8, false, src >= 8);
        self.b(0x0f);
        self.b(0x4a);
        self.b(0xc0 | ((dst & 7) << 3) | (src & 7));
    }
    pub fn cmovz_r64_r64(&mut self, dst: u8, src: u8) {
        self.rex(true, dst >= 8, false, src >= 8);
        self.b(0x0f);
        self.b(0x44);
        self.b(0xc0 | ((dst & 7) << 3) | (src & 7));
    }
    pub fn lea_r64_idx_scale8(&mut self, dst: u8, base: u8, idx: u8, disp: i32) {
        self.rex(true, dst >= 8, idx >= 8, base >= 8);
        self.b(0x8d);
        self.mem_idx_modrm_disp(dst, base, idx, disp);
    }
    pub fn cmp_word_mem_imm(&mut self, base: u8, disp: i32, imm: u16) {
        self.b(0x66);
        self.rex(false, false, false, base >= 8);
        self.b(0x81);
        self.mem_modrm_disp(7, base, disp);
        self.b((imm & 0xff) as u8);
        self.b((imm >> 8) as u8);
    }
    pub fn call_r64(&mut self, r: u8) {
        if r >= 8 { self.b(0x41); }
        self.b(0xff);
        self.b(0xc0 | (2 << 3) | (r & 7));
    }
    pub fn ret(&mut self) { self.b(0xc3); }
    pub fn push(&mut self, r: u8) {
        if r >= 8 { self.b(0x41); }
        self.b(0x50 + (r & 7));
    }
    pub fn pop(&mut self, r: u8) {
        if r >= 8 { self.b(0x41); }
        self.b(0x58 + (r & 7));
    }
    pub fn resolve(&mut self) -> bool {
        for (name, pos) in self.fixups.clone() {
            if let Some(&t) = self.labels.get(&name) {
                let disp = t as i64 - (pos as i64 + 4);
                let bytes = (disp as i32).to_le_bytes();
                self.buf[pos..pos + 4].copy_from_slice(&bytes);
            } else {
                return false;
            }
        }
        true
    }
    pub fn ucomisd(&mut self, a: u8, b: u8) {
        self.b(0x66);
        self.rex(false, a >= 8, false, b >= 8);
        self.b(0x0f);
        self.b(0x2e);
        self.b(0xc0 | ((a & 7) << 3) | (b & 7));
    }
    pub fn ucomisd_mem(&mut self, a: u8, base: u8, disp: i32) {
        self.b(0x66);
        self.rex(false, a >= 8, false, base >= 8);
        self.b(0x0f);
        self.b(0x2e);
        self.mem_modrm_disp(a, base, disp);
    }
    pub fn cvtsi2sd(&mut self, x: u8, r: u8) {
        self.b(0xf2);
        self.rex(true, x >= 8, false, r >= 8);
        self.b(0x0f);
        self.b(0x2a);
        self.b(0xc0 | ((x & 7) << 3) | (r & 7));
    }
    pub fn cvttsd2si(&mut self, r: u8, x: u8) {
        self.b(0xf2);
        self.rex(true, r >= 8, false, x >= 8);
        self.b(0x0f);
        self.b(0x2c);
        self.b(0xc0 | ((r & 7) << 3) | (x & 7));
    }
    pub fn roundsd_floor(&mut self, d: u8, s: u8) {
        self.b(0x66);
        self.rex(false, d >= 8, false, s >= 8);
        self.b(0x0f);
        self.b(0x3a);
        self.b(0x0b);
        self.b(0xc0 | ((d & 7) << 3) | (s & 7));
        self.b(0x01);
    }
    pub fn roundsd_trunc(&mut self, d: u8, s: u8) {
        self.b(0x66);
        self.rex(false, d >= 8, false, s >= 8);
        self.b(0x0f);
        self.b(0x3a);
        self.b(0x0b);
        self.b(0xc0 | ((d & 7) << 3) | (s & 7));
        self.b(0x03);
    }
}

// ---------------- JIT context / ABI ----------------

#[repr(C)]
pub struct JitCtx {
    pub deopt_pc: u64,     // 0
    pub ret_base: u64,     // 8
    pub ret_count: u64,    // 16
    pub error: u64,        // 24
    pub err_val: u64,      // 32
    pub regs: *mut u64,    // 40
    pub st: *mut State,    // 48
    pub th: *mut Thread,   // 56
    pub closure: *mut LuaClosure, // 64
    pub frame_base: u64,   // 72
    pub consts: *const u64, // 80
    pub env: u64,          // 88
    pub dbg1: u64,         // 96
    pub dbg2: u64,         // 104
    pub cache_base: *mut u64, // 112
    pub inv_arrays: [u64; 4], // 120: arr0,len0,arr1,len1
    pub inv_consts: [u64; 8], // 152: hoisted inline-leaf constants (ctx reload backing)
}

const CTX_REGS: i32 = 40;

pub enum JitRunResult {
    Deopt(usize),
    Returned(Vec<Value>),
    Error(Value),
}

type JitFn = unsafe extern "C" fn(*mut JitCtx) -> u64;

#[inline]
fn rk_read(ctx: *mut JitCtx, field: usize) -> Value {
    unsafe {
        if field & 0x100 != 0 {
            *(*ctx).consts.add(field & 0xff)
        } else {
            *(*ctx).regs.add(field & 0xff)
        }
    }
}

#[inline]
unsafe fn refresh_regs(ctx: *mut JitCtx) {
    let th = (*ctx).th;
    let base = (*ctx).frame_base as usize;
    (*ctx).regs = (*th).stack.as_mut_ptr().add(base);
}

#[inline]
unsafe fn safe_gc(ctx: *mut JitCtx) {
    let st = &mut *(*ctx).st;
    if st.gc_pending && st.gc_enabled && !st.in_gc {
        st.collect_garbage();
    }
}

#[inline]
unsafe fn set_error(ctx: *mut JitCtx, e: Value) -> i64 {
    (*ctx).error = 1;
    (*ctx).err_val = e;
    refresh_regs(ctx);
    -1
}

unsafe extern "C" fn jit_arith_slow(ctx: *mut JitCtx, opid: u64, a: u64, bfield: u64, cfield: u64) -> i64 {
    let st = &mut *(*ctx).st;
    let x = rk_read(ctx, bfield as usize);
    let y = rk_read(ctx, cfield as usize);
    let op = Op::from_u8(opid as u8);
    let mut prot: Vec<Value> = Vec::new();
    let r = if op == Op::Unm {
        crate::vm::arith_op(st, Op::Unm, x, make_number(0.0), &mut prot)
    } else {
        crate::vm::arith_op(st, op, x, y, &mut prot)
    };
    match r {
        Ok(v) => {
            refresh_regs(ctx);
            *(*ctx).regs.add(a as usize) = v;
            safe_gc(ctx);
            0
        }
        Err(e) => set_error(ctx, e),
    }
}

unsafe extern "C" fn jit_cmp_slow(ctx: *mut JitCtx, opid: u64, expect: u64, bfield: u64, cfield: u64) -> i64 {
    let st = &mut *(*ctx).st;
    let x = rk_read(ctx, bfield as usize);
    let y = rk_read(ctx, cfield as usize);
    let op = Op::from_u8(opid as u8);
    let mut prot: Vec<Value> = Vec::new();
    let r = match op {
        Op::Eq => crate::vm::values_equal(st, x, y, &mut prot),
        Op::Lt => crate::vm::less_than(st, x, y, &mut prot),
        _ => crate::vm::less_eq(st, x, y, &mut prot),
    };
    match r {
        Ok(tru) => {
            refresh_regs(ctx);
            safe_gc(ctx);
            if tru != (expect != 0) { 1 } else { 0 }
        }
        Err(e) => set_error(ctx, e),
    }
}

unsafe extern "C" fn jit_len(ctx: *mut JitCtx, a: u64, b: u64) -> i64 {
    let st = &mut *(*ctx).st;
    let x = *(*ctx).regs.add(b as usize);
    let mut prot: Vec<Value> = Vec::new();
    match crate::vm::len_op(st, x, &mut prot) {
        Ok(v) => {
            refresh_regs(ctx);
            *(*ctx).regs.add(a as usize) = v;
            safe_gc(ctx);
            0
        }
        Err(e) => set_error(ctx, e),
    }
}

unsafe extern "C" fn jit_concat(ctx: *mut JitCtx, a: u64, b: u64, c: u64) -> i64 {
    let st = &mut *(*ctx).st;
    let x = *(*ctx).regs.add(b as usize);
    let y = *(*ctx).regs.add(c as usize);
    let mut prot: Vec<Value> = Vec::new();
    match crate::vm::concat_op(st, &[x, y], &mut prot) {
        Ok(v) => {
            refresh_regs(ctx);
            *(*ctx).regs.add(a as usize) = v;
            safe_gc(ctx);
            0
        }
        Err(e) => set_error(ctx, e),
    }
}

unsafe extern "C" fn jit_get_field_str(ctx: *mut JitCtx, a: u64, b: u64, kidx: u64) -> i64 {
    let st = &mut *(*ctx).st;
    let tbl = *(*ctx).regs.add(b as usize);
    let key = *(*ctx).consts.add(kidx as usize);
    if tag_of(tbl) == TAG_TABLE {
        let t = crate::value::obj_ptr::<Table>(tbl);
        if unsafe { (*t).metatable } == NIL {
            let v = crate::vm::table_raw_get_val(tbl, key);
            refresh_regs(ctx);
            *(*ctx).regs.add(a as usize) = v;
            return 0;
        }
    }
    let mut prot: Vec<Value> = Vec::new();
    match crate::vm::table_index(st, tbl, key, &mut prot) {
        Ok(v) => {
            refresh_regs(ctx);
            *(*ctx).regs.add(a as usize) = v;
            safe_gc(ctx);
            0
        }
        Err(e) => set_error(ctx, e),
    }
}

unsafe extern "C" fn jit_set_field_str(ctx: *mut JitCtx, a: u64, kidx: u64, cfield: u64) -> i64 {
    let st = &mut *(*ctx).st;
    let tbl = *(*ctx).regs.add(a as usize);
    let key = *(*ctx).consts.add(kidx as usize);
    let val = rk_read(ctx, cfield as usize);
    if tag_of(tbl) == TAG_TABLE {
        let t = crate::value::obj_ptr::<Table>(tbl);
        if unsafe { (*t).metatable } == NIL {
            crate::vm::table_raw_set(st, tbl, key, val);
            refresh_regs(ctx);
            safe_gc(ctx);
            return 0;
        }
    }
    let mut prot: Vec<Value> = Vec::new();
    match crate::vm::table_newindex(st, tbl, key, val, &mut prot) {
        Ok(()) => {
            refresh_regs(ctx);
            safe_gc(ctx);
            0
        }
        Err(e) => set_error(ctx, e),
    }
}

unsafe extern "C" fn jit_get_table_raw(ctx: *mut JitCtx, a: u64, b: u64, c: u64) -> i64 {
    let tbl = *(*ctx).regs.add(b as usize);
    let key = rk_read(ctx, c as usize);
    refresh_regs(ctx);
    let v = crate::vm::table_raw_get_val(tbl, key);
    *(*ctx).regs.add(a as usize) = v;
    0
}

unsafe extern "C" fn jit_set_table_raw(ctx: *mut JitCtx, a: u64, b: u64, c: u64) -> i64 {
    let st = &mut *(*ctx).st;
    let tbl = *(*ctx).regs.add(a as usize);
    let key = rk_read(ctx, b as usize);
    let val = rk_read(ctx, c as usize);
    crate::vm::table_raw_set(st, tbl, key, val);
    0
}

unsafe extern "C" fn jit_get_table(ctx: *mut JitCtx, a: u64, b: u64, cfield: u64) -> i64 {
    let st = &mut *(*ctx).st;
    let tbl = *(*ctx).regs.add(b as usize);
    let key = rk_read(ctx, cfield as usize);
    let mut prot: Vec<Value> = Vec::new();
    match crate::vm::table_index(st, tbl, key, &mut prot) {
        Ok(v) => {
            refresh_regs(ctx);
            *(*ctx).regs.add(a as usize) = v;
            safe_gc(ctx);
            0
        }
        Err(e) => set_error(ctx, e),
    }
}

unsafe extern "C" fn jit_set_table(ctx: *mut JitCtx, a: u64, bfield: u64, cfield: u64) -> i64 {
    let st = &mut *(*ctx).st;
    let tbl = *(*ctx).regs.add(a as usize);
    let key = rk_read(ctx, bfield as usize);
    let val = rk_read(ctx, cfield as usize);
    let mut prot: Vec<Value> = Vec::new();
    match crate::vm::table_newindex(st, tbl, key, val, &mut prot) {
        Ok(()) => {
            refresh_regs(ctx);
            safe_gc(ctx);
            0
        }
        Err(e) => set_error(ctx, e),
    }
}

unsafe extern "C" fn jit_new_table(ctx: *mut JitCtx, a: u64, b: u64, c: u64) -> i64 {
    let st = &mut *(*ctx).st;
    let t = st.new_table();
    if b > 0 || c > 0 {
        let tp = obj_ptr::<Table>(t);
        unsafe {
            if c > 0 {
                (*tp).array_resize(c as usize, NIL);
            }
            if b > 0 { (*tp).hash_resize((b as usize).next_power_of_two().max(8)); }
        }
    }
    *(*ctx).regs.add(a as usize) = t;
    safe_gc(ctx);
    0
}

unsafe extern "C" fn jit_closure(ctx: *mut JitCtx, a: u64, proto_idx: u64, pc: u64) -> i64 {
    let st = &mut *(*ctx).st;
    let parent = (*ctx).closure;
    let parent_proto = (*parent).proto;
    let child = {
        let pp = &*parent_proto;
        match pp.protos.get(proto_idx as usize) {
            Some(&p) => p,
            None => return set_error(ctx, st.new_string(b"bad closure proto")),
        }
    };
    refresh_regs(ctx);
    let regs = (*ctx).regs;
    let th = (*ctx).th;
    let envv = (*parent).env;
    let cl = st.new_lua_closure_env(child, envv);
    let clp = payload(cl) as *mut LuaClosure;
    let nup = (*child).upvals_info.len();
    for i in 0..nup {
        let dins = *(*parent_proto).code.as_ptr().add(pc as usize + 1 + i);
        let db = opcode::b(dins);
        let dc = opcode::c(dins);
        let uv = if db != 0 {
            let slot_ptr = regs.add(dc) as *mut Value;
            crate::vm::find_or_create_upval(st, th, slot_ptr)
        } else {
            let ups = &(*parent).upvals;
            if dc < ups.len() { ups[dc] } else { std::ptr::null_mut() }
        };
        if !uv.is_null() {
            let ups = &mut (*clp).upvals;
            if i < ups.len() { ups[i] = uv; }
        }
    }
    refresh_regs(ctx);
    *(*ctx).regs.add(a as usize) = cl;
    safe_gc(ctx);
    0
}

unsafe extern "C" fn jit_get_upval(ctx: *mut JitCtx, a: u64, b: u64) -> i64 {
    let cl = (*ctx).closure;
    let ups = &(*cl).upvals;
    let v = if (b as usize) < ups.len() {
        let uv = ups[b as usize];
        if uv.is_null() { NIL } else { *(*uv).value_ptr }
    } else { NIL };
    refresh_regs(ctx);
    *(*ctx).regs.add(a as usize) = v;
    0
}

unsafe extern "C" fn jit_set_upval(ctx: *mut JitCtx, a: u64, b: u64) -> i64 {
    let cl = (*ctx).closure;
    let val = *(*ctx).regs.add(a as usize);
    let ups = &(*cl).upvals;
    if (b as usize) < ups.len() {
        let uv = ups[b as usize];
        if !uv.is_null() {
            *(*uv).value_ptr = val;
        }
    }
    0
}

unsafe extern "C" fn jit_get_global(ctx: *mut JitCtx, a: u64, kidx: u64) -> i64 {
    let st = &mut *(*ctx).st;
    let key = *(*ctx).consts.add(kidx as usize);
    let env = (*ctx).env;
    let g = obj_ptr::<Table>(env);
    let mut v = crate::vm::get_global_value(st, g, key);
    if v == NIL {
        let mut prot: Vec<Value> = Vec::new();
        match crate::vm::table_index(st, env, key, &mut prot) {
            Ok(x) => v = x,
            Err(e) => return set_error(ctx, e),
        }
    }
    refresh_regs(ctx);
    *(*ctx).regs.add(a as usize) = v;
    safe_gc(ctx);
    0
}

unsafe extern "C" fn jit_set_global(ctx: *mut JitCtx, a: u64, kidx: u64) -> i64 {
    let st = &mut *(*ctx).st;
    let key = *(*ctx).consts.add(kidx as usize);
    let val = *(*ctx).regs.add(a as usize);
    let env = (*ctx).env;
    let mut prot: Vec<Value> = Vec::new();
    match crate::vm::table_newindex(st, env, key, val, &mut prot) {
        Ok(()) => {
            refresh_regs(ctx);
            safe_gc(ctx);
            0
        }
        Err(e) => set_error(ctx, e),
    }
}

unsafe extern "C" fn jit_forprep_slow(ctx: *mut JitCtx, a: u64) -> i64 {
    let st = &mut *(*ctx).st;
    refresh_regs(ctx);
    let regs = (*ctx).regs;
    let a = a as usize;
    let init = *regs.add(a);
    let limit = *regs.add(a + 1);
    let step = *regs.add(a + 2);
    let initn = crate::vm::to_number_coerce(st, init).unwrap_or(f64::NAN);
    let limitn = crate::vm::to_number_coerce(st, limit).unwrap_or(f64::NAN);
    let stepn = crate::vm::to_number_coerce(st, step).unwrap_or(f64::NAN);
    if initn.is_nan() || limitn.is_nan() || stepn.is_nan() {
        return set_error(ctx, crate::vm::err_string(st, "'for' initial value must be a number"));
    }
    let skip = if 0.0 < stepn { initn > limitn } else { initn < limitn };
    // Normalize hidden control slots so JIT ForLoop can work on raw doubles.
    *regs.add(a + 1) = make_number(limitn);
    *regs.add(a + 2) = make_number(stepn);
    *regs.add(a + 3) = make_number(initn);
    *regs.add(a + 4) = init;
    if skip { 1 } else { 0 }
}

unsafe extern "C" fn jit_forloop_slow(ctx: *mut JitCtx, a: u64) -> i64 {
    let st = &mut *(*ctx).st;
    refresh_regs(ctx);
    let regs = (*ctx).regs;
    let a = a as usize;
    let step = *regs.add(a + 2);
    let idx_old = *regs.add(a + 3);
    let limit = *regs.add(a + 1);
    let mut prot: Vec<Value> = Vec::new();
    let idx = match crate::vm::arith_op(st, Op::Add, idx_old, step, &mut prot) {
        Ok(v) => v,
        Err(e) => return set_error(ctx, e),
    };
    refresh_regs(ctx);
    let regs = (*ctx).regs;
    *regs.add(a + 3) = idx;
    *regs.add(a + 4) = idx;
    let stepn = crate::vm::to_number_coerce(st, step).unwrap_or(0.0);
    let idxn = crate::vm::to_number_coerce(st, idx).unwrap_or(f64::NAN);
    let limitn = crate::vm::to_number_coerce(st, limit).unwrap_or(f64::NAN);
    let cont = if stepn >= 0.0 { idxn <= limitn } else { idxn >= limitn };
    if cont { 0 } else { 1 }
}

unsafe extern "C" fn jit_call(ctx: *mut JitCtx, a: u64, b: u64, c: u64) -> i64 {
    let a = a as usize;
    let b = b as usize;
    let c = c as usize;
    let st = &mut *(*ctx).st;
    let th = (*ctx).th;
    let regs = (*ctx).regs;
    let fval = *regs.add(a);
    let nargs = b.saturating_sub(1);
    let want = c.saturating_sub(1);
    // Fast path: direct native call for clean Lua closures (no deopt stubs).
    if tag_of(fval) == TAG_FUNCTION {
        let p = payload(fval) as *mut u8;
        if !p.is_null() && unsafe { (*(p as *mut GcHeader)).kind } == GcKind::Closure {
            let clp = p as *mut LuaClosure;
            let proto = unsafe { (*clp).proto };
            if !proto.is_null() {
                let callee_base = (*ctx).frame_base as usize + a + 1;
                crate::vm::grow_stack(th, callee_base + unsafe { (*proto).max_stack });
                refresh_regs(ctx);
                let pcnt = unsafe { (*proto).param_count };
                if nargs < pcnt {
                    let rp = unsafe { (*ctx).regs };
                    for i in nargs..pcnt {
                        unsafe { *rp.add(a + 1 + i) = NIL; }
                    }
                }
                if unsafe { (*proto).jit_fn == 0 } {
                    let mut obs: Vec<Value> = Vec::with_capacity(pcnt);
                    let rp = unsafe { (*ctx).regs };
                    for i in 0..pcnt {
                        obs.push(unsafe { *rp.add(a + 1 + i) });
                    }
                    let _ = get_or_compile(proto, &obs, clp);
                }
                let jfn = unsafe { (*proto).jit_fn };
                if jfn != 0 {
                    let cregs = unsafe { (*ctx).regs.add(a + 1) };
                    let cenv = {
                        let e = unsafe { (*clp).env };
                        if e != NIL && tag_of(e) == TAG_TABLE { e } else { make_table(st.globals as *mut u8) }
                    };
                    let cconsts = unsafe { (*proto).constants.as_ptr() };
                    let mut cctx = JitCtx {
                        deopt_pc: 0, ret_base: 0, ret_count: 0, error: 0, err_val: NIL,
                        regs: cregs, st: (*ctx).st, th, closure: clp,
                        frame_base: callee_base as u64, consts: cconsts, env: cenv, dbg1: 0, dbg2: 0,
                        cache_base: unsafe { (*proto).jit_cache as *mut u64 },
                        inv_arrays: [0; 4], inv_consts: [0; 8],
                    };
                    let f: JitFn = unsafe { std::mem::transmute(jfn) };
                    let rc = unsafe { f(&mut cctx) };
                    if rc == 1 {
                        crate::vm::close_upvalues_pub(st, th, callee_base);
                        refresh_regs(ctx);
                        let rbase = cctx.ret_base as usize;
                        let rcount = cctx.ret_count as usize;
                        let src_base = callee_base + rbase;
                        unsafe {
                            let stk = &(*th).stack;
                            let regs2 = (*ctx).regs;
                            for i in 0..want {
                                let v = if i < rcount {
                                    stk.get(src_base + i).copied().unwrap_or(NIL)
                                } else { NIL };
                                *regs2.add(a + i) = v;
                            }
                        }
                        safe_gc(ctx);
                        return 0;
                    } else if rc == 2 {
                        crate::vm::close_upvalues_pub(st, th, callee_base);
                        (*ctx).error = 1;
                        (*ctx).err_val = cctx.err_val;
                        refresh_regs(ctx);
                        return -1;
                    } else if rc == 0 {
                        // Callee deoptimized mid-execution: resume its frame
                        // from deopt_pc in the interpreter on the existing stack.
                        let pc = cctx.deopt_pc as usize;
                        match crate::vm::resume_lua_frame(st, th, clp, callee_base, pc) {
                            Ok(vals) => {
                                refresh_regs(ctx);
                                let regs2 = (*ctx).regs;
                                for i in 0..want {
                                    unsafe {
                                        *regs2.add(a + i) = vals.get(i).copied().unwrap_or(NIL);
                                    }
                                }
                                safe_gc(ctx);
                                return 0;
                            }
                            Err(e) => {
                                crate::vm::close_upvalues_pub(st, th, callee_base);
                                (*ctx).error = 1;
                                (*ctx).err_val = e;
                                refresh_regs(ctx);
                                return -1;
                            }
                        }
                    } else if rc != 3 {
                        crate::vm::close_upvalues_pub(st, th, callee_base);
                        return set_error(ctx, st.new_string(b"internal jit deopt"));
                    }
                    // rc == 3: entry type guard failed; fall through to the
                    // generic interpreter call path with pipeline state intact.
                }
            }
        }
    }
    // Fast path: C closures (stdlib functions) executed directly without
    // allocating argument/result Vecs.
    if tag_of(fval) == TAG_FUNCTION {
        let p = payload(fval) as *mut u8;
        if !p.is_null() && unsafe { (*(p as *mut GcHeader)).kind } == GcKind::CClosure {
            let th = (*ctx).th;
            let cc = p as *mut CClosure;
            let cf = unsafe { (*cc).f };
            let base_old = unsafe { (*th).stack.len() };
            crate::vm::reserve_stack(th, base_old + nargs + 1);
            refresh_regs(ctx);
            unsafe {
                for i in 0..nargs {
                    let v = *(*ctx).regs.add(a + 1 + i);
                    (*th).stack.push(v);
                }
            }
            let (ob, on) = crate::api::api_window();
            crate::api::set_api_window(base_old, nargs);
            st.reserved[0] = fval;
            let nret = unsafe { cf(st as *mut State) };
            st.reserved[0] = NIL;
            crate::api::set_api_window(ob, on);
            if nret < 0 {
                let e = st.last_error;
                let e2 = if e == NIL { st.new_string(b"error") } else { e };
                st.last_error = NIL;
                unsafe { (*th).stack.truncate(base_old); }
                return set_error(ctx, e2);
            }
            unsafe {
                let stk = &mut (*th).stack;
                let nr = nret as usize;
                let start = stk.len().saturating_sub(nr);
                let regs = (*ctx).regs;
                for i in 0..want {
                    let v = if i < nr { stk.get(start + i).copied().unwrap_or(NIL) } else { NIL };
                    *regs.add(a + i) = v;
                }
                stk.truncate(base_old);
            }
            refresh_regs(ctx);
            safe_gc(ctx);
            return 0;
        }
    }
    // General path: run through the interpreter (which itself may use JIT).
    let mut args: Vec<Value> = Vec::with_capacity(nargs);
    unsafe {
        let regs2 = (*ctx).regs;
        for i in 0..nargs {
            args.push(*regs2.add(a + 1 + i));
        }
    }
    match crate::vm::call_value_inner_pub(st, fval, args) {
        Ok(vals) => {
            refresh_regs(ctx);
            unsafe {
                let regs2 = (*ctx).regs;
                for i in 0..want {
                    *regs2.add(a + i) = vals.get(i).copied().unwrap_or(NIL);
                }
            }
            safe_gc(ctx);
            0
        }
        Err(e) => set_error(ctx, e),
    }
}

unsafe extern "C" fn jit_call_resume_deopt(
    ctx: *mut JitCtx,
    a: u64,
    b: u64,
    c: u64,
    deopt_pc: u64,
    store_target: u64,
) -> i64 {
    let a = a as usize;
    let st = &mut *(*ctx).st;
    let th = (*ctx).th;
    let fval = *(*ctx).regs.add(a);
    if tag_of(fval) != TAG_FUNCTION {
        return set_error(ctx, st.new_string(b"bad deopt callee"));
    }
    let p = payload(fval) as *mut LuaClosure;
    let callee_base = (*ctx).frame_base as usize + a + 1;
    match crate::vm::resume_lua_frame(st, th, p, callee_base, deopt_pc as usize) {
        Ok(vals) => {
            refresh_regs(ctx);
            let want = (c as usize).saturating_sub(1);
            let regs = (*ctx).regs;
            if want == 1 {
                let v = vals.get(0).copied().unwrap_or(NIL);
                *regs.add(store_target as usize) = v;
            } else {
                for i in 0..want {
                    *regs.add(a + i) = vals.get(i).copied().unwrap_or(NIL);
                }
            }
            let _ = b;
            safe_gc(ctx);
            0
        }
        Err(e) => {
            crate::vm::close_upvalues_pub(st, th, callee_base);
            set_error(ctx, e)
        }
    }
}

// ---------------- code generator ----------------

fn emit_epilogue(asm: &mut Asm) {
    asm.add_rsp_imm(8);
    asm.pop(R13);
    asm.pop(R12);
    asm.pop(RBX);
    asm.pop(RBP);
    asm.ret();
}
const HASH_MUL: u64 = 0xff51_afd7_ed55_8ccd;

fn emit_deopt(asm: &mut Asm, pc: usize) {
    asm.mov_imm64(RAX, pc as u64);
    asm.mov_mem_r64(R13, 0, RAX);
    asm.mov_imm64(RAX, 0);
    emit_epilogue(asm);
}

fn reg_disp(r: usize) -> i32 { (r as i32) * 8 }

fn load_reg(asm: &mut Asm, dst: u8, r: usize) {
    asm.mov_r64_mem(dst, RBX, reg_disp(r));
}
fn store_reg(asm: &mut Asm, r: usize, src: u8) {
    asm.mov_mem_r64(RBX, reg_disp(r), src);
}

fn load_rk(asm: &mut Asm, proto: &Proto, field: usize, dst: u8) {
    if field & 0x100 != 0 {
        let idx = field & 0xff;
        asm.mov_r64_mem(dst, R12, reg_disp(idx));
    } else {
        load_reg(asm, dst, field & 0xff);
    }
    let _ = proto;
}

fn emit_helper_call(asm: &mut Asm, func: usize, args: &[u64]) {
    asm.mov_r64_r64(RDI, R13);
    let regs = [RSI, RDX, RCX, R8, R9];
    for (i, &a) in args.iter().enumerate() {
        if i < regs.len() {
            asm.mov_imm64(regs[i], a);
        }
    }
    asm.mov_imm64(RAX, func as u64);
    asm.call_r64(RAX);
    // helper may have reallocated the thread stack; reload regs base
    asm.mov_r64_mem(RBX, R13, CTX_REGS);
}

fn emit_helper_checked(asm: &mut Asm, func: usize, args: &[u64], err_label: &str) {
    emit_helper_call(asm, func, args);
    asm.test_r64_r64(RAX, RAX);
    asm.jcc_label(CC_S, err_label);
}

fn emit_helper_call_pin(asm: &mut Asm, func: usize, args: &[u64], mask: u8) {
    // mask bit0: RSI holds a pinned loop index; bit1: R11 holds a pinned int phi.
    if mask & 3 == 3 { asm.push(RSI); asm.push(R11); }
    else if mask & 1 != 0 { asm.push(RSI); asm.sub_rsp_imm(8); }
    else if mask & 2 != 0 { asm.push(R11); asm.sub_rsp_imm(8); }
    emit_helper_call(asm, func, args);
    if mask & 3 == 3 { asm.pop(R11); asm.pop(RSI); }
    else if mask & 1 != 0 { asm.add_rsp_imm(8); asm.pop(RSI); }
    else if mask & 2 != 0 { asm.add_rsp_imm(8); asm.pop(R11); }
}
fn emit_helper_checked_pin(asm: &mut Asm, func: usize, args: &[u64], err_label: &str, mask: u8) {
    emit_helper_call_pin(asm, func, args, mask);
    asm.test_r64_r64(RAX, RAX);
    asm.jcc_label(CC_S, err_label);
}

fn pin_mask_of(pin_rsi: bool, pins: &[(usize, u8)]) -> u8 {
    let mut m: u8 = if pin_rsi { 1 } else { 0 };
    for &(_, g) in pins {
        if g == RSI { m |= 1; }
        if g == R11 { m |= 2; }
    }
    m
}

/// Reload hoisted table array pointer/length fields in the JIT ctx after a
/// helper call that may run Lua code (metamethod, finalizer) and mutate tables.
fn emit_inv_arr_reload(asm: &mut Asm, list: &[(u32, u32, u32)]) {
    emit_inv_arr_reload_t(asm, list, R8, R9);
}
fn emit_inv_arr_reload_t(asm: &mut Asm, list: &[(u32, u32, u32)], t1: u8, t2: u8) {
    for &(slotoff, arr, len) in list {
        asm.mov_r64_mem(t1, R13, slotoff as i32);
        asm.mov_r64_mem(t2, t1, 32);
        asm.mov_mem_r64(R13, arr as i32, t2);
        asm.mov_r64_mem(t2, t1, 40);
        asm.mov_mem_r64(R13, len as i32, t2);
    }
}

/// Guard: jump to `slow` if `reg` holds a tagged (non-number) value.
fn emit_untagged_guard(asm: &mut Asm, reg: u8, slow: &str) {
    asm.mov_r64_r64(R8, reg);
    asm.and_r64_r64(R8, R14);
    asm.cmp_r64_r64(R8, R14);
    asm.jcc_label(CC_E, slow);
}

fn proto_const_num(proto: &Proto, field: usize) -> bool {
    if field & 0x100 == 0 { return false; }
    let idx = field & 0xff;
    match proto.constants.get(idx) {
        Some(&v) => !is_tagged(v),
        None => false,
    }
}

fn rk_const_pos_int(proto: &Proto, field: usize) -> Option<usize> {
    if field & 0x100 == 0 { return None; }
    let v = *proto.constants.get(field & 0xff)?;
    let x = as_number(v)?;
    if !x.is_finite() { return None; }
    let i = x as i64;
    if i >= 1 && (i as f64) == x && i <= 65535 { Some(i as usize) } else { None }
}

fn load_rk_maybe_guard(asm: &mut Asm, proto: &Proto, field: usize, dst: u8, slow: &str) {
    if field & 0x100 != 0 {
        let idx = field & 0xff;
        asm.mov_r64_mem(dst, R12, reg_disp(idx));
        if !proto_const_num(proto, field) {
            emit_untagged_guard(asm, dst, slow);
        }
    } else {
        load_reg(asm, dst, field & 0xff);
        emit_untagged_guard(asm, dst, slow);
    }
}

fn load_xmm_typed(asm: &mut Asm, proto: &Proto, tys: &[Ty], field: usize, xmm: u8, scratch: u8, slow: &str) {
    if field & 0x100 != 0 {
        let idx = field & 0xff;
        let isnum = proto.constants.get(idx).map(|&v| !is_tagged(v)).unwrap_or(false);
        if isnum {
            asm.movsd_xmm_mem(xmm, R12, reg_disp(idx));
        } else {
            asm.mov_r64_mem(scratch, R12, reg_disp(idx));
            emit_untagged_guard(asm, scratch, slow);
            asm.movq_xmm_r64(xmm, scratch);
        }
    } else {
        let r = field & 0xff;
        if tys.get(r).copied().map(ty_is_num).unwrap_or(false) {
            asm.movsd_xmm_mem(xmm, RBX, reg_disp(r));
        } else {
            load_reg(asm, scratch, r);
            emit_untagged_guard(asm, scratch, slow);
            asm.movq_xmm_r64(xmm, scratch);
        }
    }
}

fn load_xmm_num(asm: &mut Asm, proto: &Proto, field: usize, xmm: u8) {
    if field & 0x100 != 0 {
        let idx = field & 0xff;
        asm.movsd_xmm_mem(xmm, R12, reg_disp(idx));
    } else {
        let r = field & 0xff;
        asm.movsd_xmm_mem(xmm, RBX, reg_disp(r));
    }
    let _ = proto;
}

/// Canonicalize NaN in XMM0: result bits moved to RAX; jumps to `nan_label`
/// if unordered, raw bits to RAX in RAX otherwise. Clobbers XMM1.
fn emit_nan_check(asm: &mut Asm, nan_label: &str, done_label: &str) {
    asm.movq_r64_xmm(RAX, XMM0);
    asm.movq_xmm_r64(XMM1, RAX);
    asm.ucomisd(XMM1, XMM1);
    asm.jcc_label(CC_JP, nan_label);
    asm.jmp_label(done_label);
    asm.label(nan_label);
    asm.mov_imm64(RAX, NAN_NUM);
    asm.label(done_label);
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ty {
    Unknown,
    Num,
    Int,
    Table,
}

#[inline]
fn ty_is_num(t: Ty) -> bool {
    matches!(t, Ty::Num | Ty::Int)
}

fn ty_of_value(v: Value) -> Ty {
    if !is_tagged(v) {
        if let Some(x) = as_number(v) {
            if x.fract() == 0.0 && x.abs() <= 9.007_199_254_740_992e15 {
                return Ty::Int;
            }
        }
        Ty::Num
    } else if tag_of(v) == TAG_TABLE {
        Ty::Table
    } else {
        Ty::Unknown
    }
}

fn rk_const_exact_int(proto: &Proto, field: usize) -> bool {
    if field & 0x100 == 0 { return false; }
    match proto.constants.get(field & 0xff).copied() {
        Some(kv) => {
            if is_tagged(kv) { return false; }
            match as_number(kv) {
                Some(x) => x.fract() == 0.0 && x.abs() < 9_007_199_254_740_992.0,
                None => false,
            }
        }
        None => false,
    }
}

fn rk_const_zero(proto: &Proto, field: usize) -> bool {
    if field & 0x100 == 0 { return false; }
    match proto.constants.get(field & 0xff).copied() {
        Some(kv) => !is_tagged(kv) && f64::from_bits(kv) == 0.0,
        None => false,
    }
}

fn operand_is_int(proto: &Proto, tys: &[Ty], field: usize) -> bool {
    if field & 0x100 != 0 {
        operand_ty(proto, tys, field) == Ty::Int
    } else {
        tys.get(field & 0xff).copied() == Some(Ty::Int)
    }
}

fn field_const_bits2(proto: &Proto, field: usize) -> bool {
    if field & 0x100 == 0 { return false; }
    let Some(&kv) = proto.constants.get(field & 0xff) else { return false; };
    !is_tagged(kv) && kv == 0x4000_0000_0000_0000u64
}
fn operand_ty(proto: &Proto, tys: &[Ty], field: usize) -> Ty {
    if field & 0x100 != 0 {
        let idx = field & 0xff;
        match proto.constants.get(idx).copied() {
            Some(v) => ty_of_value(v),
            None => Ty::Unknown,
        }
    } else {
        tys.get(field & 0xff).copied().unwrap_or(Ty::Unknown)
    }
}

fn merge_into(states: &mut Vec<Option<Vec<Ty>>>, idx: usize, val: &[Ty]) -> bool {
    if idx >= states.len() {
        return false;
    }
    match &mut states[idx] {
        None => {
            states[idx] = Some(val.to_vec());
            true
        }
        Some(old) => {
            let mut ch = false;
            for i in 0..old.len() {
                if old[i] != val[i] {
                    if old[i] == Ty::Int && val[i] == Ty::Num {
                        old[i] = Ty::Num;
                        ch = true;
                    } else if old[i] == Ty::Num && val[i] == Ty::Int {
                        // Num is already the join of Num and Int; no change.
                    } else if old[i] != Ty::Unknown {
                        old[i] = Ty::Unknown;
                        ch = true;
                    }
                }
            }
            ch
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CallKind {
    Leaf(*mut Proto, Value),
    Sqrt(Value),
}

fn upval_call_kind(closure: *mut LuaClosure, idx: usize) -> Option<CallKind> {
    if closure.is_null() { return None; }
    unsafe {
        let uvp = *(&*closure).upvals.get(idx)?;
        if uvp.is_null() { return None; }
        let uv = *(*uvp).value_ptr;
        if tag_of(uv) != TAG_FUNCTION { return None; }
        let cp = payload(uv) as *mut u8;
        if cp.is_null() { return None; }
        let kind = (*(cp as *mut GcHeader)).kind;
        if kind == GcKind::Closure {
            let cl = cp as *mut LuaClosure;
            let lp = (&*cl).proto;
            if !lp.is_null() && inline_leaf_supported(&*lp) {
                return Some(CallKind::Leaf(lp, uv));
            }
        } else if kind == GcKind::CClosure {
            let cc = cp as *mut CClosure;
            if (*cc).f == crate::stdlib::math_sqrt {
                return Some(CallKind::Sqrt(uv));
            }
        }
        None
    }
}

fn predict_call_kinds(proto: &Proto, closure: *mut LuaClosure) -> Vec<Option<CallKind>> {
    let code = &proto.code;
    let n = code.len();
    let ms = proto.max_stack.max(1);
    if closure.is_null() { return vec![None; n]; }
    let succs = cfg_successors(proto);
    let mut states: Vec<Option<Vec<Option<CallKind>>>> = vec![None; n + 1];
    let entry = vec![None; ms];
    states[0] = Some(entry);
    let mut changed = true;
    let mut iters = 0usize;
    while changed && iters < 10000 {
        changed = false;
        iters += 1;
        for pc in 0..n {
            let cur = match states[pc].clone() { Some(v) => v, None => continue };
            let ins = code[pc];
            let op = opcode::opcode(ins);
            let a = opcode::a(ins);
            let b = opcode::b(ins);
            let c = opcode::c(ins);
            let mut next = cur.clone();
            match op {
                Op::Move => {
                    let v = if b & 0x100 == 0 { cur.get(b & 0xff).copied().flatten() } else { None };
                    if a < ms { next[a] = v; }
                }
                Op::GetUpVal => {
                    let v = upval_call_kind(closure, b as usize);
                    if a < ms { next[a] = v; }
                }
                Op::Closure => {
                    let pidx = ((c as usize) << 9) | ((b as usize) & 0x1ff);
                    let v = proto.protos.get(pidx).and_then(|&pp| {
                        if pp.is_null() { return None; }
                        let lp = pp;
                        if inline_leaf_supported(unsafe { &*lp }) {
                            Some(CallKind::Leaf(lp, 0))
                        } else { None }
                    });
                    if a < ms { next[a] = v; }
                }
                Op::Call => {
                    if c == 0 {
                        for i in a..ms { next[i] = None; }
                    } else {
                        for i in 0..c.saturating_sub(1) {
                            if a + i < ms { next[a + i] = None; }
                        }
                    }
                }
                Op::LoadNil => {
                    for i in 0..=b {
                        if a + i < ms { next[a + i] = None; }
                    }
                }
                Op::ForPrep => {
                    for i in 1..=4 {
                        if a + i < ms { next[a + i] = None; }
                    }
                }
                Op::ForLoop => {
                    if a + 3 < ms { next[a + 3] = None; }
                    if a + 4 < ms { next[a + 4] = None; }
                }
                Op::SetTableRK | Op::SetTable | Op::SetUpVal | Op::SetGlobal
                | Op::Test | Op::Eq | Op::Lt | Op::Le | Op::Jmp
                | Op::Return | Op::TailCall => {}
                _ => {
                    if a < ms { next[a] = None; }
                }
            }
            for &s in succs.get(pc).map(|v| v.as_slice()).unwrap_or(&[]) {
                let s = s.min(n);
                match &mut states[s] {
                    None => {
                        states[s] = Some(next.clone());
                        changed = true;
                    }
                    Some(old) => {
                        for i in 0..ms {
                            let nv = next.get(i).copied().flatten();
                            let ov = old.get(i).copied().flatten();
                            if ov != nv && ov.is_some() {
                                old[i] = None;
                                changed = true;
                            }
                        }
                    }
                }
            }
        }
    }
    let mut out = vec![None; n];
    for pc in 0..n {
        let ins = code[pc];
        if opcode::opcode(ins) != Op::Call { continue; }
        let a = opcode::a(ins);
        let b = opcode::b(ins);
        let c = opcode::c(ins);
        if c != 2 || b < 2 { continue; }
        let st = match states.get(pc).and_then(|s| s.as_ref()) {
            Some(v) => v,
            None => continue,
        };
        match st.get(a).copied().flatten() {
            Some(CallKind::Leaf(lp, fv)) => {
                let leaf = unsafe { &*lp };
                if (b as usize) == leaf.param_count + 1 && inline_leaf_supported(leaf) {
                    out[pc] = Some(CallKind::Leaf(lp, fv));
                }
            }
            Some(CallKind::Sqrt(fv)) => {
                if b == 2 { out[pc] = Some(CallKind::Sqrt(fv)); }
            }
            _ => {}
        }
    }
    out
}

/// Forward abstract type propagation. Sound under entry parameter guards.
fn analyze_types(proto: &Proto, entry: &[Ty], spec_num: bool, call_num: &[bool], opt_num_get: &[bool]) -> Vec<Vec<Ty>> {
    let code = &proto.code;
    let n = code.len();
    let ms = proto.max_stack.max(1);
    let mut entry_v = vec![Ty::Unknown; ms];
    for (i, &t) in entry.iter().enumerate() {
        if i < ms { entry_v[i] = t; }
    }
    let mut states: Vec<Option<Vec<Ty>>> = vec![None; n + 1];
    states[0] = Some(entry_v);
    let mut changed = true;
    let mut guard_iters = 0usize;
    while changed && guard_iters < 10000 {
        changed = false;
        guard_iters += 1;
        for pc in 0..n {
            let cur = match states[pc].clone() {
                Some(v) => v,
                None => continue,
            };
            let ins = code[pc];
            let op = opcode::opcode(ins);
            let a = opcode::a(ins);
            let b = opcode::b(ins);
            let c = opcode::c(ins);
            let mut next = cur.clone();
            let mut succ: Vec<usize> = Vec::new();
            let mut next2: Option<Vec<Ty>> = None;
            match op {
                Op::Move => {
                    let t = cur.get(b & 0xff).copied().unwrap_or(Ty::Unknown);
                    if a < ms { next[a] = t; }
                    succ.push(pc + 1);
                }
                Op::LoadK => {
                    let kidx = (ins >> 14) & 0x3ffff;
                    let t = proto.constants.get(kidx as usize).copied()
                        .map(ty_of_value).unwrap_or(Ty::Unknown);
                    if a < ms { next[a] = t; }
                    succ.push(pc + 1);
                }
                Op::LoadBool => {
                    if a < ms { next[a] = Ty::Unknown; }
                    succ.push(if c != 0 { pc + 2 } else { pc + 1 });
                }
                Op::LoadNil => {
                    for i in 0..=b {
                        if a + i < ms { next[a + i] = Ty::Unknown; }
                    }
                    succ.push(pc + 1);
                }
                Op::GetTableRK => {
                    if a < ms {
                        next[a] = if opt_num_get.get(pc).copied().unwrap_or(false) { Ty::Num } else { Ty::Unknown };
                    }
                    succ.push(pc + 1);
                }
                Op::GetUpVal | Op::GetGlobal | Op::GetTable | Op::GetTableUp
                | Op::Not | Op::Len | Op::Concat => {
                    if a < ms { next[a] = Ty::Unknown; }
                    succ.push(pc + 1);
                }
                Op::NewTable => {
                    if a < ms { next[a] = Ty::Table; }
                    succ.push(pc + 1);
                }
                Op::Closure => {
                    if a < ms { next[a] = Ty::Unknown; }
                    let pidx = ((c as usize) << 9) | (b & 0x1ff);
                    let nup = proto.protos.get(pidx).map(|&p| unsafe { (*p).upvals_info.len() }).unwrap_or(0);
                    succ.push(pc + 1 + nup);
                }
                Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod | Op::Pow => {
                    let bt = operand_ty(proto, &cur, b);
                    let ct = operand_ty(proto, &cur, c);
                    let bc_ok = |f: usize| {
                        (f & 0x100 == 0) || proto_const_num(proto, f)
                    };
                    let rt = if ty_is_num(bt) && ty_is_num(ct) {
                        if matches!(op, Op::Add | Op::Sub | Op::Mul) && bt == Ty::Int && ct == Ty::Int {
                            Ty::Int
                        } else {
                            Ty::Num
                        }
                    } else if spec_num
                        && matches!(op, Op::Add | Op::Sub | Op::Mul | Op::Div)
                        && bc_ok(b) && bc_ok(c)
                    {
                        // The caching arithmetic path deopts unless the helper
                        // produces a numeric result, so the value after this
                        // instruction is guaranteed numeric.
                        Ty::Num
                    } else {
                        Ty::Unknown
                    };
                    if a < ms { next[a] = rt; }
                    succ.push(pc + 1);
                }
                Op::Unm => {
                    let bt = operand_ty(proto, &cur, b);
                    if a < ms {
                        next[a] = if bt == Ty::Int { Ty::Int } else if ty_is_num(bt) { Ty::Num } else { Ty::Unknown };
                    }
                    succ.push(pc + 1);
                }
                Op::Call => {
                    if c == 0 {
                        for i in a..ms { next[i] = Ty::Unknown; }
                    } else {
                        for i in 0..c.saturating_sub(1) {
                            if a + i < ms { next[a + i] = Ty::Unknown; }
                        }
                        if c == 2 && call_num.get(pc).copied().unwrap_or(false) && a < ms {
                            next[a] = Ty::Num;
                        }
                    }
                    succ.push(pc + 1);
                }
                Op::TailCall | Op::Return => {}
                Op::Jmp => {
                    let tgt = (pc as i32 + 1 + opcode::sbx(ins)).max(0) as usize;
                    succ.push(tgt);
                }
                Op::Eq | Op::Lt | Op::Le | Op::Test => {
                    succ.push(pc + 1);
                    succ.push(pc + 2);
                }
                Op::TestSet => {
                    if a < ms { next[a] = Ty::Unknown; }
                    succ.push(pc + 1);
                    succ.push(pc + 2);
                }
                Op::ForPrep => {
                    let mut body = next.clone();
                    let init_int = cur.get(a).copied() == Some(Ty::Int);
                    let step_int = cur.get(a + 2).copied() == Some(Ty::Int);
                    let idx_ty = if init_int && step_int { Ty::Int } else { Ty::Num };
                    if a + 1 < ms { body[a + 1] = Ty::Num; }
                    if a + 2 < ms { body[a + 2] = if step_int { Ty::Int } else { Ty::Num }; }
                    if a + 3 < ms { body[a + 3] = idx_ty; }
                    if a + 4 < ms { body[a + 4] = idx_ty; }
                    let mut exit = cur.clone();
                    for idx in [a + 3, a + 4] {
                        if idx < ms { exit[idx] = Ty::Unknown; }
                    }
                    next2 = Some(exit);
                    next = body;
                    succ.push(pc + 1);
                    let skip = (pc + b).min(n);
                    succ.push(skip);
                }
                Op::ForLoop | Op::ForLoopStep1 => {
                    let mut cont = next.clone();
                    let idx_int = op == Op::ForLoopStep1
                        || (cur.get(a + 2).copied() == Some(Ty::Int) && cur.get(a + 3).copied() == Some(Ty::Int));
                    let idx_ty = if idx_int { Ty::Int } else { Ty::Num };
                    for idx in [a + 3, a + 4] {
                        if idx < ms { cont[idx] = idx_ty; }
                    }
                    let mut exit = cur.clone();
                    for idx in [a + 3, a + 4] {
                        if idx < ms { exit[idx] = Ty::Unknown; }
                    }
                    next2 = Some(exit);
                    next = cont;
                    succ.push(pc + 1);
                    succ.push(pc + 2);
                }
                Op::TForLoop => {
                    if a + 1 < ms { next[a + 1] = Ty::Unknown; }
                    succ.push(pc + 1);
                    succ.push(pc + 2);
                }
                Op::Vararg => {
                    if b == 0 {
                        for i in a..ms { next[i] = Ty::Unknown; }
                    } else {
                        for i in 0..b {
                            if a + i < ms { next[a + i] = Ty::Unknown; }
                        }
                    }
                    succ.push(pc + 1);
                }
                Op::Spread => {
                    for i in a..ms { next[i] = Ty::Unknown; }
                    succ.push(pc + 1);
                }
                _ => {
                    if a < ms { next[a] = Ty::Unknown; }
                    succ.push(pc + 1);
                }
            }
            if let Some(&s0) = succ.first() {
                if merge_into(&mut states, s0, &next) { changed = true; }
            }
            if succ.len() > 1 {
                let st1 = next2.as_ref().unwrap_or(&next);
                if merge_into(&mut states, succ[1], st1) { changed = true; }
            }
        }
    }
    let unk = vec![Ty::Unknown; ms];
    (0..n).map(|pc| states[pc].clone().unwrap_or_else(|| unk.clone())).collect()
}

const QNAN_MASK: u64 = 0x7ff8_0000_0000_0000;
const PTR_MASK: u64 = 0x0000_ffff_ffff_ffff;

const CACHE_XMM: [u8; 12] = [4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
const INV_CONST_FLAG: usize = 0x10000;
const INV_CTX_FLAG: usize = 0x20000;

fn reload_inv_one(asm: &mut Asm, r: usize, x: u8) {
    if r & INV_CTX_FLAG != 0 {
        asm.movsd_xmm_mem(x, R13, (r & 0xffff) as i32);
    } else if r & INV_CONST_FLAG != 0 {
        asm.movsd_xmm_mem(x, R12, reg_disp(r & 0xffff));
    } else {
        asm.movsd_xmm_mem(x, RBX, reg_disp(r));
    }
}

#[derive(Clone, Copy)]
struct CacheEntry {
    slot: usize,
    dirty: bool,
}

#[derive(Clone, Copy)]
struct PendingField {
    site: usize,
}

struct XmmCache {
    regs: Vec<Option<CacheEntry>>,
    // Optimistic numeric string-field result whose slot is allocated but not
    // yet loaded from `[R9 + disp32]`; the displacement patch is deferred to
    // the first arithmetic consumer.
    pending: Vec<Option<PendingField>>,
    // Deferred array-element load `[base + idx*8]` for inv-pin numeric Gets.
    pending_arr: Vec<Option<(u8, u8)>>,
    flush_ctr: usize,
    // Loop-carried phi slots stay reserved across mid-loop cache flushes so
    // alloc_slot can never alias another value onto a phi's XMM register.
    pinned: Vec<(usize, usize)>,
    // Loop-invariant numeric stack registers pinned in scratch XMM registers
    // (XMM0..XMM3) at loop entry.
    inv_xmm: Vec<(usize, u8)>,
}

impl XmmCache {
    fn new(max_stack: usize) -> XmmCache {
        let n = max_stack.max(1);
        XmmCache { regs: vec![None; n], pending: vec![None; n], pending_arr: vec![None; n], flush_ctr: 0, pinned: Vec::new(), inv_xmm: Vec::new() }
    }
    fn has_pending(&self) -> bool {
        self.pending.iter().any(|p| p.is_some())
    }
    fn has_pending_arr(&self) -> bool {
        self.pending_arr.iter().any(|p| p.is_some())
    }
    fn inv_reg(&self, r: usize) -> Option<u8> {
        self.inv_xmm.iter().find(|&&(rr, _)| rr == r).map(|&(_, x)| x)
    }
    fn inv_reg_for_xmm(&self, xmm: u8) -> Option<usize> {
        self.inv_xmm.iter().find(|&&(_, xx)| xx == xmm).map(|&(r, _)| r)
    }
    fn has_any(&self) -> bool {
        self.regs.iter().any(|e| e.is_some())
    }
    fn slot_used(&self, slot: usize) -> bool {
        self.regs.iter().any(|e| matches!(e, Some(c) if c.slot == slot))
            || self.inv_xmm.iter().any(|&(_, x)| x == CACHE_XMM[slot])
    }
    fn alloc_slot(&self) -> Option<usize> {
        for s in 0..CACHE_XMM.len() {
            if !self.slot_used(s) { return Some(s); }
        }
        None
    }
    fn free_count(&self) -> usize {
        (0..CACHE_XMM.len()).filter(|&s| !self.slot_used(s)).count()
    }
    fn clear(&mut self) {
        for e in self.regs.iter_mut() { *e = None; }
        for p in self.pending.iter_mut() { *p = None; }
        for p in self.pending_arr.iter_mut() { *p = None; }
    }
    fn retain_live(&mut self, live: &[u64]) {
        for r in 0..self.regs.len() {
            if self.regs[r].is_some() {
                let w = r / 64;
                let bit = (live.get(w).copied().unwrap_or(0) >> (r % 64)) & 1;
                if bit == 0 { self.regs[r] = None; if r < self.pending_arr.len() { self.pending_arr[r] = None; } }
            }
        }
    }
}

fn flush_cache_all(asm: &mut Asm, cache: &mut XmmCache) {
    if cache.has_pending_arr() { materialize_pending_arr(asm, cache); }
    let mut slots: Vec<(usize, bool, Vec<usize>)> = Vec::new();
    for r in 0..cache.regs.len() {
        if let Some(e) = cache.regs[r] {
            if let Some(x) = slots.iter_mut().find(|x| x.0 == e.slot) {
                x.1 = x.1 || e.dirty;
                x.2.push(r);
            } else {
                slots.push((e.slot, e.dirty, vec![r]));
            }
        }
    }
    for (slot, dirty, regs) in slots {
        let x = CACHE_XMM[slot];
        if dirty { cache.flush_ctr += 1; }
        for r in regs {
            asm.movsd_mem_xmm(RBX, reg_disp(r), x);
        }
    }
    cache.clear();
    // Keep pinned loop phi slots mapped and clean: their values were just
    // stored to the stack above, and the XMM registers still hold them.
    let pinned = cache.pinned.clone();
    for (r, sl) in pinned {
        if r < cache.regs.len() {
            cache.regs[r] = Some(CacheEntry { slot: sl, dirty: false });
        }
    }
}

fn cache_snapshot(cache: &XmmCache) -> Vec<(usize, bool, Vec<usize>)> {
    let mut slots: Vec<(usize, bool, Vec<usize>)> = Vec::new();
    for r in 0..cache.regs.len() {
        if let Some(e) = cache.regs[r] {
            if let Some(x) = slots.iter_mut().find(|x| x.0 == e.slot) {
                x.1 = x.1 || e.dirty;
                x.2.push(r);
            } else {
                slots.push((e.slot, e.dirty, vec![r]));
            }
        }
    }
    slots
}

fn emit_cache_flush_snapshot(asm: &mut Asm, snap: &[(usize, bool, Vec<usize>)], tag: &str) {
    for (i, (slot, dirty, regs)) in snap.iter().enumerate() {
        let x = CACHE_XMM[*slot];
        let _ = (i, tag);
        let _ = dirty;
        for &r in regs {
            asm.movsd_mem_xmm(RBX, reg_disp(r), x);
        }
    }
}

fn emit_cache_reload_snapshot(asm: &mut Asm, snap: &[(usize, bool, Vec<usize>)]) {
    for (slot, _dirty, regs) in snap.iter() {
        if let Some(&r) = regs.first() {
            asm.movsd_xmm_mem(CACHE_XMM[*slot], RBX, reg_disp(r));
        }
    }
}

/// Load an RK operand for a SetTableRK fast path, sourcing cached numeric
/// values directly from their XMM slot (canonicalizing dirty NaN results).
fn emit_load_rk_store(asm: &mut Asm, regs: &[Option<CacheEntry>], field: usize, dst: u8, tag: &str) {
    if field & 0x100 != 0 {
        let idx = field & 0xff;
        asm.mov_r64_mem(dst, R12, reg_disp(idx));
    } else {
        let r = field & 0xff;
        if let Some(Some(e)) = regs.get(r).copied() {
            let x = CACHE_XMM[e.slot];
            let _ = tag;
            let _ = e.dirty;
            asm.movq_r64_xmm(dst, x);
        } else {
            load_reg(asm, dst, r);
        }
    }
}

fn emit_set_value_load(asm: &mut Asm, regs: &[Option<CacheEntry>], c: usize, fused: Option<u64>, dst: u8, tag: &str) {
    if let Some(v) = fused {
        asm.mov_imm64(dst, v);
    } else {
        emit_load_rk_store(asm, regs, c, dst, tag);
    }
}

fn emit_set_value_materialize(asm: &mut Asm, c: usize, fused: Option<u64>) {
    if let Some(v) = fused {
        asm.mov_imm64(RAX, v);
        store_reg(asm, c & 0xff, RAX);
    }
}

/// Store an RK value into the table's dense zero-key slot (assuming the slot
/// is currently present/non-NIL). Handles NIL deletion and shape flags.
fn emit_zero_slot_store(asm: &mut Asm, regs: &[Option<CacheEntry>], c: usize, treg: u8, val_known_num: bool, done: &str, tag: &str) {
    emit_load_rk_store(asm, regs, c, RDX, tag);
    if !val_known_num {
        asm.movq_xmm_r64(XMM0, RDX);
        asm.ucomisd(XMM0, XMM0);
        let noflag = format!("{}_nf", tag);
        asm.jcc_label(CC_NP, &noflag);
        asm.mov_r64_r64(RAX, RDX);
        asm.shr_r64_imm(RAX, 48);
        asm.cmp_imm(RAX, 0x7ff9);
        let nil_l = format!("{}_nil", tag);
        asm.jcc_label(CC_E, &nil_l);
        asm.mov_r64_mem(RCX, treg, 0);
        asm.mov_imm64(RAX, 0x8000_0000_0000_0000u64);
        asm.or_r64_r64(RCX, RAX);
        asm.mov_mem_r64(treg, 0, RCX);
        asm.pad_bytes(14);
        asm.label(&noflag);
        asm.mov_mem_disp32_r64(treg, 56, RDX);
        asm.jmp_label(done);
        asm.label(&nil_l);
        asm.mov_imm64(RDX, NIL);
        asm.mov_mem_disp32_r64(treg, 56, RDX);
        asm.jmp_label(done);
    } else {
        asm.mov_mem_disp32_r64(treg, 56, RDX);
        asm.jmp_label(done);
    }
}

/// Flush only the listed registers (used by fixed-count Return when no
/// nested closure can capture locals); leaves cache untouched otherwise.
fn flush_cache_regs(asm: &mut Asm, cache: &mut XmmCache, want_regs: &[usize]) {
    let mut slots: Vec<(usize, bool, Vec<usize>)> = Vec::new();
    for &r in want_regs {
        if let Some(Some(e)) = cache.regs.get(r).copied() {
            if let Some(x) = slots.iter_mut().find(|x| x.0 == e.slot) {
                x.1 = x.1 || e.dirty;
                x.2.push(r);
            } else {
                slots.push((e.slot, e.dirty, vec![r]));
            }
        }
    }
    for (slot, dirty, regs) in slots {
        let x = CACHE_XMM[slot];
        if dirty { cache.flush_ctr += 1; }
        for r in regs {
            asm.movsd_mem_xmm(RBX, reg_disp(r), x);
        }
    }
}

fn cache_source_to_xmm(asm: &mut Asm, proto: &Proto, cache: &XmmCache, field: usize, dst_xmm: u8) {
    if field & 0x100 != 0 {
        let idx = field & 0xff;
        if let Some(inv) = cache.inv_reg(INV_CONST_FLAG | idx) {
            if inv != dst_xmm { asm.movsd_xmm_xmm(dst_xmm, inv); }
        } else {
            asm.movsd_xmm_mem(dst_xmm, R12, reg_disp(idx));
        }
    } else {
        let r = field & 0xff;
        if let Some(Some(e)) = cache.regs.get(r).copied() {
            asm.movsd_xmm_xmm(dst_xmm, CACHE_XMM[e.slot]);
        } else if let Some(inv) = cache.inv_reg(r) {
            if inv != dst_xmm {
                asm.movsd_xmm_xmm(dst_xmm, inv);
            }
        } else {
            asm.movsd_xmm_mem(dst_xmm, RBX, reg_disp(r));
        }
    }
    let _ = proto;
}

fn cache_apply_second(asm: &mut Asm, cache: &XmmCache, field: usize, dst_xmm: u8, kind: Op) {
    let opcode = match kind {
        Op::Add => 0,
        Op::Sub => 1,
        Op::Mul => 2,
        _ => 3,
    };
    if field & 0x100 != 0 {
        if let Some(src) = cache.inv_reg(INV_CONST_FLAG | (field & 0xff)) {
            match opcode {
                0 => asm.addsd(dst_xmm, src),
                1 => asm.subsd(dst_xmm, src),
                2 => asm.mulsd(dst_xmm, src),
                _ => asm.divsd(dst_xmm, src),
            }
        } else {
            let disp = reg_disp(field & 0xff);
            match opcode {
                0 => asm.addsd_mem(dst_xmm, R12, disp),
                1 => asm.subsd_mem(dst_xmm, R12, disp),
                2 => asm.mulsd_mem(dst_xmm, R12, disp),
                _ => asm.divsd_mem(dst_xmm, R12, disp),
            }
        }
    } else {
        let r = field & 0xff;
        if let Some(Some(e)) = cache.regs.get(r).copied() {
            let src = CACHE_XMM[e.slot];
            match opcode {
                0 => asm.addsd(dst_xmm, src),
                1 => asm.subsd(dst_xmm, src),
                2 => asm.mulsd(dst_xmm, src),
                _ => asm.divsd(dst_xmm, src),
            }
        } else if let Some(src) = cache.inv_reg(r) {
            match opcode {
                0 => asm.addsd(dst_xmm, src),
                1 => asm.subsd(dst_xmm, src),
                2 => asm.mulsd(dst_xmm, src),
                _ => asm.divsd(dst_xmm, src),
            }
        } else {
            let disp = reg_disp(r);
            match opcode {
                0 => asm.addsd_mem(dst_xmm, RBX, disp),
                1 => asm.subsd_mem(dst_xmm, RBX, disp),
                2 => asm.mulsd_mem(dst_xmm, RBX, disp),
                _ => asm.divsd_mem(dst_xmm, RBX, disp),
            }
        }
    }
}

fn cache_apply_second_mod(asm: &mut Asm, cache: &XmmCache, field: usize, temp_xmm: u8, kind: Op) {
    // kind is Div for dividing temp by second, Mul for multiplying temp by second
    if field & 0x100 != 0 {
        if let Some(src) = cache.inv_reg(INV_CONST_FLAG | (field & 0xff)) {
            if kind == Op::Div { asm.divsd(temp_xmm, src); } else { asm.mulsd(temp_xmm, src); }
        } else {
            let disp = reg_disp(field & 0xff);
            if kind == Op::Div { asm.divsd_mem(temp_xmm, R12, disp); } else { asm.mulsd_mem(temp_xmm, R12, disp); }
        }
    } else {
        let r = field & 0xff;
        if let Some(Some(e)) = cache.regs.get(r).copied() {
            let src = CACHE_XMM[e.slot];
            if kind == Op::Div { asm.divsd(temp_xmm, src); } else { asm.mulsd(temp_xmm, src); }
        } else if let Some(src) = cache.inv_reg(r) {
            if kind == Op::Div { asm.divsd(temp_xmm, src); } else { asm.mulsd(temp_xmm, src); }
        } else {
            let disp = reg_disp(r);
            if kind == Op::Div { asm.divsd_mem(temp_xmm, RBX, disp); } else { asm.mulsd_mem(temp_xmm, RBX, disp); }
        }
    }
}

fn cfg_successors(proto: &Proto) -> Vec<Vec<usize>> {
    let code = &proto.code;
    let n = code.len();
    let mut succ: Vec<Vec<usize>> = vec![Vec::new(); n + 1];
    for pc in 0..n {
        let ins = code[pc];
        let op = opcode::opcode(ins);
        let b = opcode::b(ins);
        let c = opcode::c(ins);
        let mut out: Vec<usize> = Vec::new();
        match op {
            Op::TailCall | Op::Return => {}
            Op::Jmp => {
                let t = (pc as i32 + 1 + opcode::sbx(ins)).max(0) as usize;
                out.push(t.min(n));
            }
            Op::LoadBool => {
                if c != 0 { out.push(pc + 2); } else { out.push(pc + 1); }
            }
            Op::Eq | Op::Lt | Op::Le | Op::Test => {
                out.push((pc + 1).min(n));
                out.push((pc + 2).min(n));
            }
            Op::ForPrep => {
                out.push((pc + 1).min(n));
                out.push((pc + b).min(n));
            }
            Op::ForLoop | Op::ForLoopStep1 => {
                out.push((pc + 1).min(n));
                out.push((pc + 2).min(n));
            }
            Op::TForLoop => {
                out.push((pc + 1).min(n));
                out.push((pc + 2).min(n));
            }
            Op::Closure => {
                let pidx = ((c as usize) << 9) | (b & 0x1ff);
                let nup = proto.protos.get(pidx).map(|&pp| unsafe { (*pp).upvals_info.len() }).unwrap_or(0);
                out.push((pc + 1 + nup).min(n));
            }
            _ => {
                out.push((pc + 1).min(n));
            }
        }
        succ[pc] = out;
    }
    succ
}

fn compute_liveness(proto: &Proto) -> Vec<Vec<u64>> {
    let code = &proto.code;
    let n = code.len();
    let ms = proto.max_stack.max(1);
    let nw = (ms + 63) / 64;
    let word = |r: usize| (r / 64, 1u64 << (r % 64));
    let succ = cfg_successors(proto);
    let mut live_in: Vec<Vec<u64>> = vec![vec![0; nw]; n + 1];
    let mut use_s: Vec<Vec<u64>> = vec![vec![0; nw]; n + 1];
    let mut def_s: Vec<Vec<u64>> = vec![vec![0; nw]; n + 1];
    let mut set = |v: &mut Vec<u64>, r: usize| {
        if r < ms { let (w, b) = word(r); v[w] |= b; }
    };
    let mut set_range = |v: &mut Vec<u64>, r0: usize, r1: usize| {
        for r in r0..r1.min(ms) { let (w, b) = word(r); v[w] |= b; }
    };
    let mut set_all = |v: &mut Vec<u64>| {
        for w in 0..nw {
            let rem = ms - w * 64;
            v[w] |= if rem >= 64 { u64::MAX } else { (1u64 << rem) - 1 };
        }
    };
    for pc in 0..n {
        let ins = code[pc];
        let op = opcode::opcode(ins);
        let a = opcode::a(ins);
        let b = opcode::b(ins);
        let c = opcode::c(ins);
        let mut u = vec![0u64; nw];
        let mut d = vec![0u64; nw];
        let rk_use = |u: &mut Vec<u64>, f: usize| {
            if f & 0x100 == 0 { let r = f & 0xff; if r < ms { let (w, bit) = word(r); u[w] |= bit; } }
        };
        match op {
            Op::Move => {
                if b & 0x100 == 0 && (b & 0xff) == a {
                    // self-move is a no-op (also used by compiler lvalue erasure)
                } else {
                    rk_use(&mut u, b);
                    set(&mut d, a);
                }
            }
            Op::LoadK | Op::LoadBool => { set(&mut d, a); }
            Op::LoadNil => { set_range(&mut d, a, a + b + 1); }
            Op::GetUpVal | Op::GetGlobal | Op::NewTable | Op::Closure => { set(&mut d, a); }
            Op::SetUpVal | Op::SetGlobal => { set(&mut u, a); }
            Op::GetTable | Op::GetTableRK => {
                set(&mut u, b & 0xff);
                rk_use(&mut u, c);
                set(&mut d, a);
            }
            Op::SetTableRK => {
                set(&mut u, a);
                rk_use(&mut u, b);
                rk_use(&mut u, c);
            }
            Op::SetTable => {
                set(&mut u, a);
                rk_use(&mut u, b);
                set(&mut u, c & 0xff);
            }
            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod | Op::Pow => {
                rk_use(&mut u, b);
                rk_use(&mut u, c);
                set(&mut d, a);
            }
            Op::Unm => {
                rk_use(&mut u, b);
                set(&mut d, a);
            }
            Op::Not | Op::Len => {
                set(&mut u, b & 0xff);
                set(&mut d, a);
            }
            Op::Concat => {
                set_range(&mut u, b & 0xff, (c & 0xff) + 1);
                set(&mut d, a);
            }
            Op::Eq | Op::Lt | Op::Le => {
                rk_use(&mut u, b);
                rk_use(&mut u, c);
            }
            Op::Test => { set(&mut u, a); }
            Op::Jmp => {}
            Op::ForPrep => {
                set_range(&mut u, a, a + 3);
                set_range(&mut d, a + 1, a + 5);
            }
            Op::ForLoop | Op::ForLoopStep1 => {
                set_range(&mut u, a + 1, a + 4);
                set_range(&mut d, a + 3, a + 5);
            }
            Op::Call => {
                if b == 0 || c == 0 {
                    set_all(&mut u);
                    set_all(&mut d);
                } else {
                    set_range(&mut u, a, a + b);
                    set_range(&mut d, a, a + c.saturating_sub(1));
                }
            }
            Op::TailCall => {
                if b == 0 { set_all(&mut u); } else { set_range(&mut u, a, a + b); }
            }
            Op::Return => {
                if b == 0 { set_all(&mut u); } else { set_range(&mut u, a, a + b.saturating_sub(1)); }
            }
            Op::Vararg => {
                if b == 0 { set_all(&mut d); } else { set_range(&mut d, a, a + b); }
            }
            _ => {
                set_all(&mut u);
                set(&mut d, a);
            }
        }
        use_s[pc] = u;
        def_s[pc] = d;
    }
    let mut changed = true;
    let mut iters = 0;
    while changed && iters < 10000 {
        changed = false;
        iters += 1;
        for pc in (0..n).rev() {
            let mut out = vec![0u64; nw];
            for &s in &succ[pc] {
                if s <= n {
                    for w in 0..nw { out[w] |= live_in[s][w]; }
                }
            }
            let mut lin = use_s[pc].clone();
            for w in 0..nw {
                lin[w] |= out[w] & !def_s[pc][w];
            }
            if lin != live_in[pc] {
                live_in[pc] = lin;
                changed = true;
            }
        }
    }
    live_in
}

fn live_has(live: &[u64], r: usize) -> bool {
    (live.get(r / 64).copied().unwrap_or(0) >> (r % 64)) & 1 != 0
}

fn ins_writes_reg(code: &[u32], p: usize, r: usize) -> bool {
    let ins = code[p];
    let op = opcode::opcode(ins);
    let a = opcode::a(ins) as usize;
    let b = opcode::b(ins);
    let c = opcode::c(ins);
    match op {
        Op::Move | Op::LoadK | Op::LoadBool | Op::GetUpVal | Op::GetGlobal
        | Op::NewTable | Op::Closure | Op::GetTable | Op::GetTableRK
        | Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod | Op::Pow
        | Op::Unm | Op::Not | Op::Len | Op::Concat => a == r,
        Op::LoadNil => r >= a && r <= a + b,
        Op::Call => if c == 0 { true } else { r >= a && r < a + c.saturating_sub(1) },
        Op::Vararg => if b == 0 { true } else { r >= a && r < a + b },
        Op::ForPrep => r >= a + 1 && r <= a + 4,
        Op::ForLoop | Op::ForLoopStep1 => r >= a && r <= a + 4,
        Op::SetUpVal | Op::SetGlobal | Op::SetTable | Op::SetTableRK
        | Op::Test | Op::Jmp | Op::Eq | Op::Lt | Op::Le | Op::Return | Op::TailCall
        => false,
        Op::Spread => false,
        Op::TForLoop => r >= a && r <= a + 3,
        _ => a == r,
    }
}

/// If pc is followed (with no branch entering pc+1) by `Move dst, src`,
/// and src dies after that Move, return dst so producer can store there directly.
/// Conservative forward scan: returns true if register `reg` might be read
/// in the XMM cache before the next forced cache flush.  If false, storing
/// the producer's result directly to its stack slot is safe (and avoids a
/// redundant XMM move+spill pair).
fn result_used_in_cache_before_flush(proto: &Proto, pc: usize, reg: usize, branch_targets: &std::collections::HashSet<usize>) -> bool {
    let code = &proto.code;
    for p in (pc + 1)..code.len() {
        if branch_targets.contains(&p) { return false; }
        let ins = code[p];
        let op = opcode::opcode(ins);
        let a = opcode::a(ins) as usize;
        let b = opcode::b(ins);
        let c = opcode::c(ins);
        let pure = matches!(op,
            Op::Move | Op::LoadK | Op::LoadBool | Op::LoadNil | Op::Add | Op::Sub
            | Op::Mul | Op::Div | Op::Mod | Op::Unm | Op::GetTableRK | Op::SetTableRK
            | Op::GetUpVal | Op::Call);
        if !pure {
            // Cache is flushed before this instruction (unless Return, which
            // is handled conservatively as a use).
            if matches!(op, Op::Return | Op::TailCall) {
                let reads_ret = match op {
                    Op::Return | Op::TailCall => {
                        let n = if op == Op::Return { b as usize } else { 2 };
                        reg >= a && reg < a + n
                    }
                    _ => false,
                };
                if reads_ret { return true; }
            }
            return false;
        }
        let rk_uses = |f: usize| (f & 0x100 == 0) && (f & 0xff) == reg;
        let reads = match op {
            Op::Move => (b & 0xff) == reg,
            Op::LoadK | Op::LoadBool | Op::LoadNil | Op::GetUpVal => false,
            Op::Unm => rk_uses(b),
            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod => rk_uses(b) || rk_uses(c),
            Op::GetTableRK => (b & 0xff) == reg || rk_uses(c),
            Op::SetTableRK => a == reg || rk_uses(b) || rk_uses(c),
            Op::Call => {
                if b == 0 { reg >= a } else { reg >= a && reg < a + (b as usize) - 1 }
            }
            _ => true,
        };
        if reads { return true; }
        let writes = match op {
            Op::Move | Op::LoadK | Op::LoadBool | Op::Unm | Op::GetTableRK | Op::GetUpVal => a == reg,
            Op::LoadNil => reg >= a && reg <= a + (b as usize),
            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod => a == reg,
            Op::SetTableRK => false,
            Op::Call => c != 0 && reg >= a && reg < a + (c as usize).saturating_sub(1),
            _ => false,
        };
        if writes { return false; }
    }
    false
}

fn branch_fusion_target(
    pc: usize,
    code: &[crate::opcode::Instr],
    live_in: &[Vec<u64>],
    fused_skip: &[(usize, usize)],
) -> Option<(usize, usize, bool)> {
    let dbg = std::env::var_os("LUA514RS_FDBG").is_some();
    if pc + 5 >= code.len() { return None; }
    let i0 = code[pc];
    let expect = opcode::a(i0) != 0;
    let i1 = code[pc + 1];
    let i2 = code[pc + 2];
    if opcode::opcode(i1) != Op::LoadBool || opcode::b(i1) != 1 || opcode::c(i1) != 1 { if dbg { eprintln!("BF {} no i1", pc); } return None; }
    let r = opcode::a(i1);
    if opcode::opcode(i2) != Op::LoadBool || opcode::b(i2) != 0 || opcode::c(i2) != 0 || opcode::a(i2) != r { if dbg { eprintln!("BF {} no i2", pc); } return None; }
    let mut temps = vec![r];
    let mut pos = pc + 3;
    let mut cur = r;
    while pos < code.len() && pos <= pc + 8 {
        let mi = code[pos];
        if opcode::opcode(mi) != Op::Move { break; }
        if (opcode::b(mi) & 0xff) != cur { if dbg { eprintln!("BF {} bad move", pc); } return None; }
        let dst = opcode::a(mi);
        if temps.contains(&dst) { return None; }
        temps.push(dst);
        cur = dst;
        pos += 1;
    }
    if pos + 1 >= code.len() { if dbg { eprintln!("BF {} pos end", pc); } return None; }
    let ti = code[pos];
    if opcode::opcode(ti) != Op::Test || !temps.contains(&opcode::a(ti)) { if dbg { eprintln!("BF {} no test pos={} cur={} op={:?}", pc, pos, cur, opcode::opcode(ti)); } return None; }
    let ct = opcode::c(ti);
    if ct > 1 { return None; }
    let ji = code[pos + 1];
    if opcode::opcode(ji) != Op::Jmp { if dbg { eprintln!("BF {} no jmp", pc); } return None; }
    let jmp_pc = pos + 1;
    let mut target = (jmp_pc as i32 + 1 + opcode::sbx(ji)).max(0) as usize;
    target = target.min(code.len());
    let after = (jmp_pc + 1).min(code.len());
    if target > pc && target < after { return None; }
    let ctest = ct != 0;
    let target_on_tru = expect == ctest;
    // Short-circuit chains (e.g. `and` in a condition) jump to a Test of the
    // same materialized boolean temp. Follow that Test statically for the
    // branch outcome we know on this path.
    if target < code.len() {
        let t_ins = code[target];
        if opcode::opcode(t_ins) == Op::Test
            && temps.contains(&opcode::a(t_ins))
            && target + 1 < code.len()
            && opcode::opcode(code[target + 1]) == Op::Jmp
        {
            let bval_target = target_on_tru == expect;
            let ct2 = opcode::c(t_ins) != 0;
            let j2 = code[target + 1];
            let target2 = (target as i32 + 2 + opcode::sbx(j2)).max(0) as usize;
            let target2 = target2.min(code.len());
            if bval_target != ct2 {
                target = (target + 2).min(code.len());
            } else {
                target = target2;
            }
            if target > pc && target < after { return None; }
        }
    }
    // Reject if any instruction outside this fused sequence jumps into its middle.
    for q in 0..code.len() {
        if q >= pc && q <= jmp_pc { continue; }
        if fused_skip.iter().any(|&(a, b)| q >= a && q < b) { continue; }
        let qi = code[q];
        let tgt = match opcode::opcode(qi) {
            Op::Jmp => Some((q as i32 + 1 + opcode::sbx(qi)).max(0) as usize),
            Op::ForPrep => Some((q + opcode::b(qi)).min(code.len())),
            _ => None,
        };
        if let Some(t) = tgt {
            if t > pc && t < after { if dbg { eprintln!("BF {} ext tgt from {} -> {}", pc, q, t); } return None; }
        }
        match opcode::opcode(qi) {
            Op::Eq | Op::Lt | Op::Le | Op::Test => {
                if q + 1 > pc && q + 1 < after { if dbg { eprintln!("BF {} ext skip1 from {}", pc, q); } return None; }
                if q + 2 > pc && q + 2 < after { if dbg { eprintln!("BF {} ext skip2 from {}", pc, q); } return None; }
            }
            _ => {}
        }
    }
    // The temporary boolean registers must be dead on both exits.
    if let Some(lv) = live_in.get(after) {
        for &t in &temps { if live_has(lv, t) { if dbg { eprintln!("BF {} live after {} t={}", pc, after, t); } return None; } }
    }
    if target < code.len() {
        if let Some(lv) = live_in.get(target) {
            for &t in &temps { if live_has(lv, t) { if dbg { eprintln!("BF {} live target {} t={} temps={:?}", pc, target, t, temps); } return None; } }
        }
    }
    Some((after, target, target_on_tru))
}

fn move_fusion_target(
    pc: usize,
    src: usize,
    code: &[crate::opcode::Instr],
    branch_targets: &std::collections::HashSet<usize>,
    live_in: &[Vec<u64>],
) -> Option<usize> {
    if pc + 1 >= code.len() || branch_targets.contains(&(pc + 1)) { return None; }
    let ni = code[pc + 1];
    if opcode::opcode(ni) != Op::Move { return None; }
    if (opcode::b(ni) & 0xff) != src { return None; }
    let dst = opcode::a(ni);
    if dst == src { return Some(dst); }
    let after = live_in.get((pc + 2).min(code.len()))?;
    if !live_has(after, src) { Some(dst) } else { None }
}

fn compile_numeric_leaf(proto: &Proto) -> Option<(Vec<u8>, usize)> {
    let code = &proto.code;
    let pcnt = proto.param_count;
    if pcnt > 8 || proto.is_vararg { return None; }
    let entry = vec![Ty::Num; pcnt];
    let types = analyze_types(proto, &entry, false, &[], &[]);
    let live_in = compute_liveness(proto);
    let mut retpc: Option<usize> = None;
    for pc in 0..code.len() {
        let ins = code[pc];
        let op = opcode::opcode(ins);
        let a = opcode::a(ins);
        let b = opcode::b(ins);
        let c = opcode::c(ins);
        match op {
            Op::Move => {
                let bt = types.get(pc).and_then(|t| t.get(b & 0xff).copied()).unwrap_or(Ty::Unknown);
                if !ty_is_num(bt) { return None; }
            }
            Op::LoadK => {
                let kidx = ((ins >> 14) & 0x3ffff) as usize;
                let kv = proto.constants.get(kidx).copied()?;
                if is_tagged(kv) { return None; }
            }
            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod => {
                let tys = types.get(pc)?;
                let bt = operand_ty(proto, tys, b);
                let ct = operand_ty(proto, tys, c);
                if !ty_is_num(bt) || !ty_is_num(ct) { return None; }
            }
            Op::Unm => {
                let tys = types.get(pc)?;
                if !ty_is_num(operand_ty(proto, tys, b)) { return None; }
            }
            Op::Return => {
                if b != 2 { return None; }
                let tys = types.get(pc)?;
                let rt = tys.get(a).copied().unwrap_or(Ty::Unknown);
                if !ty_is_num(rt) { return None; }
                retpc = Some(pc);
                break;
            }
            _ => return None,
        }
    }
    let retpc = retpc?;
    let framesize = ((proto.max_stack.max(1) * 8 + 15) / 16) * 16;
    let mut asm = Asm::new();
    asm.push(RBX);
    asm.sub_rsp_imm(framesize as i32);
    asm.mov_r64_r64(RBX, 4); // RBX = RSP (callee local register file)
    for i in 0..pcnt {
        asm.mov_r64_mem(RAX, RSI, reg_disp(i));
        asm.mov_r64_r64(R8, RAX);
        asm.and_r64_r64(R8, R14);
        asm.cmp_r64_r64(R8, R14);
        asm.jcc_label(CC_E, "num_fail");
        asm.movq_xmm_r64(CACHE_XMM[i], RAX);
    }
    asm.jmp_label("nl_body");
    asm.label("nl_raw");
    let raw_off = asm.buf.len();
    asm.push(RBX);
    asm.sub_rsp_imm(framesize as i32);
    asm.mov_r64_r64(RBX, 4);
    for i in 0..pcnt {
        asm.mov_r64_mem(RAX, RSI, reg_disp(i));
        asm.movq_xmm_r64(CACHE_XMM[i], RAX);
    }
    asm.label("nl_body");
    let mut cache = XmmCache::new(proto.max_stack);
    for i in 0..pcnt {
        cache.regs[i] = Some(CacheEntry { slot: i, dirty: false });
    }
    for pc in 0..=retpc {
        let ins = code[pc];
        let op = opcode::opcode(ins);
        let a = opcode::a(ins);
        let b = opcode::b(ins);
        let c = opcode::c(ins);
        let tys = types.get(pc).map(|v| v.as_slice()).unwrap_or(&[]);
        if let Some(lv) = live_in.get(pc) {
            cache.retain_live(lv);
        }
        match op {
            Op::Move => {
                let br = b & 0xff;
                if let Some(Some(e)) = cache.regs.get(br).copied() {
                    cache.regs[a] = Some(e);
                } else {
                    if cache.free_count() < 1 { flush_cache_all(&mut asm, &mut cache); }
                    let slot = cache.alloc_slot().unwrap();
                    asm.movsd_xmm_mem(CACHE_XMM[slot], RBX, reg_disp(br));
                    cache.regs[a] = Some(CacheEntry { slot, dirty: false });
                }
            }
            Op::LoadK => {
                let kidx = ((ins >> 14) & 0x3ffff) as usize;
                if cache.free_count() < 1 { flush_cache_all(&mut asm, &mut cache); }
                let slot = cache.alloc_slot().unwrap();
                asm.movsd_xmm_mem(CACHE_XMM[slot], R12, reg_disp(kidx));
                cache.regs[a] = Some(CacheEntry { slot, dirty: false });
            }
            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod => {
                let after = live_in.get((pc + 1).min(code.len()));
                let dead_after = |r: usize| after.map(|lv| !live_has(lv, r)).unwrap_or(false);
                let unique_slot = |r: usize| -> Option<usize> {
                    let e = match cache.regs.get(r).copied() {
                        Some(Some(e)) => e,
                        _ => return None,
                    };
                    let mut refs = 0usize;
                    for ent in cache.regs.iter() {
                        if let Some(ce) = ent {
                            if ce.slot == e.slot { refs += 1; }
                        }
                    }
                    if refs == 1 { Some(e.slot) } else { None }
                };
                // Try to reuse a dead (or overwritten) register operand's XMM slot
                // for the destination to avoid a reg-reg copy.
                let mut reuse: Option<(usize, usize, bool)> = None; // (slot, src_reg, apply_b_second)
                if op != Op::Mod {
                    if b & 0x100 == 0 {
                        let br = b & 0xff;
                        if let Some(sl) = unique_slot(br) {
                            if a == br || dead_after(br) {
                                reuse = Some((sl, br, false));
                            }
                        }
                    }
                    if reuse.is_none() && (op == Op::Add || op == Op::Mul) && c & 0x100 == 0 {
                        let cr = c & 0xff;
                        if let Some(sl) = unique_slot(cr) {
                            if a == cr || dead_after(cr) {
                                reuse = Some((sl, cr, true));
                            }
                        }
                    }
                }
                let dst_slot;
                let dst_xmm;
                if let Some((sl, src_reg, apply_b)) = reuse {
                    dst_slot = sl;
                    dst_xmm = CACHE_XMM[sl];
                    if apply_b {
                        cache_apply_second(&mut asm, &cache, b, dst_xmm, op);
                    } else {
                        cache_apply_second(&mut asm, &cache, c, dst_xmm, op);
                    }
                    if src_reg != a {
                        cache.regs[src_reg] = None;
                    }
                } else {
                    let need = if op == Op::Mod { 2 } else { 1 };
                    if cache.free_count() < need { flush_cache_all(&mut asm, &mut cache); }
                    dst_slot = cache.alloc_slot().unwrap();
                    dst_xmm = CACHE_XMM[dst_slot];
                    cache_source_to_xmm(&mut asm, proto, &cache, b, dst_xmm);
                    match op {
                        Op::Add => cache_apply_second(&mut asm, &cache, c, dst_xmm, Op::Add),
                        Op::Sub => cache_apply_second(&mut asm, &cache, c, dst_xmm, Op::Sub),
                        Op::Mul => cache_apply_second(&mut asm, &cache, c, dst_xmm, Op::Mul),
                        Op::Div => cache_apply_second(&mut asm, &cache, c, dst_xmm, Op::Div),
                        Op::Mod => {
                            let tmp_slot = (0..CACHE_XMM.len())
                                .find(|&sl| sl != dst_slot && !cache.slot_used(sl)).unwrap();
                            let tmp_xmm = CACHE_XMM[tmp_slot];
                            asm.movsd_xmm_xmm(tmp_xmm, dst_xmm);
                            cache_apply_second_mod(&mut asm, &cache, c, tmp_xmm, Op::Div);
                            asm.roundsd_floor(tmp_xmm, tmp_xmm);
                            cache_apply_second_mod(&mut asm, &cache, c, tmp_xmm, Op::Mul);
                            asm.subsd(dst_xmm, tmp_xmm);
                        }
                        _ => {}
                    }
                }
                cache.regs[a] = Some(CacheEntry { slot: dst_slot, dirty: true });
            }
            Op::Unm => {
                if cache.free_count() < 1 { flush_cache_all(&mut asm, &mut cache); }
                let dst_slot = cache.alloc_slot().unwrap();
                let dst_xmm = CACHE_XMM[dst_slot];
                if b & 0x100 != 0 {
                    asm.mov_r64_mem(RAX, R12, reg_disp(b & 0xff));
                } else {
                    let r = b & 0xff;
                    if let Some(Some(e)) = cache.regs.get(r).copied() {
                        asm.movq_r64_xmm(RAX, CACHE_XMM[e.slot]);
                    } else {
                        asm.mov_r64_mem(RAX, RBX, reg_disp(r));
                    }
                }
                asm.mov_imm64(RCX, 0x8000_0000_0000_0000u64);
                asm.xor_r64_r64(RAX, RCX);
                asm.movq_xmm_r64(dst_xmm, RAX);
                cache.regs[a] = Some(CacheEntry { slot: dst_slot, dirty: true });
            }
            Op::Return => {
                if let Some(Some(e)) = cache.regs.get(a).copied() {
                    let x = CACHE_XMM[e.slot];
                    let _ = e.dirty;
                    asm.movsd_xmm_xmm(XMM0, x);
                } else {
                    asm.movsd_xmm_mem(XMM0, RBX, reg_disp(a));
                }
                asm.mov_imm64(RAX, 1);
                asm.add_rsp_imm(framesize as i32);
                asm.pop(RBX);
                asm.ret();
            }
            _ => return None,
        }
    }
    asm.label("num_fail");
    asm.mov_imm64(RAX, 0);
    asm.add_rsp_imm(framesize as i32);
    asm.pop(RBX);
    asm.ret();
    if !asm.resolve() { return None; }
    Some((asm.buf, raw_off))
}

#[derive(Clone)]
struct GroupSite {
    ci: usize,
    slot_disp: i32,
    patch_off: usize,
    patch_disp: bool,
}
struct ActiveGroup {
    first_pc: usize,
    base: usize,
    shape_disp: i32,
    hot_label: String,
    cold_label: String,
    sites: Vec<GroupSite>,
    snap: Vec<(usize, bool, Vec<usize>)>,
    store_from_rax: Option<usize>,
}
fn close_active_group(g: &mut Option<ActiveGroup>, deferred: &mut Vec<Deferred>) {
    if let Some(gr) = g.take() {
        deferred.push(Deferred::GroupFill {
            cold_label: gr.cold_label,
            hot_label: gr.hot_label,
            first_pc: gr.first_pc,
            shape_disp: gr.shape_disp,
            sites: gr.sites.into_iter().map(|s| (s.ci, s.slot_disp, s.patch_off, s.patch_disp)).collect(),
            snap: gr.snap,
            store_from_rax: gr.store_from_rax,
        });
    }
}

/// Load any deferred field values into their reserved XMM slots and bind the
/// corresponding group patch sites to those load instructions.
fn materialize_pending_fields(asm: &mut Asm, cache: &mut XmmCache, active_group: &mut Option<ActiveGroup>) {
    for r in 0..cache.pending.len() {
        if let Some(pf) = cache.pending[r].take() {
            if let Some(e) = cache.regs.get(r).copied().flatten() {
                let x = CACHE_XMM[e.slot];
                let doff = asm.buf.len() + 5;
                asm.movsd_xmm_mem_disp32(x, R9, 0);
                if let Some(gr) = active_group.as_mut() {
                    if let Some(site) = gr.sites.get_mut(pf.site) {
                        site.patch_off = doff;
                        site.patch_disp = true;
                    }
                }
                cache.regs[r] = Some(CacheEntry { slot: e.slot, dirty: false });
            }
        }
    }
}
fn materialize_pending_arr(asm: &mut Asm, cache: &mut XmmCache) {
    for r in 0..cache.pending_arr.len() {
        if let Some((base, idx)) = cache.pending_arr[r].take() {
            if let Some(e) = cache.regs.get(r).copied().flatten() {
                asm.movsd_xmm_mem_idx(CACHE_XMM[e.slot], base, idx, 0);
            }
        }
    }
}
enum Deferred {
    Nan { label: String, a: usize, dst: usize, next: usize },
    SlowArith { label: String, op: usize, a: usize, b: usize, c: usize, dst: usize, next: usize, hoist: Vec<(usize, u8)>, restore: u8, inv_pin: Option<(u32, u32)> },
    SlowArithCached {
        label: String, op: usize, a: usize, b: usize, c: usize, dst: usize, next: usize,
        tag: String,
        flush: Vec<(usize, bool, Vec<usize>)>,
        reload: Vec<(usize, usize)>,
        hoist: Vec<(usize, u8)>,
        restore: u8,
        inv_pin: Option<(u32, u32)>,
    },
    DeoptFlush {
        label: String,
        flush: Vec<(usize, bool, Vec<usize>)>,
        pc: usize,
        copies: Vec<(usize, usize)>,
    },
    DeoptFlushPins {
        label: String,
        flush: Vec<(usize, bool, Vec<usize>)>,
        pc: usize,
        pins: Vec<(usize, u8)>,
    },
    HeaderFail {
        label: String,
        pc: usize,
    },
    GetStrCold {
        pc: usize, a: usize, b: usize, ci: usize, tr: usize,
        opt: bool, res_slot: usize, can_cond: bool, cold_field: bool,
        cd_slot: i32, cd_shape: i32,
        snap: Vec<(usize, bool, Vec<usize>)>,
        hoist: Vec<(usize, u8)>,
        restore: u8,
    },
    SetStrCold {
        pc: usize, a: usize, ar: usize, b: usize, bi: usize, c: usize,
        can_cond: bool, val_known_num: bool,
        cd_slot: i32, cd_shape: i32,
        snap: Vec<(usize, bool, Vec<usize>)>,
        regs: Vec<Option<CacheEntry>>,
        hoist: Vec<(usize, u8)>,
        restore: u8,
    },
    DirtyStoreNan {
        label: String,
        cont: String,
        slot_disp: i32,
    },
    GroupFill {
        cold_label: String,
        hot_label: String,
        first_pc: usize,
        shape_disp: i32,
        sites: Vec<(usize, i32, usize, bool)>,
        snap: Vec<(usize, bool, Vec<usize>)>,
        store_from_rax: Option<usize>,
    },
    CmpCold {
        pc: usize,
        op: usize,
        target_on_tru: bool,
        target_l: String,
        after_l: String,
        slow: String,
        nanl: String,
        exit_l: String,
        route_l: String,
        b: usize,
        c: usize,
        pin_mask: u8,
        cmp_snap: Vec<(usize, bool, Vec<usize>)>,
        loop_phi_cmp: bool,
        no_exit_flush: bool,
    },
    HoistGetCold {
        pc: usize, a: usize, b: usize, c: usize, tr: usize,
        key_gpr: u8, hash_key_xmm: u8, pin_mask: u8,
        arr_hoist: bool,
        inv_slot: Option<u32>,
        snap: Vec<(usize, bool, Vec<usize>)>,
        hoist: Vec<(usize, u8)>,
    },
    HoistSetCold {
        pc: usize, a: usize, b: usize, c: usize, tr: usize,
        key_gpr: u8, hash_key_xmm: u8, pin_mask: u8,
        arr_hoist: bool,
        set_val_known_num: bool,
        fused_val: Option<u64>,
        regs: Vec<Option<CacheEntry>>,
        snap: Vec<(usize, bool, Vec<usize>)>,
        hoist: Vec<(usize, u8)>,
        arr_tables: Vec<(usize, u8, u8)>,
    },
    CopyCold {
        label: String,
        cont: String,
        pc: usize,
        va: usize,
        tr_src: usize,
        tr_dst: usize,
        keyreg: usize,
        tbl_regs: Vec<usize>,
        snap: Vec<(usize, bool, Vec<usize>)>,
    },
    ShiftCold {
        label: String,
        cont: String,
        pc: usize,
        va: usize,
        tr: usize,
        key_get: usize,
        key_set: usize,
        snap: Vec<(usize, bool, Vec<usize>)>,
    },
    ZeroEqCold {
        label: String,
        fall: String,
        target: String,
        target_on_tru: bool,
        pc: usize,
        a: usize,
        b: usize,
        c: usize,
        const_disp: i32,
        snap: Vec<(usize, bool, Vec<usize>)>,
    },
}

/// Check whether `proto` is a straight-line pure numeric leaf whose body can
/// be emitted inline at a call site. Requires numeric parameter entry types
/// and no constant operands that are non-numeric.
fn inline_leaf_supported(proto: &Proto) -> bool {
    inline_leaf_needed_slots(proto).is_some()
}

fn inline_leaf_needed_slots(proto: &Proto) -> Option<usize> {
    if proto.is_vararg || proto.param_count > 8 { return None; }
    let code = &proto.code;
    let entry = vec![Ty::Num; proto.param_count];
    let types = analyze_types(proto, &entry, false, &[], &[]);
    let live_in = compute_liveness(proto);
    let mut retpc: Option<usize> = None;
    let mut max_live = proto.param_count + 1;
    for pc in 0..code.len() {
        let ins = code[pc];
        let op = opcode::opcode(ins);
        let a = opcode::a(ins);
        let b = opcode::b(ins);
        let c = opcode::c(ins);
        let tys = types.get(pc).map(|v| v.as_slice()).unwrap_or(&[]);
        match op {
            Op::Move => {
                if !tys.get(b & 0xff).copied().map(ty_is_num).unwrap_or(false) { return None; }
            }
            Op::LoadK => {
                let kidx = ((ins >> 14) & 0x3ffff) as usize;
                match proto.constants.get(kidx).copied() {
                    Some(kv) if !is_tagged(kv) => {}
                    _ => return None,
                }
            }
            Op::Add | Op::Sub | Op::Mul | Op::Div => {
                if !ty_is_num(operand_ty(proto, tys, b)) || !ty_is_num(operand_ty(proto, tys, c)) {
                    return None;
                }
            }
            Op::Unm => {
                if !ty_is_num(operand_ty(proto, tys, b)) { return None; }
            }
            Op::Return => {
                if b != 2 { return None; }
                if !tys.get(a).copied().map(ty_is_num).unwrap_or(false) { return None; }
                retpc = Some(pc);
                break;
            }
            _ => return None,
        }
        if let Some(lv) = live_in.get(pc) {
            let mut cnt = 0usize;
            for r in 0..proto.max_stack.max(1) {
                if live_has(lv, r) { cnt += 1; }
            }
            if cnt + 1 > max_live { max_live = cnt + 1; }
        }
    }
    if retpc.is_none() { return None; }
    if max_live > 12 { return None; }
    // Each destination allocates a fresh slot before retain_live next pc;
    // count conservatively the maximum live plus one for the result.
    Some(max_live)
}

fn inline_leaf_const_reg(consts: &[(u64, u8)], kv: u64) -> Option<u8> {
    consts.iter().find(|&&(v, _)| v == kv).map(|&(_, x)| x)
}

fn inline_leaf_load_operand(asm: &mut Asm, leaf: &Proto, cache: &XmmCache, xs: &[u8], field: usize, dst_xmm: u8, consts: &[(u64, u8)]) -> bool {
    if field & 0x100 != 0 {
        let idx = field & 0xff;
        match leaf.constants.get(idx).copied() {
            Some(kv) if !is_tagged(kv) => {
                if let Some(cx) = inline_leaf_const_reg(consts, kv) {
                    asm.movsd_xmm_xmm(dst_xmm, cx);
                } else {
                    asm.mov_imm64(RAX, kv);
                    asm.movq_xmm_r64(dst_xmm, RAX);
                }
                true
            }
            _ => false,
        }
    } else {
        let r = field & 0xff;
        match cache.regs.get(r).copied().flatten() {
            Some(e) => { asm.movsd_xmm_xmm(dst_xmm, xs[e.slot]); true }
            None => false,
        }
    }
}

fn exact_reciprocal(v: f64) -> Option<f64> {
    if !v.is_finite() || v == 0.0 { return None; }
    let inv = 1.0 / v;
    if inv.is_finite() && inv != 0.0 && inv * v == 1.0 { Some(inv) } else { None }
}

fn inline_leaf_apply(asm: &mut Asm, leaf: &Proto, cache: &XmmCache, xs: &[u8], field: usize, dst_xmm: u8, op: Op, consts: &[(u64, u8)]) -> bool {
    if field & 0x100 != 0 {
        let idx = field & 0xff;
        match leaf.constants.get(idx).copied() {
            Some(kv) if !is_tagged(kv) => {
                let src_x;
                if let Some(cx) = inline_leaf_const_reg(consts, kv) {
                    src_x = cx;
                } else {
                    asm.mov_imm64(RAX, kv);
                    asm.movq_xmm_r64(XMM0, RAX);
                    src_x = XMM0;
                }
                if op == Op::Div {
                    if let Some(fv) = as_number(kv) {
                        if let Some(inv) = exact_reciprocal(fv) {
                            let bits = inv.to_bits();
                            if let Some(cx) = inline_leaf_const_reg(consts, bits) {
                                asm.mulsd(dst_xmm, cx);
                            } else {
                                asm.mov_imm64(RAX, bits);
                                asm.movq_xmm_r64(XMM0, RAX);
                                asm.mulsd(dst_xmm, XMM0);
                            }
                            return true;
                        }
                    }
                }
                match op {
                    Op::Add => asm.addsd(dst_xmm, src_x),
                    Op::Sub => asm.subsd(dst_xmm, src_x),
                    Op::Mul => asm.mulsd(dst_xmm, src_x),
                    Op::Div => asm.divsd(dst_xmm, src_x),
                    _ => return false,
                }
                true
            }
            _ => false,
        }
    } else {
        let r = field & 0xff;
        match cache.regs.get(r).copied().flatten() {
            Some(e) => {
                let src = xs[e.slot];
                match op {
                    Op::Add => asm.addsd(dst_xmm, src),
                    Op::Sub => asm.subsd(dst_xmm, src),
                    Op::Mul => asm.mulsd(dst_xmm, src),
                    Op::Div => asm.divsd(dst_xmm, src),
                    _ => return false,
                }
                true
            }
            None => false,
        }
    }
}

/// Emit an inline numeric leaf body while preserving the caller's live XMM
/// cache entries. Scratch XMM slots are chosen from caller slots that are not
/// currently used by any cached caller register. Returns the actual cache
/// slot index holding the result (raw XMM bits; caller marks it dirty).
fn inline_leaf_const_values(leaf: &Proto) -> Vec<u64> {
    let mut out: Vec<u64> = Vec::new();
    let mut add = |bits: u64| {
        if !is_tagged(bits) && !out.contains(&bits) { out.push(bits); }
    };
    for &ins in leaf.code.iter() {
        let op = opcode::opcode(ins);
        let b = opcode::b(ins);
        let c = opcode::c(ins);
        match op {
            Op::LoadK => {
                let kidx = ((ins >> 14) & 0x3ffff) as usize;
                if let Some(kv) = leaf.constants.get(kidx).copied() { add(kv); }
            }
            Op::Add | Op::Sub | Op::Mul | Op::Div => {
                for f in [b, c] {
                    if f & 0x100 != 0 {
                        if let Some(kv) = leaf.constants.get(f & 0xff).copied() {
                            if !is_tagged(kv) {
                                add(kv);
                                if op == Op::Div && f == c {
                                    if let Some(fv) = as_number(kv) {
                                        if let Some(inv) = exact_reciprocal(fv) { add(inv.to_bits()); }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Op::Unm => {
                if b & 0x100 != 0 {
                    if let Some(kv) = leaf.constants.get(b & 0xff).copied() { add(kv); }
                }
            }
            _ => {}
        }
    }
    out
}

fn emit_inline_numeric_leaf(
    asm: &mut Asm,
    leaf: &Proto,
    call_base: usize,
    dst_reg: usize,
    fallback: &str,
    expected_fval: Value,
    caller_cache: &XmmCache,
    cache_result: bool,
    guard_identity: bool,
    pre_consts: Option<&[(u64, u8)]>,
    arg_srcs: Option<&[usize]>,
) -> Option<usize> {
    let needed = inline_leaf_needed_slots(leaf)?;
    let free_slots: Vec<usize> = (0..CACHE_XMM.len())
        .filter(|&sl| !caller_cache.slot_used(sl))
        .collect();
    if free_slots.len() < needed {
        return None;
    }
    let own_slots = free_slots.len();
    let mut xs: Vec<u8> = free_slots.iter().map(|&sl| CACHE_XMM[sl]).collect();
    let code = &leaf.code;
    let pcnt = leaf.param_count;
    let entry = vec![Ty::Num; pcnt];
    let types = analyze_types(leaf, &entry, false, &[], &[]);
    let live_in = compute_liveness(leaf);
    let mut lcache = XmmCache::new(leaf.max_stack.max(1));
    // Runtime identity guard: the closure in R[call_base] must still be the
    // leaf closure observed at compile time.
    if guard_identity {
        asm.mov_r64_mem(RAX, RBX, reg_disp(call_base));
        asm.mov_imm64(RDX, expected_fval);
        asm.cmp_r64_r64(RAX, RDX);
        asm.jcc_label(CC_NE, fallback);
    }
    let alloc_own_slot = |lc: &XmmCache| -> Option<usize> {
        (0..own_slots).find(|&sl| !lc.slot_used(sl))
    };
    // Bind cached/invariant caller args directly to their physical XMM register
    // (read-only; owned slots are still used for all destinations). Uncached
    // args are loaded from stack with an untagged-number guard into an own slot.
    for i in 0..pcnt {
        let arg_reg = match arg_srcs {
            Some(m) => *m.get(i)?,
            None => call_base + 1 + i,
        };
        let direct = caller_cache.regs.get(arg_reg).copied().flatten()
            .map(|e| CACHE_XMM[e.slot])
            .or_else(|| caller_cache.inv_reg(arg_reg));
        if let Some(phys) = direct {
            let pseudo = xs.len();
            xs.push(phys);
            lcache.regs[i] = Some(CacheEntry { slot: pseudo, dirty: false });
            continue;
        }
        let lslot = match alloc_own_slot(&lcache) { Some(x) => x, None => return None };
        let dst_x = xs[lslot];
        asm.mov_r64_mem(RAX, RBX, reg_disp(arg_reg));
        asm.mov_r64_r64(R8, RAX);
        asm.and_r64_r64(R8, R14);
        asm.cmp_r64_r64(R8, R14);
        asm.jcc_label(CC_E, fallback);
        asm.movq_xmm_r64(dst_x, RAX);
        lcache.regs[i] = Some(CacheEntry { slot: lslot, dirty: false });
    }
    // Preload up to two distinct leaf constants into XMM2/XMM3 unless the
    // caller already preloaded all of them at loop entry.
    let mut const_vals: Vec<(u64, usize)> = Vec::new();
    let mut add_const = |kv: u64, idx: usize| {
        if !pre_consts.is_some() && !const_vals.iter().any(|&(v, _)| v == kv) && const_vals.len() < 2 {
            const_vals.push((kv, idx));
        }
    };
    for ins in code.iter().copied() {
        let op = opcode::opcode(ins);
        let b = opcode::b(ins);
        let c = opcode::c(ins);
        match op {
            Op::LoadK => {
                let kidx = ((ins >> 14) & 0x3ffff) as usize;
                if let Some(kv) = leaf.constants.get(kidx).copied() {
                    if !is_tagged(kv) { add_const(kv, kidx); }
                }
            }
            Op::Add | Op::Sub | Op::Mul | Op::Div => {
                if b & 0x100 != 0 {
                    let idx = b & 0xff;
                    if let Some(kv) = leaf.constants.get(idx).copied() {
                        if !is_tagged(kv) { add_const(kv, idx); }
                    }
                }
                if c & 0x100 != 0 {
                    let idx = c & 0xff;
                    if let Some(kv) = leaf.constants.get(idx).copied() {
                        if !is_tagged(kv) { add_const(kv, idx); }
                    }
                }
            }
            Op::Unm => {
                if b & 0x100 != 0 {
                    let idx = b & 0xff;
                    if let Some(kv) = leaf.constants.get(idx).copied() {
                        if !is_tagged(kv) { add_const(kv, idx); }
                    }
                }
            }
            _ => {}
        }
    }
    let mut const_regs: Vec<(u64, u8)> = Vec::new();
    if let Some(pc) = pre_consts {
        const_regs = pc.to_vec();
        for &(kv, _) in const_regs.iter() {
            if !inline_leaf_const_reg(&const_regs, kv).is_some() { return None; }
        }
    } else if !const_vals.is_empty() {
        asm.mov_imm64(R11, leaf.constants.as_ptr() as u64);
        let regs = [XMM2, XMM3];
        for (i, &(kv, idx)) in const_vals.iter().enumerate() {
            let xr = regs[i];
            asm.movsd_xmm_mem(xr, R11, (idx as i32) * 8);
            const_regs.push((kv, xr));
        }
    }
    let mut reg_ver: Vec<usize> = (0..leaf.max_stack.max(1)).map(|r| r + 1).collect();
    let mut ver_counter = reg_ver.len() + 1;
    // CSE table for straight-line pure numeric arithmetic.
    let mut cse: Vec<((u8, (u64, u64), (u64, u64)), usize, bool)> = Vec::new();
    let mut result_slot: Option<usize> = None;
    let mut result_raw_slot: Option<usize> = None;
    let kof = |field: usize, rv: &Vec<usize>, leaf: &Proto| -> Option<(u64, u64)> {
        // returns (kind, key): kind 0=reg version, 1=const bits
        if field & 0x100 != 0 {
            let idx = field & 0xff;
            let kv = *leaf.constants.get(idx)?;
            if is_tagged(kv) { return None; }
            Some((1, kv))
        } else {
            let r = field & 0xff;
            Some((0, *rv.get(r).unwrap_or(&0) as u64))
        }
    };
    for pc in 0..code.len() {
        let ins = code[pc];
        let op = opcode::opcode(ins);
        let a = opcode::a(ins);
        let b = opcode::b(ins);
        let c = opcode::c(ins);
        let _tys = types.get(pc).map(|v| v.as_slice()).unwrap_or(&[]);
        if let Some(lv) = live_in.get(pc) {
            lcache.retain_live(lv);
        }
        let live_after = live_in.get((pc + 1).min(code.len()));
        let dead_after = |r: usize| live_after.map(|lv| !live_has(lv, r)).unwrap_or(false);
        match op {
            Op::Move => {
                if dead_after(a) && a < lcache.regs.len() { lcache.regs[a] = None; ver_counter += 1; reg_ver[a] = ver_counter; continue; }
                let src_r = b & 0xff;
                let src_slot = match lcache.regs.get(src_r).copied().flatten() {
                    Some(e) => e.slot,
                    None => return None,
                };
                if a < lcache.regs.len() {
                    lcache.regs[a] = Some(CacheEntry { slot: src_slot, dirty: false });
                    ver_counter += 1; reg_ver[a] = ver_counter;
                }
            }
            Op::LoadK => {
                if dead_after(a) && a < lcache.regs.len() { lcache.regs[a] = None; ver_counter += 1; reg_ver[a] = ver_counter; continue; }
                let kidx = ((ins >> 14) & 0x3ffff) as usize;
                let kv = match leaf.constants.get(kidx).copied() {
                    Some(v) if !is_tagged(v) => v,
                    _ => return None,
                };
                let own_slot = if a < lcache.regs.len() {
                    match lcache.regs.get(a).copied().flatten() {
                        Some(e) if e.slot < own_slots
                            && lcache.regs.iter().filter(|x| matches!(x, Some(ce) if ce.slot == e.slot)).count() == 1 => Some(e.slot),
                        _ => None,
                    }
                } else { None };
                let slot = match own_slot {
                    Some(sl) => sl,
                    None => match alloc_own_slot(&lcache) { Some(x) => x, None => return None },
                };
                cse.retain(|&(_, sl, _)| sl != slot);
                if let Some(cx) = inline_leaf_const_reg(&const_regs, kv) {
                    asm.movsd_xmm_xmm(xs[slot], cx);
                } else {
                    asm.mov_imm64(RAX, kv);
                    asm.movq_xmm_r64(xs[slot], RAX);
                }
                if a < lcache.regs.len() { lcache.regs[a] = Some(CacheEntry { slot, dirty: true }); }
                ver_counter += 1; if a < reg_ver.len() { reg_ver[a] = ver_counter; }
            }
            Op::Add | Op::Sub | Op::Mul | Op::Div => {
                if dead_after(a) && a < lcache.regs.len() { lcache.regs[a] = None; ver_counter += 1; if a < reg_ver.len() { reg_ver[a] = ver_counter; } continue; }
                let kb = match kof(b, &reg_ver, leaf) { Some(x) => x, None => return None };
                let kc = match kof(c, &reg_ver, leaf) { Some(x) => x, None => return None };
                let opk = match op { Op::Add => 0u8, Op::Sub => 1, Op::Mul => 2, _ => 3 };
                let key = if matches!(op, Op::Add | Op::Mul) {
                    if kb > kc { (opk, kb, kc) } else { (opk, kc, kb) }
                } else {
                    (opk, kb, kc)
                };
                let mut hit: Option<(usize, bool)> = None;
                for &(k, sl, dirty) in cse.iter() {
                    if k == key { hit = Some((sl, dirty)); break; }
                }
                let (slot, dirty) = if let Some((sl, dirty)) = hit {
                    if lcache.slot_used(sl) {
                        (sl, dirty)
                    } else {
                        cse.retain(|&(k, _, _)| k != key);
                        (usize::MAX, false)
                    }
                } else { (usize::MAX, false) };
                if slot != usize::MAX {
                    if a < lcache.regs.len() { lcache.regs[a] = Some(CacheEntry { slot, dirty }); }
                    ver_counter += 1; if a < reg_ver.len() { reg_ver[a] = ver_counter; }
                    continue;
                }
                // Reuse a dying (or overwritten) source slot in place to avoid
                // redundant movapd copies. Only when the slot has a single owner.
                let mut reuse: Option<(usize, usize, bool)> = None; // (reg, slot, swap)
                let owner_cnt = |sl: usize| lcache.regs.iter().filter(|e| matches!(e, Some(ce) if ce.slot == sl)).count();
                if b & 0x100 == 0 {
                    let r = b & 0xff;
                    if let Some(e) = lcache.regs.get(r).copied().flatten() {
                        if e.slot < own_slots && owner_cnt(e.slot) == 1 && (r == a || dead_after(r)) {
                            reuse = Some((r, e.slot, false));
                        }
                    }
                }
                if reuse.is_none() && matches!(op, Op::Add | Op::Mul) && c & 0x100 == 0 {
                    let r = c & 0xff;
                    if let Some(e) = lcache.regs.get(r).copied().flatten() {
                        if e.slot < own_slots && owner_cnt(e.slot) == 1 && (r == a || dead_after(r)) {
                            reuse = Some((r, e.slot, true));
                        }
                    }
                }
                let (slot, dx, reused, swap) = if let Some((r, sl, sw)) = reuse {
                    if r != a && dead_after(r) && r < lcache.regs.len() { lcache.regs[r] = None; }
                    cse.retain(|&(_, cs, _)| cs != sl);
                    (sl, xs[sl], true, sw)
                } else {
                    let slot = match alloc_own_slot(&lcache) { Some(x) => x, None => return None };
                    cse.retain(|&(_, cs, _)| cs != slot);
                    let dx = xs[slot];
                    if !inline_leaf_load_operand(asm, leaf, &lcache, &xs, b, dx, &const_regs) { return None; }
                    (slot, dx, false, false)
                };
                if !reused || swap {
                    let rhs = if reused { b } else { c };
                    if !inline_leaf_apply(asm, leaf, &lcache, &xs, rhs, dx, op, &const_regs) { return None; }
                } else {
                    if !inline_leaf_apply(asm, leaf, &lcache, &xs, c, dx, op, &const_regs) { return None; }
                }
                if a < lcache.regs.len() { lcache.regs[a] = Some(CacheEntry { slot, dirty: true }); }
                ver_counter += 1; if a < reg_ver.len() { reg_ver[a] = ver_counter; }
                cse.push((key, slot, true));
            }
            Op::Unm => {
                if dead_after(a) && a < lcache.regs.len() { lcache.regs[a] = None; ver_counter += 1; if a < reg_ver.len() { reg_ver[a] = ver_counter; } continue; }
                let slot = match alloc_own_slot(&lcache) { Some(x) => x, None => return None };
                cse.retain(|&(_, sl, _)| sl != slot);
                let dx = xs[slot];
                if !inline_leaf_load_operand(asm, leaf, &lcache, &xs, b, dx, &const_regs) { return None; }
                asm.movq_r64_xmm(RAX, dx);
                asm.mov_imm64(RCX, 0x8000_0000_0000_0000u64);
                asm.xor_r64_r64(RAX, RCX);
                asm.movq_xmm_r64(dx, RAX);
                if a < lcache.regs.len() { lcache.regs[a] = Some(CacheEntry { slot, dirty: true }); }
                ver_counter += 1; if a < reg_ver.len() { reg_ver[a] = ver_counter; }
            }
            Op::Return => {
                if b != 2 { return None; }
                let mut slot = match lcache.regs.get(a).copied().flatten() {
                    Some(e) => e.slot,
                    None => return None,
                };
                if slot >= own_slots {
                    let ns = match alloc_own_slot(&lcache) { Some(x) => x, None => return None };
                    asm.movsd_xmm_xmm(xs[ns], xs[slot]);
                    slot = ns;
                }
                if cache_result {
                    result_raw_slot = Some(slot);
                    result_slot = Some(free_slots[slot]);
                } else {
                    let x = xs[slot];
                    asm.movq_r64_xmm(RAX, x);
                    store_reg(asm, dst_reg, RAX);
                    result_slot = Some(free_slots[slot]);
                }
                break;
            }
            _ => return None,
        }
    }
    let _ = result_raw_slot;
    result_slot
}

#[derive(Clone, Copy)]
struct LoopHoist {
    guv_pc: usize,
    call_pc: usize,
    upval_idx: usize,
    expected: Value,
    dest: usize,
}

struct LoopCacheInfo {
    header: usize,
    backedge: usize,
    phis: Vec<(usize, usize)>, // (register, fixed cache slot)
    tbl_regs: Vec<usize>,      // <=2 table registers carried in R10/RSI guards
    hoisted: Vec<LoopHoist>,   // loop-invariant upvalue closure checks/calls
    int_phis: Vec<usize>,      // general-loop phi regs guarded as bounded integers
    for_base: Option<usize>,   // numeric for-loop base register (limit/step pinned)
    pos_step: bool,            // constant-positive for-loop step known at entry
    inv_regs: Vec<usize>,      // read-only numeric stack regs pinned in XMM0..3
    pin_int: bool,             // loop index pinned in RSI as exact i64 (step==1 guard)
    int_pins: Vec<(usize, u8)>, // general-loop int phis pinned in GPRs (RSI/R11)
    hoist_tbl: bool,            // validate single table ptr once at loop header
    hoist_arr: bool,            // hoist single table array ptr/len into R9/RDI
    for_arr: bool,              // for-loop 2-table array ptr/len hoist + pinned index
    shift_arr: bool,            // in-place shift copy loop: t[i] = t[i+1]
    leaf_pre_consts: Vec<u64>,  // inline-leaf constant bits preloaded at loop header
    leaf_call_pc: Option<usize>, // single inline-leaf call site in loop body
    inv_pin: Option<(usize, u32, u32)>, // inv-hoisted table array/len pinned in R9/RDI (minus 8)
    int_for_var_step: bool,     // variable-step integer for-loop: RSI idx, RDX step, R8 limit
    swap_no_bounds: bool,       // monotonic pinned-key swap loop: header checks key bounds
    swap_high_gpr: Option<u8>,  // swap key GPR guaranteed > 0 inside loop body
    int_pin_no_double: bool,    // pinned phi XMM doubles not maintained in loop body
    pre_cancel: Option<(usize, usize, usize, usize, usize, u64)>, // (add_pc, sub_pc, phi, src, tmp, const_bits)
    pre_moves: Vec<(usize, usize, usize)>, // loop-invariant raw Moves hoisted to header: (pc, dst, src)
    int_pure: bool, // pure numeric step-1 loop tracked as integer RSI
}

#[derive(Clone, Copy)]
struct NestedForInt {
    header: usize,
    backedge: usize,
    for_base: usize,
    tbl: usize,
    true_pc: usize,
}

fn loop_pin_index_x(li: &LoopCacheInfo) -> Option<(usize, usize, u8)> {
    if !li.pin_int { return None; }
    let fb = li.for_base?;
    let sl = if let Some(&(_, sl)) = li.phis.iter().find(|&&(r, _)| r == fb + 4) {
        sl
    } else if let Some(&(_, sl)) = li.phis.iter().find(|&&(r, _)| r == fb + 3) {
        sl
    } else {
        return None;
    };
    Some((fb, fb + 4, CACHE_XMM[sl]))
}

fn proto_branch_targets(code: &[u32]) -> std::collections::HashSet<usize> {
    let mut bt: std::collections::HashSet<usize> = std::collections::HashSet::new();
    for p in 0..code.len() {
        let ins = code[p];
        let op = opcode::opcode(ins);
        let b = opcode::b(ins);
        let c = opcode::c(ins);
        match op {
            Op::Closure => {
                let pidx = ((c as usize) << 9) | (b & 0x1ff);
                // Conservative: unknown upvalue count; mark only p+1.
                let _ = pidx;
                bt.insert((p + 1).min(code.len()));
            }
            Op::Jmp => {
                let t = (p as i32 + 1 + opcode::sbx(ins)).max(0) as usize;
                bt.insert(t.min(code.len()));
            }
            Op::LoadBool => {
                if c != 0 { bt.insert((p + 2).min(code.len())); }
            }
            Op::Eq | Op::Lt | Op::Le | Op::Test => {
                bt.insert(p + 1);
                bt.insert((p + 2).min(code.len()));
            }
            Op::ForPrep => {
                bt.insert((p + b).min(code.len()));
                bt.insert((p + 1).min(code.len()));
            }
            Op::ForLoop | Op::ForLoopStep1 | Op::TForLoop => {
                bt.insert((p + 1).min(code.len()));
                bt.insert((p + 2).min(code.len()));
            }
            _ => {}
        }
    }
    bt
}

/// Trace the numeric value of `reg` at `before`, only following a single
/// straight-line basic block backwards.  Returns None whenever any branch
/// target is crossed so the result is sound under arbitrary control flow.
fn preheader_const_num(proto: &Proto, reg: usize, before: usize) -> Option<f64> {
    let code = &proto.code;
    let ms = proto.max_stack.max(1);
    if reg >= ms || before > code.len() { return None; }
    let bt = proto_branch_targets(code);
    if bt.contains(&before) { return None; }
    let mut cur = reg;
    let mut pc = before;
    while pc > 0 {
        pc -= 1;
        let ins = code[pc];
        let op = opcode::opcode(ins);
        let a = opcode::a(ins) as usize;
        let bf = opcode::b(ins);
        let writes = if op == Op::ForPrep && cur == a + 2 {
            false
        } else {
            ins_writes_reg(code, pc, cur)
        };
        if writes {
            match op {
                Op::LoadK => {
                    let kidx = ((ins >> 14) & 0x3ffff) as usize;
                    return match proto.constants.get(kidx) {
                        Some(&kv) if !is_tagged(kv) => Some(f64::from_bits(kv)),
                        _ => None,
                    };
                }
                Op::Move if bf & 0x100 == 0 => {
                    let src = (bf & 0xff) as usize;
                    if src >= ms { return None; }
                    cur = src;
                    if bt.contains(&pc) { return None; }
                    continue;
                }
                _ => return None,
            }
        }
        if bt.contains(&pc) { return None; }
    }
    None
}

fn loop_leaf_from_upval(closure: *mut LuaClosure, idx: usize) -> Option<(*mut Proto, Value)> {
    if closure.is_null() { return None; }
    unsafe {
        let uvp = *(&*closure).upvals.get(idx)?;
        if uvp.is_null() { return None; }
        let uv = *(*uvp).value_ptr;
        if tag_of(uv) != TAG_FUNCTION { return None; }
        let cp = payload(uv) as *mut u8;
        if cp.is_null() || (*(cp as *mut GcHeader)).kind != GcKind::Closure { return None; }
        let cl = cp as *mut LuaClosure;
        let lp = (&*cl).proto;
        if !lp.is_null() && inline_leaf_supported(&*lp) { Some((lp, uv)) } else { None }
    }
}

fn loop_upval_value(closure: *mut LuaClosure, idx: usize) -> Option<Value> {
    if closure.is_null() { return None; }
    unsafe {
        let uvp = *(&*closure).upvals.get(idx)?;
        if uvp.is_null() { return None; }
        let uv = *(*uvp).value_ptr;
        if tag_of(uv) == TAG_FUNCTION { Some(uv) } else { None }
    }
}

fn loop_hoist_tbl_ok(
    proto: &Proto,
    types: &[Vec<Ty>],
    branch_sources: &std::collections::HashMap<usize, Vec<usize>>,
    li: &LoopCacheInfo,
) -> bool {
    if li.tbl_regs.len() != 1 { return false; }
    let code = &proto.code;
    let tr = li.tbl_regs[0];
    let h = li.header;
    let b = li.backedge;
    if h >= b || b >= code.len() || types.len() < code.len() { return false; }
    if li.for_base.is_some() {
        let mut hg = false;
        let mut hs = false;
        for pc in h..=b {
            match opcode::opcode(code[pc]) {
                Op::GetTableRK => hg = true,
                Op::SetTableRK => hs = true,
                _ => {}
            }
        }
        if hg && hs { return false; }
    }
    for pc in h..=b {
        let ins = code[pc];
        let op = opcode::opcode(ins);
        let a = opcode::a(ins) as usize;
        let bf = opcode::b(ins);
        let cf = opcode::c(ins);
        match op {
            Op::Move | Op::LoadK | Op::LoadBool | Op::LoadNil | Op::Test | Op::Jmp
            | Op::ForLoop | Op::ForLoopStep1 => {}
            Op::GetTableRK => {
                if (bf & 0xff) as usize != tr { return false; }
                if cf & 0x100 != 0 && proto.constants.get(cf & 0xff)
                    .map(|&v| tag_of(v) == TAG_STRING).unwrap_or(false) { return false; }
            }
            Op::SetTableRK => {
                if a != tr { return false; }
                if bf & 0x100 != 0 && proto.constants.get(bf & 0xff)
                    .map(|&v| tag_of(v) == TAG_STRING).unwrap_or(false) { return false; }
            }
            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod => {
                if !ty_is_num(operand_ty(proto, &types[pc], bf))
                    || !ty_is_num(operand_ty(proto, &types[pc], cf)) { return false; }
            }
            Op::Eq | Op::Lt | Op::Le => {
                if !ty_is_num(operand_ty(proto, &types[pc], bf))
                    || !ty_is_num(operand_ty(proto, &types[pc], cf)) { return false; }
            }
            _ => return false,
        }
    }
    // No control-flow entry into the loop body from outside (header only from backedge).
    for (&t, srcs) in branch_sources.iter() {
        if t == h {
            if srcs.iter().any(|&s| {
                s != b && !(s + 1 == h && h > 0 && opcode::opcode(code[s]) == Op::ForPrep)
            }) { return false; }
        } else if t > h && t <= b {
            if srcs.iter().any(|&s| s < h || s > b) { return false; }
        }
    }
    true
}

fn loop_hoist_arr_ok(proto: &Proto, types: &[Vec<Ty>], li: &LoopCacheInfo) -> bool {
    if !li.hoist_tbl || li.tbl_regs.len() != 1 { return false; }
    let tr = li.tbl_regs[0];
    let code = &proto.code;
    if let Some(fb) = li.for_base {
        let mut has_get = false;
        let mut has_set = false;
        let mut has_test = false;
        for pc in li.header..=li.backedge {
            if pc >= code.len() { return false; }
            match opcode::opcode(code[pc]) {
                Op::GetTableRK => has_get = true,
                Op::SetTableRK => has_set = true,
                Op::Test => has_test = true,
                _ => {}
            }
        }
        if has_get && !has_set {
            // Read-only scan/filter loop over consecutive array indices.
            if !has_test { return false; }
            for pc in li.header..=li.backedge {
                let ins = code[pc];
                let op = opcode::opcode(ins);
                let bf = opcode::b(ins);
                let cf = opcode::c(ins);
                match op {
                    Op::Move | Op::LoadK | Op::LoadBool | Op::LoadNil | Op::Test
                    | Op::Jmp | Op::ForLoop | Op::ForLoopStep1 => {}
                    Op::GetTableRK => {
                        if (bf & 0xff) as usize != tr || cf & 0x100 != 0 { return false; }
                        let kr = (cf & 0xff) as usize;
                        if kr != fb + 4 { return false; }
                        if types.get(pc).and_then(|v| v.get(kr)).copied() != Some(Ty::Int) { return false; }
                    }
                    Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod => {
                        if !ty_is_num(operand_ty(proto, &types[pc], bf))
                            || !ty_is_num(operand_ty(proto, &types[pc], cf)) { return false; }
                    }
                    Op::Eq | Op::Lt | Op::Le => {
                        if !ty_is_num(operand_ty(proto, &types[pc], bf))
                            || !ty_is_num(operand_ty(proto, &types[pc], cf)) { return false; }
                    }
                    _ => return false,
                }
            }
            return true;
        }
        if has_get { return false; }
        // Only variable-step set loops (e.g. sparse sieve writes) use hoisted
        // array ptr/len; constant-step loops may grow the array and rely on the
        // generic inline append path.
        if preheader_const_num(proto, fb + 2, li.header.saturating_sub(1)).is_some() {
            return false;
        }
        for pc in li.header..=li.backedge {
            if pc >= code.len() { return false; }
            let ins = code[pc];
            let op = opcode::opcode(ins);
            let a = opcode::a(ins) as usize;
            let bf = opcode::b(ins);
            match op {
                Op::Move | Op::LoadK | Op::LoadBool | Op::LoadNil | Op::Jmp
                | Op::ForLoop | Op::ForLoopStep1 => {}
                Op::SetTableRK => {
                    if a != tr || bf & 0x100 != 0 { return false; }
                    let kr = (bf & 0xff) as usize;
                    if kr != fb + 4 { return false; }
                    if types.get(pc).and_then(|v| v.get(kr)).copied() != Some(Ty::Int) { return false; }
                }
                _ => return false,
            }
        }
        return true;
    }
    for pc in li.header..=li.backedge {
        if pc >= code.len() { return false; }
        let ins = code[pc];
        let op = opcode::opcode(ins);
        let a = opcode::a(ins) as usize;
        let bf = opcode::b(ins);
        let cf = opcode::c(ins);
        match op {
            Op::Move | Op::LoadK | Op::LoadBool | Op::LoadNil | Op::Test | Op::Jmp
            | Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Eq | Op::Lt | Op::Le => {}
            Op::GetTableRK => {
                if (bf & 0xff) as usize != tr || cf & 0x100 != 0 { return false; }
                let kr = (cf & 0xff) as usize;
                if !li.int_pins.iter().any(|&(r, _)| r == kr) { return false; }
            }
            Op::SetTableRK => {
                if a != tr || bf & 0x100 != 0 { return false; }
                let kr = (bf & 0xff) as usize;
                if !li.int_pins.iter().any(|&(r, _)| r == kr) { return false; }
            }
            _ => return false,
        }
    }
    true
}

fn loop_for_arr_ok(proto: &Proto, branch_sources: &std::collections::HashMap<usize, Vec<usize>>, li: &LoopCacheInfo) -> bool {
    if li.for_base.is_none() || !li.pin_int || li.tbl_regs.is_empty() || li.tbl_regs.len() > 2 { return false; }
    let fb = li.for_base.unwrap();
    let code = &proto.code;
    let h = li.header;
    let b = li.backedge;
    if h >= b || b >= code.len() { return false; }
    for pc in h..=b {
        let ins = code[pc];
        let op = opcode::opcode(ins);
        let a = opcode::a(ins) as usize;
        let bf = opcode::b(ins);
        let cf = opcode::c(ins);
        match op {
            Op::Move | Op::LoadK | Op::LoadBool | Op::LoadNil | Op::ForLoop | Op::Jmp => {}
            Op::GetTableRK => {
                if !li.tbl_regs.contains(&((bf & 0xff) as usize)) || cf & 0x100 != 0 { return false; }
                if (cf & 0xff) as usize != fb + 4 { return false; }
            }
            Op::SetTableRK => {
                if !li.tbl_regs.contains(&a) || bf & 0x100 != 0 { return false; }
                if (bf & 0xff) as usize != fb + 4 { return false; }
            }
            _ => return false,
        }
    }
    for (&t, srcs) in branch_sources.iter() {
        if t >= h && t <= b {
            let bad = srcs.iter().any(|&s| {
                if s >= h && s <= b { return false; }
                !(t == h && s == h.saturating_sub(1))
            });
            if bad { return false; }
        }
    }
    true
}

fn preheader_const_int(
    proto: &Proto,
    branch_targets: &std::collections::HashSet<usize>,
    branch_sources: &std::collections::HashMap<usize, Vec<usize>>,
    li: &LoopCacheInfo,
    reg: usize,
) -> Option<(u64, i64)> {
    if li.for_base.is_some() || li.header == 0 { return None; }
    if let Some(srcs) = branch_sources.get(&li.header) {
        if srcs.iter().any(|&s| s != li.backedge) { return None; }
    }
    let code = &proto.code;
    let mut q = li.header;
    while q > 0 {
        q -= 1;
        let ins = code[q];
        if ins_writes_reg(code, q, reg) {
            if opcode::opcode(ins) != Op::LoadK { return None; }
            if opcode::a(ins) as usize != reg { return None; }
            let kidx = ((ins >> 14) & 0x3ffff) as usize;
            let kv = *proto.constants.get(kidx)?;
            if is_tagged(kv) { return None; }
            let x = as_number(kv)?;
            if x.fract() != 0.0 || x.abs() >= 4.503_599_627_370_496e15 { return None; }
            return Some((kv, x as i64));
        }
        // An entry point between the constant load and the header could skip it.
        if branch_targets.contains(&q) { return None; }
        let op = opcode::opcode(ins);
        match op {
            Op::Move | Op::LoadK | Op::LoadNil | Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Unm
            | Op::GetTableRK | Op::GetUpVal | Op::SetTableRK | Op::SetUpVal | Op::NewTable => {}
            _ => return None,
        }
    }
    None
}

fn compute_loop_cache_infos(proto: &Proto, closure: *mut LuaClosure, types: &[Vec<Ty>], live_in: &[Vec<u64>], call_kinds: &[Option<CallKind>], inv_tables: &std::collections::HashMap<usize, (u32, u32, u32)>) -> Vec<LoopCacheInfo> {
    let code = &proto.code;
    let n = code.len();
    let ms = proto.max_stack.max(1);
    let mut out: Vec<LoopCacheInfo> = Vec::new();
    for b in 0..n {
        let bins = code[b];
        if opcode::opcode(bins) != Op::Jmp { continue; }
        let target = (b as i32 + 1 + opcode::sbx(bins)).max(0) as usize;
        if target >= b { continue; }
        let h = target;
        let mut nested = false;
        for j in (h + 1)..b {
            let ji = code[j];
            let jo = opcode::opcode(ji);
            if jo == Op::Jmp {
                let t = (j as i32 + 1 + opcode::sbx(ji)).max(0) as usize;
                if t >= h && t < j { nested = true; break; }
            }
        }
        if nested { if std::env::var_os("LUA514RS_CDBG").is_some() { eprintln!("LOOPREJ nested h={} b={}", h, b); } continue; }
        let mut written = vec![false; ms];
        let mut hidden = vec![false; ms];
        let mut leaves: Vec<Option<(*mut Proto, Value)>> = vec![None; ms];
        let mut valid = true;
        let mut forloop_pc: Option<usize> = None;
        let mut for_base: Option<usize> = None;
        let mut tbl_regs: Vec<usize> = Vec::new();
        let mut tbl_ok = true;
        let mut saw_test = false;
        let mut saw_internal_jmp = false;
        let mut guv_sites: Vec<(usize, usize, usize)> = Vec::new();
        for pc in h..=b {
            let ins = code[pc];
            let op = opcode::opcode(ins);
            let a = opcode::a(ins);
            let bf = opcode::b(ins);
            let cf = opcode::c(ins);
            match op {
                Op::Move => {
                    if bf & 0x100 == 0 {
                        let br = bf & 0xff;
                        leaves[a] = if a < ms && br < ms { leaves[br] } else { None };
                    } else if a < ms {
                        leaves[a] = None;
                    }
                    if a < ms { written[a] = true; }
                }
                Op::LoadK => {
                    if a < ms { leaves[a] = None; written[a] = true; }
                }
                Op::LoadBool => {
                    if a < ms { leaves[a] = None; written[a] = true; }
                }
                Op::LoadNil => {
                    for r in a..=(a + bf).min(ms.saturating_sub(1)) {
                        leaves[r] = None; written[r] = true;
                    }
                }
                Op::GetUpVal => {
                    if a < ms {
                        leaves[a] = loop_leaf_from_upval(closure, bf as usize);
                        written[a] = true;
                    }
                    guv_sites.push((pc, a, bf as usize));
                }
                Op::GetTableRK => {
                    if a < ms { leaves[a] = None; written[a] = true; }
                    let tr = (bf & 0xff) as usize;
                    let key_is_str = cf & 0x100 != 0 && proto.constants.get(cf & 0xff)
                        .map(|&v| tag_of(v) == TAG_STRING).unwrap_or(false);
                    if key_is_str { tbl_ok = false; }
                    else if !tbl_regs.contains(&tr) { tbl_regs.push(tr); }
                }
                Op::SetTableRK => {
                    let key_is_str = bf & 0x100 != 0 && proto.constants.get(bf & 0xff)
                        .map(|&v| tag_of(v) == TAG_STRING).unwrap_or(false);
                    if key_is_str { tbl_ok = false; }
                    else if !tbl_regs.contains(&a) { tbl_regs.push(a); }
                }
                Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Unm => {
                    if a < ms { leaves[a] = None; written[a] = true; }
                    if op == Op::Unm { valid = false; break; }
                }
                Op::Call => {
                    if cf != 2 || bf < 2 || a >= ms { valid = false; break; }
                    match call_kinds.get(pc).copied().flatten() {
                        Some(CallKind::Leaf(lp, _)) => {
                            let leaf = unsafe { &*lp };
                            if (bf as usize) != leaf.param_count + 1 || !inline_leaf_supported(leaf) {
                                valid = false; break;
                            }
                        }
                        Some(CallKind::Sqrt(_)) => {
                            if bf != 2 { valid = false; break; }
                        }
                        None => { valid = false; break; }
                    }
                    leaves[a] = None;
                    written[a] = true;
                }
                Op::ForLoop => {
                    if forloop_pc.is_some() || pc + 1 != b { valid = false; break; }
                    forloop_pc = Some(pc);
                    for_base = Some(a);
                    if a + 3 < ms { hidden[a + 3] = true; written[a + 3] = true; }
                    if a + 4 < ms { hidden[a + 4] = true; written[a + 4] = true; }
                }
                Op::Test => { saw_test = true; }
                Op::Jmp => {
                    if pc != b {
                        saw_internal_jmp = true;
                        let t = (pc as i32 + 1 + opcode::sbx(ins)).max(0) as usize;
                        if !(t > pc && t <= b) { valid = false; break; }
                    }
                }
                _ => { valid = false; break; }
            }
        }
        if valid && (saw_test || saw_internal_jmp) {
            // Internal control flow is only supported for the read-only
            // variable-step numeric scan pattern used by sieve-style loops
            // (positive constant init, single array, key = for variable).
            let scan_ok = if let Some(fb) = for_base {
                tbl_ok && tbl_regs.len() == 1 && tbl_regs[0] < ms && !written[tbl_regs[0]]
                    && preheader_const_num(proto, fb, h.saturating_sub(1))
                        .map(|v| v >= 1.0).unwrap_or(false)
                    && (h..=b).all(|p| {
                        let ins = code[p];
                        match opcode::opcode(ins) {
                            Op::GetTableRK => {
                                opcode::b(ins) & 0x100 == 0
                                    && (opcode::b(ins) & 0xff) as usize == tbl_regs[0]
                                    && opcode::c(ins) & 0x100 == 0
                                    && (opcode::c(ins) & 0xff) as usize == fb + 4
                            }
                            Op::SetTableRK => false,
                            _ => true,
                        }
                    })
            } else { false };
            if !scan_ok { valid = false; }
        }
        if !valid { if std::env::var_os("LUA514RS_CDBG").is_some() { eprintln!("LOOPREJ scan h={} b={}", h, b); } continue; }
        if !tbl_ok || tbl_regs.len() > 2 || tbl_regs.iter().any(|&r| r >= ms || written[r]) {
            tbl_regs.clear();
        }
        let htypes = types.get(h).map(|v| v.as_slice()).unwrap_or(&[]);
        let mut phis: Vec<(usize, usize)> = Vec::new();
        for r in 0..ms {
            if !live_in.get(h).map(|lv| live_has(lv, r)).unwrap_or(true) { continue; }
            let rt = htypes.get(r).copied().unwrap_or(Ty::Unknown);
            if !(ty_is_num(rt) || rt == Ty::Unknown) { continue; }
            if !written[r] { continue; }
            if hidden[r] {
                let is_for_hidden = for_base.map(|fb| r == fb + 3 || r == fb + 4).unwrap_or(false);
                if !is_for_hidden { continue; }
            }
            if let Some(fb) = for_base {
                if r == fb + 4 {
                    if let Some(&(_, sl)) = phis.iter().find(|&&(pr, _)| pr == fb + 3) {
                        let vis_written = (h..=b).any(|pc| {
                            opcode::opcode(code[pc]) != Op::ForLoop && ins_writes_reg(&code, pc, fb + 4)
                        });
                        if !vis_written {
                            phis.push((r, sl));
                            continue;
                        }
                    }
                }
            }
            phis.push((r, phis.len()));
        }
        if (phis.is_empty() && tbl_regs.is_empty()) || phis.len() > 6 { if std::env::var_os("LUA514RS_CDBG").is_some() { eprintln!("LOOPREJ phis h={} b={} n={}", h, b, phis.len()); } continue; }
        let mut ok = true;
        for pc in h..=b {
            let ins = code[pc];
            let op = opcode::opcode(ins);
            let a = opcode::a(ins);
            let bf = opcode::b(ins);
            let cf = opcode::c(ins);
            let is_phi = |r: usize| phis.iter().any(|&(pr, _)| pr == r);
            match op {
                Op::Move if is_phi(a) => {
                    if bf & 0x100 != 0 { ok = false; }
                    let src = bf & 0xff;
                    let st = types.get(pc).and_then(|t| t.get(src)).copied().unwrap_or(Ty::Unknown);
                    if !ty_is_num(st) { ok = false; }
                }
                Op::LoadK if is_phi(a) => {
                    let kidx = ((ins >> 14) & 0x3ffff) as usize;
                    if !proto.constants.get(kidx).map(|&v| !is_tagged(v)).unwrap_or(false) { ok = false; }
                }
                Op::LoadBool if is_phi(a) => { ok = false; }
                Op::LoadNil => {
                    for r in a..=(a + bf).min(ms.saturating_sub(1)) { if is_phi(r) { ok = false; } }
                }
                Op::Add | Op::Sub | Op::Mul | Op::Div if is_phi(a) => {
                    let st = types.get(pc).map(|t| t.as_slice()).unwrap_or(&[]);
                    if !ty_is_num(operand_ty(proto, st, bf)) || !ty_is_num(operand_ty(proto, st, cf)) {
                        ok = false;
                    }
                }
                Op::Unm if is_phi(a) => { ok = false; }
                Op::GetTableRK => {
                    // Table base must be synced in stack; key may be a cached numeric phi.
                    if is_phi(a) { ok = false; }
                    if bf & 0x100 == 0 && is_phi(bf & 0xff) { ok = false; }
                }
                Op::SetTableRK => {
                    // Table base must be synced in stack; key/value phis are read from cache.
                    if is_phi(a) { ok = false; }
                }
                Op::Call => {
                    if is_phi(a) { ok = false; }
                }
                _ => {}
            }
            if !ok { break; }
        }
        if !ok { if std::env::var_os("LUA514RS_CDBG").is_some() { eprintln!("LOOPREJ val h={} b={} phis={:?}", h, b, phis); } continue; }
        let mut hoisted: Vec<LoopHoist> = Vec::new();
        for &(gpc, g, uv) in &guv_sites {
            if gpc + 2 > b { continue; }
            let mv = code[gpc + 1];
            if opcode::opcode(mv) != Op::Move { continue; }
            let mbf = opcode::b(mv);
            if mbf & 0x100 != 0 || (mbf & 0xff) != g { continue; }
            // Only hoist when the compiler's Move fusion would consume this Move.
            if live_in.get(gpc + 2).map(|lv| live_has(lv, g)).unwrap_or(true) { continue; }
            let dest = opcode::a(mv);
            let mut q = gpc + 2;
            let mut callpc: Option<usize> = None;
            let mut qok = true;
            while q <= b {
                let qi = code[q];
                let qop = opcode::opcode(qi);
                let qa = opcode::a(qi);
                let qbf = opcode::b(qi);
                let qcf = opcode::c(qi);
                if qop == Op::Call {
                    if qa == dest && qcf == 2 { callpc = Some(q); }
                    break;
                }
                match qop {
                    Op::Move => {
                        if qa == dest || (qbf & 0x100 == 0 && (qbf & 0xff) == dest) { qok = false; }
                    }
                    Op::LoadK | Op::LoadBool | Op::GetUpVal => {
                        if qa == dest { qok = false; }
                    }
                    Op::LoadNil => {
                        if dest >= qa && dest <= qa + qbf { qok = false; }
                    }
                    _ => { qok = false; }
                }
                if !qok { break; }
                q += 1;
            }
            if !qok { continue; }
            let cpc = match callpc { Some(x) => x, None => continue };
            let exp_fval = match call_kinds.get(cpc).copied().flatten() {
                Some(CallKind::Leaf(lp, fv)) => {
                    let (lp_uv, uv_fv) = match loop_leaf_from_upval(closure, uv) {
                        Some(x) => x,
                        None => continue,
                    };
                    if lp_uv != lp || uv_fv != fv { continue; }
                    let ci = code[cpc];
                    let leaf_ref = unsafe { &*lp };
                    if (opcode::b(ci) as usize) != leaf_ref.param_count + 1 { continue; }
                    fv
                }
                Some(CallKind::Sqrt(fv)) => {
                    if loop_upval_value(closure, uv) != Some(fv) { continue; }
                    fv
                }
                None => continue,
            };
            hoisted.push(LoopHoist { guv_pc: gpc, call_pc: cpc, upval_idx: uv, expected: exp_fval, dest });
        }
        let pos_step = for_base.map(|fb| preheader_const_num(proto, fb + 2, h.saturating_sub(1)).map(|v| v > 0.0).unwrap_or(false)).unwrap_or(false);
        let simple_for_tables = if let Some(fb) = for_base {
            let mut has_get = false;
            let mut has_set = false;
            let all_ok = !tbl_regs.is_empty() && tbl_regs.len() <= 2 && (h..=b).all(|p| {
                let ins = code[p];
                let op = opcode::opcode(ins);
                match op {
                    Op::Move | Op::LoadK | Op::LoadBool | Op::LoadNil | Op::ForLoop | Op::Jmp => true,
                    Op::GetTableRK => {
                        let cf = opcode::c(ins);
                        if cf & 0x100 != 0 || (cf & 0xff) as usize != fb + 4 { false }
                        else { has_get = true; true }
                    }
                    Op::SetTableRK => {
                        let bf = opcode::b(ins);
                        if bf & 0x100 != 0 || (bf & 0xff) as usize != fb + 4 { false }
                        else { has_set = true; true }
                    }
                    _ => false,
                }
            });
            all_ok && has_get && has_set
        } else { false };
        let shift_copy = if let Some(fb) = for_base {
            if tbl_regs.len() == 1 {
                let tr = tbl_regs[0];
                let mut add: Option<(usize, usize)> = None;
                let mut get: Option<(usize, usize, usize)> = None;
                let mut set: Option<(usize, usize)> = None;
                let mut ok = true;
                for p in h..=b {
                    let ins = code[p];
                    let op = opcode::opcode(ins);
                    match op {
                        Op::Move | Op::LoadK | Op::LoadBool | Op::LoadNil | Op::ForLoop | Op::Jmp => {}
                        Op::Add => {
                            if add.is_some() { ok = false; break; }
                            let a = opcode::a(ins) as usize;
                            let bf = opcode::b(ins);
                            let cf = opcode::c(ins);
                            let is_one = |f: usize| f & 0x100 != 0
                                && proto.constants.get(f & 0xff)
                                    .map(|&v| !is_tagged(v) && as_number(v) == Some(1.0)).unwrap_or(false);
                            let okp = (bf & 0x100 == 0 && (bf & 0xff) as usize == fb + 4 && is_one(cf))
                                || (cf & 0x100 == 0 && (cf & 0xff) as usize == fb + 4 && is_one(bf));
                            if !okp { ok = false; break; }
                            add = Some((p, a));
                        }
                        Op::GetTableRK => {
                            if get.is_some() { ok = false; break; }
                            let bf = opcode::b(ins);
                            let cf = opcode::c(ins);
                            if bf & 0x100 != 0 || (bf & 0xff) as usize != tr || cf & 0x100 != 0 {
                                ok = false; break;
                            }
                            get = Some((p, (cf & 0xff) as usize, opcode::a(ins) as usize));
                        }
                        Op::SetTableRK => {
                            if set.is_some() { ok = false; break; }
                            let bf = opcode::b(ins);
                            let cf = opcode::c(ins);
                            if opcode::a(ins) as usize != tr || bf & 0x100 != 0
                                || (bf & 0xff) as usize != fb + 4 || cf & 0x100 != 0 {
                                ok = false; break;
                            }
                            set = Some((p, (cf & 0xff) as usize));
                        }
                        _ => { ok = false; break; }
                    }
                }
                match (ok, add, get, set) {
                    (true, Some((_, ares)), Some((_, gkey, gva)), Some((_, sva))) => {
                        gkey == ares && gva == sva && gva != tr && gkey != tr
                            && gva != fb + 4 && gkey != fb + 4
                            && gkey < ms && gva < ms
                            && !(ares >= fb + 1 && ares <= fb + 4)
                    }
                    _ => false,
                }
            } else { false }
        } else { false };
        let mut inv_regs: Vec<usize> = Vec::new();
        let mut pin_int = false;
        let mut int_pure = false;
        if pos_step && for_base.is_some() {
            let mut inv_ok = true;
            let mut reads = vec![0u32; ms];
            let mut first = vec![usize::MAX; ms];
            for p in h..=b {
                let ins = code[p];
                let op = opcode::opcode(ins);
                let bf = opcode::b(ins);
                let cf = opcode::c(ins);
                let tp = types.get(p).map(|v| v.as_slice()).unwrap_or(&[]);
                let mut add_use = |r: usize| {
                    if r < ms {
                        reads[r] += 1;
                        if first[r] == usize::MAX { first[r] = p; }
                    }
                };
                match op {
                    Op::Move => {
                        if bf & 0x100 == 0 { add_use((bf & 0xff) as usize); }
                    }
                    Op::LoadK | Op::LoadBool | Op::LoadNil | Op::GetUpVal | Op::ForLoop => {}
                    Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod => {
                        let bt = operand_ty(proto, tp, bf);
                        let ct = operand_ty(proto, tp, cf);
                        if !(ty_is_num(bt) || bt == Ty::Unknown) || !(ty_is_num(ct) || ct == Ty::Unknown) {
                            inv_ok = false;
                        }
                        if bf & 0x100 == 0 { add_use((bf & 0xff) as usize); }
                        if cf & 0x100 == 0 { add_use((cf & 0xff) as usize); }
                    }
                    Op::Unm => {
                        let bt = operand_ty(proto, tp, bf);
                        if !(ty_is_num(bt) || bt == Ty::Unknown) { inv_ok = false; }
                        if bf & 0x100 == 0 { add_use((bf & 0xff) as usize); }
                    }
                    Op::GetTableRK => {
                        if bf & 0x100 == 0 { add_use((bf & 0xff) as usize); }
                        let key_str = if cf & 0x100 != 0 {
                            proto.constants.get(cf & 0xff).map(|&v| tag_of(v) == TAG_STRING).unwrap_or(false)
                        } else { false };
                        if key_str {
                            // String-key hot path uses cache slots/GPRs only.
                        } else if cf & 0x100 == 0 {
                            let kr = cf & 0xff;
                            let is_int_phi = phis.iter().any(|&(pr, _)| pr == kr)
                                && types.get(p).and_then(|v| v.get(kr)).copied().map(ty_is_num).unwrap_or(false);
                            if !is_int_phi && !(shift_copy && tbl_regs.len() == 1
                                && (bf & 0xff) as usize == tbl_regs[0])
                            {
                                inv_ok = false;
                            } else {
                                add_use(kr);
                            }
                        } else {
                            inv_ok = false;
                        }
                    }
                    Op::SetTableRK => {
                        let key_str = if bf & 0x100 != 0 {
                            proto.constants.get(bf & 0xff).map(|&v| tag_of(v) == TAG_STRING).unwrap_or(false)
                        } else { false };
                        if key_str {
                            if !ty_is_num(operand_ty(proto, tp, cf)) { inv_ok = false; }
                        } else if (simple_for_tables || (shift_copy && tbl_regs.len() == 1)) && bf & 0x100 == 0 {
                            let kr = (bf & 0xff) as usize;
                            let is_int_phi = phis.iter().any(|&(pr, _)| pr == kr)
                                && types.get(p).and_then(|v| v.get(kr)).copied().map(ty_is_num).unwrap_or(false);
                            if !is_int_phi { inv_ok = false; }
                        } else {
                            inv_ok = false;
                        }
                        if bf & 0x100 == 0 { add_use((bf & 0xff) as usize); }
                        if cf & 0x100 == 0 { add_use((cf & 0xff) as usize); }
                    }
                    Op::Call => {
                        let ck = call_kinds.get(p).copied().flatten();
                        let is_hoisted_sqrt = hoisted.iter().any(|hi| hi.call_pc == p
                            && matches!(ck, Some(CallKind::Sqrt(_))));
                        if matches!(ck, Some(CallKind::Leaf(..))) {
                            // Pure numeric leaf calls are inlined; slow/fallback
                            // paths deopt or preserve pinned regs, and inv_arr
                            // slots are reloaded after helper calls.
                        } else if !is_hoisted_sqrt || bf != 2 || cf != 2 {
                            inv_ok = false;
                        }
                    }
                    Op::Jmp => {
                        if p != b { inv_ok = false; }
                    }
                    _ => { inv_ok = false; }
                }
            }
            if inv_ok {
                if let Some(fb) = for_base {
                    let written_for = (h..=b).any(|p| opcode::opcode(code[p]) != Op::ForLoop
                        && (ins_writes_reg(&code, p, fb + 4) || ins_writes_reg(&code, p, fb + 3)));
                    let has_vis_phi = phis.iter().any(|&(r, _)| r == fb + 4);
                    let idx_int = types.get(h).and_then(|v| v.get(fb + 4)).copied() == Some(Ty::Int);
                    let step_one = preheader_const_num(proto, fb + 2, h.saturating_sub(1)) == Some(1.0);
                    let inv_tables_ok = !tbl_regs.is_empty() && tbl_regs.iter().all(|r| inv_tables.contains_key(r))
                        && (h..=b).all(|p| {
                            let ins = code[p];
                            match opcode::opcode(ins) {
                                Op::GetTableRK => inv_tables.contains_key(&((opcode::b(ins) & 0xff) as usize)),
                                Op::SetTableRK => inv_tables.contains_key(&(opcode::a(ins) as usize)),
                                _ => true,
                            }
                        });
                    if !written_for && has_vis_phi
                        && (tbl_regs.is_empty() || simple_for_tables || inv_tables_ok || shift_copy) && idx_int && step_one {
                        pin_int = true;
                        int_pure = tbl_regs.is_empty();
                    }
                }
                let mut cands: Vec<(u32, usize, usize)> = Vec::new();
                for r in 0..ms {
                    if reads[r] == 0 { continue; }
                    if (h..=b).any(|p| ins_writes_reg(code, p, r)) { continue; }
                    let rt = types.get(h).and_then(|v| v.get(r)).copied().unwrap_or(Ty::Unknown);
                    if !ty_is_num(rt) { continue; }
                    if phis.iter().any(|&(pr, _)| pr == r) { continue; }
                    cands.push((reads[r], first[r], r));
                }
                cands.sort_by(|x, y| y.0.cmp(&x.0).then(x.1.cmp(&y.1)));
                for (_, _, r) in cands.into_iter().take(4) {
                    inv_regs.push(r);
                }
            }
        }
        let mut pre_moves: Vec<(usize, usize, usize)> = Vec::new();
        for p in h..=b {
            let ins = code[p];
            if opcode::opcode(ins) != Op::Move || (opcode::b(ins) & 0x100) != 0 { continue; }
            let a = opcode::a(ins) as usize;
            let sreg = (opcode::b(ins) & 0xff) as usize;
            if a == sreg || a >= ms || sreg >= ms { continue; }
            if let Some(fb) = for_base { if a >= fb && a <= fb + 4 { continue; } }
            if phis.iter().any(|&(r, _)| r == a || r == sreg) { continue; }
            let st = types.get(h).and_then(|v| v.get(sreg)).copied().unwrap_or(Ty::Unknown);
            if ty_is_num(st) { continue; }
            if (h..=b).any(|q| ins_writes_reg(code, q, sreg)) { continue; }
            if (h..=b).any(|q| q != p && ins_writes_reg(code, q, a)) { continue; }
            let exit_pc = (b + 1).min(code.len());
            if live_in.get(exit_pc).map(|lv| live_has(lv, a)).unwrap_or(true) { continue; }
            pre_moves.push((p, a, sreg));
        }
        out.push(LoopCacheInfo { header: h, backedge: b, phis, tbl_regs, hoisted, int_phis: Vec::new(), for_base, pos_step, inv_regs, pin_int, int_pins: Vec::new(), hoist_tbl: false, hoist_arr: false, for_arr: false, shift_arr: false, leaf_pre_consts: Vec::new(), leaf_call_pc: None, inv_pin: None, int_for_var_step: false, swap_no_bounds: false, swap_high_gpr: None, int_pin_no_double: false, pre_cancel: None, pre_moves, int_pure });
    }
    // Second pass: general loops (with internal branches/comparisons) that are
    // safe for carrying table-pointer guards only (no XMM cache phis).
    let chosen: std::collections::HashSet<(usize, usize)> = out.iter().map(|li| (li.header, li.backedge)).collect();
    for b in 0..n {
        let bins = code[b];
        if opcode::opcode(bins) != Op::Jmp { continue; }
        let target = (b as i32 + 1 + opcode::sbx(bins)).max(0) as usize;
        if target >= b { continue; }
        let h = target;
        if chosen.contains(&(h, b)) { continue; }
        let mut nested = false;
        for j in (h + 1)..b {
            let ji = code[j];
            if opcode::opcode(ji) == Op::Jmp {
                let t = (j as i32 + 1 + opcode::sbx(ji)).max(0) as usize;
                if t >= h && t < j { nested = true; break; }
            }
        }
        if nested { continue; }
        let mut fused_ranges: Vec<(usize, usize)> = Vec::new();
        for p in h..=b {
            if matches!(opcode::opcode(code[p]), Op::Eq | Op::Lt | Op::Le) {
                if let Some((after_p, _, _)) = branch_fusion_target(p, code, live_in, &fused_ranges) {
                    if after_p > p && after_p <= b { fused_ranges.push((p, after_p)); }
                }
            }
        }
        let in_fused = |pc: usize| fused_ranges.iter().any(|&(a, e)| pc >= a && pc < e);
        let mut tbl_regs: Vec<usize> = Vec::new();
        let mut ok = true;
        for pc in h..=b {
            let ins = code[pc];
            let op = opcode::opcode(ins);
            let a = opcode::a(ins);
            let bf = opcode::b(ins);
            let cf = opcode::c(ins);
            match op {
                Op::Move | Op::LoadK | Op::LoadBool | Op::LoadNil | Op::Add | Op::Sub
                | Op::Mul | Op::Div | Op::Eq | Op::Lt | Op::Le | Op::Test => {}
                Op::Jmp => {
                    if pc != b && !in_fused(pc) {
                        let t = (pc as i32 + 1 + opcode::sbx(ins)).max(0) as usize;
                        if t <= b { ok = false; break; }
                    }
                }
                Op::GetTableRK => {
                    let key_is_str = cf & 0x100 != 0 && proto.constants.get(cf & 0xff)
                        .map(|&v| tag_of(v) == TAG_STRING).unwrap_or(false);
                    if key_is_str { ok = false; break; }
                    let tr = (bf & 0xff) as usize;
                    if !tbl_regs.contains(&tr) { tbl_regs.push(tr); }
                }
                Op::SetTableRK => {
                    let key_is_str = bf & 0x100 != 0 && proto.constants.get(bf & 0xff)
                        .map(|&v| tag_of(v) == TAG_STRING).unwrap_or(false);
                    if key_is_str { ok = false; break; }
                    if !tbl_regs.contains(&a) { tbl_regs.push(a); }
                }
                _ => { ok = false; break; }
            }
        }
        if !ok || tbl_regs.len() > 2 { continue; }
        for pc in h..=b {
            for &tr in &tbl_regs {
                if ins_writes_reg(&code, pc, tr) { ok = false; break; }
            }
            if !ok { break; }
        }
        if !ok { continue; }
        // General loops may carry numeric XMM phis when the loop header is a
        // fused comparison and the body is straight-line up to the backedge.
        let mut phis: Vec<(usize, usize)> = Vec::new();
        if matches!(opcode::opcode(code[h]), Op::Eq | Op::Lt | Op::Le) {
            let mut fused_hdr: Option<(usize, usize)> = None;
            if let Some((after_h, target_h, _)) = branch_fusion_target(h, code, live_in, &[]) {
                if after_h > h && after_h <= b && target_h > b {
                    let mut body_ok = true;
                    let mut p = after_h;
                    while p <= b {
                        let pi = code[p];
                        let po = opcode::opcode(pi);
                        if p == b {
                            if po != Op::Jmp || (p as i32 + 1 + opcode::sbx(pi)).max(0) as usize != h {
                                body_ok = false;
                            }
                            p += 1;
                            continue;
                        }
                        if matches!(po, Op::Eq | Op::Lt | Op::Le) {
                            match branch_fusion_target(p, code, live_in, &fused_ranges) {
                                Some((after_p, target_p, _)) if after_p > p && after_p <= b && target_p > b => {
                                    p = after_p;
                                    continue;
                                }
                                _ => { body_ok = false; break; }
                            }
                        }
                        if matches!(po, Op::Test | Op::LoadBool) { body_ok = false; break; }
                        if po == Op::Jmp {
                            let t = (p as i32 + 1 + opcode::sbx(pi)).max(0) as usize;
                            if t <= b { body_ok = false; break; }
                        } else if !matches!(po, Op::Move | Op::LoadK | Op::LoadNil
                            | Op::Add | Op::Sub | Op::Mul | Op::Div | Op::GetTableRK | Op::SetTableRK) {
                            body_ok = false; break;
                        }
                        p += 1;
                    }
                    if body_ok { fused_hdr = Some((after_h, target_h)); }
                }
            }
            if std::env::var_os("LUA514RS_CDBG").is_some() {
                eprintln!("GENFUSED h={} fused={:?} after_structure", h, fused_hdr);
            }
            if fused_hdr.is_some() {
                let htypes = types.get(h).map(|v| v.as_slice()).unwrap_or(&[]);
                for r in 0..ms {
                    if !live_in.get(h).map(|lv| live_has(lv, r)).unwrap_or(true) { continue; }
                    let rt = htypes.get(r).copied().unwrap_or(Ty::Unknown);
                    if !(ty_is_num(rt) || rt == Ty::Unknown) { continue; }
                    let mut wr = false;
                    for p in h..=b {
                        if ins_writes_reg(&code, p, r) { wr = true; break; }
                    }
                    if wr { phis.push((r, phis.len())); }
                }
                if phis.len() > 6 {
                    phis.clear();
                } else if !phis.is_empty() {
                    let mut pok = true;
                    for pc in h..=b {
                        let ins = code[pc];
                        let op = opcode::opcode(ins);
                        let a = opcode::a(ins);
                        let bf = opcode::b(ins);
                        let cf = opcode::c(ins);
                        let is_phi = |r: usize| phis.iter().any(|&(pr, _)| pr == r);
                        match op {
                            Op::Move if is_phi(a) => {
                                if bf & 0x100 != 0 { pok = false; }
                                let src = bf & 0xff;
                                let st = types.get(pc).and_then(|t| t.get(src)).copied().unwrap_or(Ty::Unknown);
                                if !ty_is_num(st) { pok = false; }
                            }
                            Op::LoadK if is_phi(a) => {
                                let kidx = ((ins >> 14) & 0x3ffff) as usize;
                                if !proto.constants.get(kidx).map(|&v| !is_tagged(v)).unwrap_or(false) { pok = false; }
                            }
                            Op::Add | Op::Sub | Op::Mul | Op::Div if is_phi(a) => {
                                let st = types.get(pc).map(|t| t.as_slice()).unwrap_or(&[]);
                                if !ty_is_num(operand_ty(proto, st, bf)) || !ty_is_num(operand_ty(proto, st, cf)) {
                                    pok = false;
                                }
                            }
                            Op::GetTableRK => {
                                if is_phi(a) { pok = false; }
                            }
                            Op::SetTableRK => {}
                            _ => {}
                        }
                        if !pok { break; }
                    }
                    if !pok { phis.clear(); }
                }
            }
        }
        if phis.is_empty() && tbl_regs.is_empty() { continue; }
        if phis.len() > 6 { continue; }
        let mut int_phis: Vec<usize> = Vec::new();
        if phis.len() >= 2 && opcode::opcode(code[h]) == Op::Lt {
            let hi = code[h];
            let hbf = opcode::b(hi);
            let hcf = opcode::c(hi);
            if hbf & 0x100 == 0 && hcf & 0x100 == 0 {
                let r1 = (hbf & 0xff) as usize;
                let r2 = (hcf & 0xff) as usize;
                let in_phis = |r: usize| phis.iter().any(|&(pr, _)| pr == r);
                let const_step = |field: usize| -> Option<i32> {
                    if field & 0x100 == 0 { return None; }
                    let kv = *proto.constants.get(field & 0xff)?;
                    if is_tagged(kv) { return None; }
                    let x = as_number(kv)?;
                    if x.fract() == 0.0 && x.abs() <= 1.0e9 { Some(x as i32) } else { None }
                };
                let step_ok = |r: usize, want: i32| -> bool {
                    let writes: Vec<usize> = (h..=b).filter(|&p| ins_writes_reg(&code, p, r)).collect();
                    if writes.len() != 1 { return false; }
                    let p = writes[0];
                    if p < h + 1 { return false; }
                    let ins = code[p];
                    let op = opcode::opcode(ins);
                    let mut got: Option<i32> = None;
                    if op == Op::Move && opcode::a(ins) == r {
                        let mbf = opcode::b(ins);
                        if mbf & 0x100 != 0 { return false; }
                        let src = (mbf & 0xff) as usize;
                        let pi = code[p - 1];
                        let pop = opcode::opcode(pi);
                        if opcode::a(pi) != src { return false; }
                        let bf = opcode::b(pi);
                        let cf = opcode::c(pi);
                        if pop == Op::Add {
                            if bf & 0x100 == 0 && (bf & 0xff) as usize == r {
                                got = const_step(cf);
                            } else if cf & 0x100 == 0 && (cf & 0xff) as usize == r {
                                got = const_step(bf);
                            }
                        } else if pop == Op::Sub {
                            if bf & 0x100 == 0 && (bf & 0xff) as usize == r {
                                got = const_step(cf).map(|k| -k);
                            }
                        }
                    } else if op == Op::Add || op == Op::Sub {
                        if opcode::a(ins) != r { return false; }
                        let bf = opcode::b(ins);
                        let cf = opcode::c(ins);
                        if op == Op::Add {
                            if bf & 0x100 == 0 && (bf & 0xff) as usize == r {
                                got = const_step(cf);
                            } else if cf & 0x100 == 0 && (cf & 0xff) as usize == r {
                                got = const_step(bf);
                            }
                        } else if bf & 0x100 == 0 && (bf & 0xff) as usize == r {
                            got = const_step(cf).map(|k| -k);
                        }
                    }
                    got == Some(want)
                };
                if r1 != r2 && in_phis(r1) && in_phis(r2) && step_ok(r1, 1) && step_ok(r2, -1) {
                    let htypes = types.get(h).map(|v| v.as_slice()).unwrap_or(&[]);
                    if htypes.get(r1).copied() != Some(Ty::Int) { int_phis.push(r1); }
                    if htypes.get(r2).copied() != Some(Ty::Int) { int_phis.push(r2); }
                }
            }
        }
        if std::env::var_os("LUA514RS_CDBG").is_some() {
            eprintln!("GEN h={} b={} phis={:?} int={:?} tbl={:?}", h, b, phis, int_phis, tbl_regs);
        }
        let mut int_pins: Vec<(usize, u8)> = Vec::new();
        {
            let const_int = |field: usize| -> Option<i64> {
                if field & 0x100 == 0 { return None; }
                let kv = *proto.constants.get(field & 0xff)?;
                if is_tagged(kv) { return None; }
                let x = as_number(kv)?;
                if x.fract() == 0.0 && x.abs() <= 1.0e9 { Some(x as i64) } else { None }
            };
            let step_pat = |p: usize, r: usize, code: &[u32]| -> bool {
                let ins = code[p];
                let op = opcode::opcode(ins);
                let a = opcode::a(ins);
                let bf = opcode::b(ins);
                let cf = opcode::c(ins);
                match op {
                    Op::Move => {
                        if a != r { return true; }
                        if bf & 0x100 == 0 && (bf & 0xff) as usize == r { return true; }
                        if bf & 0x100 != 0 || p == 0 { return false; }
                        let src = (bf & 0xff) as usize;
                        let pi = code[p - 1];
                        if opcode::a(pi) != src { return false; }
                        let pbf = opcode::b(pi);
                        let pcf = opcode::c(pi);
                        match opcode::opcode(pi) {
                            Op::Add => (pbf & 0x100 == 0 && (pbf & 0xff) as usize == r && const_int(pcf).is_some())
                                || (pcf & 0x100 == 0 && (pcf & 0xff) as usize == r && const_int(pbf).is_some()),
                            Op::Sub => pbf & 0x100 == 0 && (pbf & 0xff) as usize == r && const_int(pcf).is_some(),
                            _ => false,
                        }
                    }
                    Op::Add => a == r && ((bf & 0x100 == 0 && (bf & 0xff) as usize == r && const_int(cf).is_some())
                        || (cf & 0x100 == 0 && (cf & 0xff) as usize == r && const_int(bf).is_some())),
                    Op::Sub => a == r && bf & 0x100 == 0 && (bf & 0xff) as usize == r && const_int(cf).is_some(),
                    _ => false,
                }
            };
            let mut ok = tbl_regs.len() <= 1;
            let mut internal_jumps: Vec<(usize, usize)> = Vec::new();
            if ok {
                for p in h..=b {
                    let ins = code[p];
                    let op = opcode::opcode(ins);
                    let bf = opcode::b(ins);
                    match op {
                        Op::Move | Op::LoadK | Op::LoadNil | Op::LoadBool | Op::GetUpVal
                        | Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Unm
                        | Op::Eq | Op::Lt | Op::Le | Op::Test => {}
                        Op::GetTableRK => {
                            let cf2 = opcode::c(ins);
                            if cf2 & 0x100 != 0 && proto.constants.get(cf2 & 0xff).map(|&v| tag_of(v) == TAG_STRING).unwrap_or(false) { ok = false; break; }
                        }
                        Op::SetTableRK => {
                            if bf & 0x100 != 0 && proto.constants.get(bf & 0xff).map(|&v| tag_of(v) == TAG_STRING).unwrap_or(false) { ok = false; break; }
                        }
                        Op::Jmp => {
                            if p != b {
                                let t = (p as i32 + 1 + opcode::sbx(ins)).max(0) as usize;
                                if t <= h || t <= p { ok = false; break; }
                                // Forward short-circuit jumps inside the body
                                // are allowed provided they cannot skip a phi step
                                // (checked against the earliest pinned-phi write).
                                if t <= b { internal_jumps.push((p, t)); }
                            }
                        }
                        _ => { ok = false; break; }
                    }
                }
            }
            if ok {
                let htypes = types.get(h).map(|v| v.as_slice()).unwrap_or(&[]);
                let gprs = [RSI, R11];
                let max_jump_target = internal_jumps.iter().map(|&(_, t)| t).max().unwrap_or(0);
                // Only pin integer phis that are compared against another phi
                // in GPRs (avoids a useless GP increment for numeric counters).
                let mut cmp_phi_use = vec![false; ms];
                for p in h..=b {
                    let ins = code[p];
                    if matches!(opcode::opcode(ins), Op::Lt | Op::Le | Op::Eq) {
                        let bf = opcode::b(ins);
                        let cf = opcode::c(ins);
                        if bf & 0x100 == 0 && cf & 0x100 == 0 {
                            let r1 = (bf & 0xff) as usize;
                            let r2 = (cf & 0xff) as usize;
                            if r1 != r2
                                && phis.iter().any(|&(pr, _)| pr == r1)
                                && phis.iter().any(|&(pr, _)| pr == r2)
                            {
                                cmp_phi_use[r1] = true;
                                cmp_phi_use[r2] = true;
                            }
                        }
                    }
                }
                for &(r, _) in &phis {
                    if !cmp_phi_use.get(r).copied().unwrap_or(false) { continue; }
                    let rt = htypes.get(r).copied().unwrap_or(Ty::Unknown);
                    if rt != Ty::Int && !int_phis.contains(&r) { continue; }
                    let mut good = true;
                    let mut min_write = usize::MAX;
                    for p in h..=b {
                        if ins_writes_reg(&code, p, r) {
                            if p < min_write { min_write = p; }
                            if !step_pat(p, r, &code) { good = false; break; }
                        }
                    }
                    if good && !internal_jumps.is_empty() && max_jump_target > min_write {
                        good = false;
                    }
                    if good && int_pins.len() < 2 {
                        let g = gprs[int_pins.len()];
                        int_pins.push((r, g));
                    }
                }
            }
        }
        let mut inv_regs: Vec<usize> = Vec::new();
        if !phis.is_empty() && tbl_regs.is_empty() {
            let mut inv_ok = true;
            let mut fused_spans: Vec<(usize, usize)> = Vec::new();
            for p in h..=b {
                if fused_spans.iter().any(|&(a0, e0)| p >= a0 && p < e0) { continue; }
                if matches!(opcode::opcode(code[p]), Op::Eq | Op::Lt | Op::Le) {
                    match branch_fusion_target(p, code, live_in, &fused_spans) {
                        Some((after_p, _tgt, _)) if after_p > p && after_p <= b => fused_spans.push((p, after_p)),
                        _ => { inv_ok = false; break; }
                    }
                }
            }
            let mut reads = vec![0u32; ms];
            let mut ar_reads = vec![0u32; ms];
            let mut first = vec![usize::MAX; ms];
            let nconsts = proto.constants.len();
            let mut creads = vec![0u32; nconsts];
            let mut car_reads = vec![0u32; nconsts];
            let mut cfirst = vec![usize::MAX; nconsts];
            if inv_ok {
                let mut p = h;
                while p <= b {
                    if let Some(&(a0, e0)) = fused_spans.iter().find(|&&(a0, e0)| p > a0 && p < e0) {
                        let _ = a0;
                        p = e0;
                        continue;
                    }
                    let ins = code[p];
                    let op = opcode::opcode(ins);
                    let bf = opcode::b(ins);
                    let cf = opcode::c(ins);
                    let tp = types.get(p).map(|v| v.as_slice()).unwrap_or(&[]);
                    let mut note = |f: usize, ar: bool| {
                        if f & 0x100 != 0 {
                            let k = f & 0xff;
                            if k < nconsts && !is_tagged(proto.constants[k]) {
                                creads[k] += 1;
                                if ar { car_reads[k] += 1; }
                                if cfirst[k] == usize::MAX { cfirst[k] = p; }
                            }
                        } else {
                            let r = f & 0xff;
                            if r < ms {
                                reads[r] += 1;
                                if ar { ar_reads[r] += 1; }
                                if first[r] == usize::MAX { first[r] = p; }
                            }
                        }
                    };
                    match op {
                        Op::Move => {
                            if bf & 0x100 == 0 { note(bf, false); }
                        }
                        Op::LoadK | Op::LoadNil => {}
                        Op::Add | Op::Sub | Op::Mul | Op::Div => {
                            if !ty_is_num(operand_ty(proto, tp, bf)) || !ty_is_num(operand_ty(proto, tp, cf)) {
                                inv_ok = false; break;
                            }
                            note(bf, true);
                            note(cf, true);
                        }
                        Op::Unm => {
                            if !ty_is_num(operand_ty(proto, tp, bf)) { inv_ok = false; break; }
                            note(bf, true);
                        }
                        Op::Eq | Op::Lt | Op::Le => {
                            if let Some(&(a0, e0)) = fused_spans.iter().find(|&&(a0, _)| p == a0) {
                                let _ = a0;
                                note(bf, false);
                                note(cf, false);
                                p = e0;
                                continue;
                            } else {
                                inv_ok = false; break;
                            }
                        }
                        Op::Jmp => {
                            if p != b { inv_ok = false; break; }
                        }
                        _ => { inv_ok = false; break; }
                    }
                    p += 1;
                }
            }
            if inv_ok {
                let mut cands: Vec<(u32, u32, usize, usize)> = Vec::new();
                for r in 0..ms {
                    if reads[r] == 0 { continue; }
                    if (h..=b).any(|p| ins_writes_reg(code, p, r)) { continue; }
                    let rt = types.get(h).and_then(|v| v.get(r)).copied().unwrap_or(Ty::Unknown);
                    if !ty_is_num(rt) { continue; }
                    if phis.iter().any(|&(pr, _)| pr == r) { continue; }
                    cands.push((ar_reads[r], reads[r], first[r], r));
                }
                for k in 0..nconsts {
                    if creads[k] == 0 { continue; }
                    cands.push((car_reads[k], creads[k], cfirst[k], INV_CONST_FLAG | k));
                }
                cands.sort_by(|x, y| y.0.cmp(&x.0).then(y.1.cmp(&x.1)).then(x.2.cmp(&y.2)));
                for (_, _, _, r) in cands.into_iter().take(6) {
                    inv_regs.push(r);
                }
            }
        }
        out.push(LoopCacheInfo { header: h, backedge: b, phis, tbl_regs, hoisted: Vec::new(), int_phis, for_base: None, pos_step: false, inv_regs, pin_int: false, int_pins, hoist_tbl: false, hoist_arr: false, for_arr: false, shift_arr: false, leaf_pre_consts: Vec::new(), leaf_call_pc: None, inv_pin: None, int_for_var_step: false, swap_no_bounds: false, swap_high_gpr: None, int_pin_no_double: false, pre_cancel: None, pre_moves: Vec::new(), int_pure: false });
    }
    out
}

/// Decide whether an optimistic numeric string-field Get can leave its value
/// unloaded in `[R9 + disp32]` until a nearby straight-line arithmetic op
/// consumes it as a memory operand.
fn can_defer_field_load(
    proto: &Proto,
    pc: usize,
    field_reg: usize,
    tr: usize,
    ci: usize,
    code: &[crate::opcode::Instr],
    branch_targets: &std::collections::HashSet<usize>,
    live_in: &[Vec<u64>],
    types: &[Vec<Ty>],
) -> bool {
    // Do not defer if another Get of the same field occurs in this straight-line
    // block; CSE would otherwise expect the first Get's slot to be loaded.
    let mut q = pc + 1;
    while q < code.len() {
        if branch_targets.contains(&q) { break; }
        let ins = code[q];
        let op = opcode::opcode(ins);
        let aq = opcode::a(ins) as usize;
        let bq = opcode::b(ins);
        let cq = opcode::c(ins);
        if matches!(op, Op::Return | Op::TailCall | Op::Jmp | Op::ForPrep | Op::ForLoop | Op::ForLoopStep1
            | Op::TForLoop | Op::Call | Op::Eq | Op::Lt | Op::Le | Op::Test | Op::LoadBool
            | Op::SetTable | Op::SetTableRK | Op::SetTableUp) { break; }
        if op != Op::GetTableRK && ins_writes_reg(code, q, tr) { break; }
        if op == Op::GetTableRK && bq & 0x100 == 0 && (bq & 0xff) as usize == tr {
            if cq & 0x100 != 0 && (cq & 0xff) as usize == ci { return false; }
        }
        if aq == tr { break; }
        q += 1;
    }
    // Find the first use of the field register in the following straight-line ops.
    let mut q = pc + 1;
    let mut steps = 0usize;
    while q < code.len() && steps < 8 {
        if branch_targets.contains(&q) { return false; }
        let ins = code[q];
        let op = opcode::opcode(ins);
        let aq = opcode::a(ins) as usize;
        let bq = opcode::b(ins);
        let cq = opcode::c(ins);
        if !matches!(op, Op::Add | Op::Sub | Op::Mul | Op::Div) { return false; }
        let tys = types.get(q).map(|v| v.as_slice()).unwrap_or(&[]);
        let bt = operand_ty(proto, tys, bq);
        let ct = operand_ty(proto, tys, cq);
        if !ty_is_num(bt) || !ty_is_num(ct) { return false; }
        if move_fusion_target(q, aq, code, branch_targets, live_in).is_some() { return false; }
        let uses = |f: usize| f & 0x100 == 0 && (f & 0xff) as usize == field_reg;
        let bf = uses(bq);
        let cf = uses(cq);
        if bf || cf {
            if bf && cf { return false; }
            if bf && !matches!(op, Op::Add | Op::Mul) { return false; }
            let after = live_in.get(q + 1);
            let dead = after.map(|lv| !live_has(lv, field_reg)).unwrap_or(true);
            return dead;
        }
        if aq == field_reg || aq == tr { return false; }
        q += 1;
        steps += 1;
    }
    false
}

fn result_used_in_num_arith(proto: &Proto, pc0: usize, r0: usize) -> bool {
    let code = &proto.code;
    for p in (pc0 + 1)..code.len() {
        let ip = code[p];
        let op = opcode::opcode(ip);
        if matches!(op, Op::Return | Op::TailCall) { break; }
        let ba = opcode::a(ip) as usize;
        let bb = opcode::b(ip);
        let cc = opcode::c(ip);
        let uses_r = |f: usize| (f & 0x100 == 0) && (f & 0xff) == r0;
        let num_use = match op {
            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod => uses_r(bb) || uses_r(cc),
            Op::Unm => uses_r(bb),
            _ => false,
        };
        if num_use { return true; }
        let writes_r = match op {
            Op::Move | Op::LoadK | Op::LoadBool | Op::Unm | Op::Not | Op::Len
            | Op::NewTable | Op::GetGlobal | Op::GetTable | Op::GetTableRK
            | Op::GetTableUp | Op::GetUpVal | Op::Call | Op::TestSet => ba == r0,
            Op::LoadNil => r0 >= ba && r0 <= ba + bb,
            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod | Op::Pow
            | Op::Concat | Op::Closure => ba == r0,
            _ => false,
        };
        if writes_r { break; }
    }
    false
}

fn compile_proto(proto: &Proto, observed: &[Value], closure: *mut LuaClosure) -> Option<(Vec<u8>, bool, usize)> {
    let code = &proto.code;
    let mut entry_ty: Vec<Ty> = Vec::with_capacity(proto.param_count);
    for i in 0..proto.param_count {
        let t = ty_of_value(observed.get(i).copied().unwrap_or(NIL));
        entry_ty.push(if t == Ty::Int { Ty::Num } else { t });
    }
    let has_closure_pre = code.iter().any(|&ins| opcode::opcode(ins) == Op::Closure);
    let arith_count_pre = code.iter().filter(|&&ins| matches!(opcode::opcode(ins), Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod)).count();
    let spec_num = !has_closure_pre && arith_count_pre >= 2;
    let call_kinds = predict_call_kinds(proto, closure);
    let call_num_mask: Vec<bool> = call_kinds.iter().map(|k| k.is_some()).collect();
    // Optimistic numeric typing for constant-string table fields whose result
    // is consumed by numeric arithmetic before being overwritten.  The Get
    // codegen enforces a numeric guard and deopts to pc+1 otherwise.
    let mut opt_num_get = vec![false; code.len()];
    if !has_closure_pre && arith_count_pre >= 2 {
        for pc0 in 0..code.len() {
            let ins0 = code[pc0];
            if opcode::opcode(ins0) != Op::GetTableRK { continue; }
            let c0 = opcode::c(ins0);
            if c0 & 0x100 == 0 { continue; }
            let is_str = proto.constants.get(c0 & 0xff)
                .map(|&v| tag_of(v) == TAG_STRING).unwrap_or(false);
            if !is_str { continue; }
            let r0 = opcode::a(ins0) as usize;
            let mut used_num = false;
            for p in (pc0 + 1)..code.len() {
                let ip = code[p];
                let op = opcode::opcode(ip);
                if matches!(op, Op::Return | Op::TailCall) { break; }
                let ba = opcode::a(ip) as usize;
                let bb = opcode::b(ip);
                let cc = opcode::c(ip);
                let uses_r = |f: usize| (f & 0x100 == 0) && (f & 0xff) == r0;
                let num_use = match op {
                    Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod => uses_r(bb) || uses_r(cc),
                    Op::Unm => uses_r(bb),
                    _ => false,
                };
                if num_use { used_num = true; break; }
                let writes_r = match op {
                    Op::Move | Op::LoadK | Op::LoadBool | Op::Unm | Op::Not | Op::Len
                    | Op::NewTable | Op::GetGlobal | Op::GetTable | Op::GetTableRK
                    | Op::GetTableUp | Op::GetUpVal | Op::Call | Op::TestSet => ba == r0,
                    Op::LoadNil => r0 >= ba && r0 <= ba + bb,
                    Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod | Op::Pow
                    | Op::Concat | Op::Closure => ba == r0,
                    _ => false,
                };
                if writes_r { break; }
            }
            if used_num { opt_num_get[pc0] = true; }
        }
    }
    let types = analyze_types(proto, &entry_ty, spec_num, &call_num_mask, &opt_num_get);
    if std::env::var_os("LUA514RS_CDBG").is_some() {
        let pcs: Vec<usize> = opt_num_get.iter().enumerate().filter(|x| *x.1).map(|x| x.0).collect();
        eprintln!("OPTNUM len={} pcs={:?}", proto.code.len(), pcs);
    }
    let mut reg_leaf: Vec<Option<(*mut Proto, Value)>> = vec![None; proto.max_stack.max(1)];
    // Proto-invariant table parameters (never written anywhere in this proto).
    // Their tagged pointer is validated once at entry into ctx.dbg1/dbg2; each
    // use still re-checks the metatable so metamethod-driven mutation stays sound.
    let mut inv_map: std::collections::HashMap<usize, u32> = std::collections::HashMap::new();
    {
        let ms = proto.max_stack.max(1);
        let mut written = vec![false; ms];
        for p in 0..code.len() {
            for r in 0..ms {
                if ins_writes_reg(&code, p, r) { written[r] = true; }
            }
        }
        let mut last_use = vec![usize::MAX; ms];
        for (p, &ins) in code.iter().enumerate() {
            if opcode::opcode(ins) == Op::GetTableRK {
                let bf = opcode::b(ins);
                if bf & 0x100 == 0 {
                    let r = (bf & 0xff) as usize;
                    if r < ms { last_use[r] = last_use[r].min(p); }
                }
            }
        }
        // Convert first-use above into last-use.
        for r in 0..ms {
            if last_use[r] != usize::MAX {
                let mut last = 0usize;
                for (p, &ins) in code.iter().enumerate() {
                    if opcode::opcode(ins) == Op::GetTableRK {
                        let bf = opcode::b(ins);
                        if bf & 0x100 == 0 && (bf & 0xff) as usize == r { last = p; }
                    }
                }
                last_use[r] = last;
            }
        }
        let mut loop_backs: Vec<(usize, usize)> = Vec::new();
        for (p, &ins) in code.iter().enumerate() {
            let op = opcode::opcode(ins);
            if op == Op::Jmp {
                let t = (p as i32 + 1 + opcode::sbx(ins)).max(0) as usize;
                if t < p { loop_backs.push((p, t)); }
            } else if matches!(op, Op::ForLoop | Op::ForLoopStep1) {
                let t = (p as i32 + 1 + opcode::sbx(ins)).max(0) as usize;
                if t < p { loop_backs.push((p, t)); }
            }
        }
        let mut slot_byte = 96u32;
        for r in 0..proto.param_count.min(ms) {
            if r >= ms || last_use[r] == usize::MAX || inv_map.len() >= 2 { continue; }
            let lu = last_use[r];
            let mut ok = true;
            for p in 0..ms.min(code.len()) {
                if ins_writes_reg(&code, p, r) {
                    if p <= lu { ok = false; break; }
                    for &(b, h) in &loop_backs {
                        if h <= lu && b >= p { ok = false; break; }
                    }
                    if !ok { break; }
                }
            }
            if ok {
                inv_map.insert(r, slot_byte);
                slot_byte = 104;
            }
        }
    }
    let mut asm = Asm::new();
    // Internal fast-entry prologue: R14/R15/RBP are invariant constants already
    // loaded by the public wrapper (or by the caller for nested JIT calls).
    asm.push(RBP);
    asm.push(RBX);
    asm.push(R12);
    asm.push(R13);
    asm.sub_rsp_imm(8);
    asm.mov_r64_r64(R13, RDI);
    asm.mov_r64_mem(RBP, R13, 112);
    asm.mov_r64_mem(RBX, R13, CTX_REGS);
    asm.mov_r64_mem(R12, R13, 80);
    let mut sig_guard_used = false;
    for i in 0..entry_ty.len() {
        match entry_ty[i] {
            Ty::Num | Ty::Int => {
                load_reg(&mut asm, RAX, i);
                asm.mov_r64_r64(R8, RAX);
                asm.and_r64_r64(R8, R14);
                asm.cmp_r64_r64(R8, R14);
                asm.jcc_label(CC_E, "sig_fail");
                sig_guard_used = true;
            }
            Ty::Table => {
                load_reg(&mut asm, RAX, i);
                asm.mov_r64_r64(R8, RAX);
                asm.shr_r64_imm(R8, 48);
                asm.cmp_imm(R8, 0x7ffc);
                asm.jcc_label(CC_NE, "sig_fail");
                sig_guard_used = true;
            }
            Ty::Unknown => {}
        }
    }
    let mut inv_regs_sorted: Vec<(usize, u32)> = inv_map.iter().map(|(&r, &s)| (r, s)).collect();
    inv_regs_sorted.sort();
    // Hoist array pointer/len of inv_map tables into ctx slots when the proto
    // cannot mutate a table's array part except through helper calls (which
    // reload the slots) or pure numeric leaf/sqrt calls.
    let inv_hoist_ok = !inv_regs_sorted.is_empty() && code.iter().enumerate().all(|(p, &ins)| {
        let op = opcode::opcode(ins);
        match op {
            Op::Move | Op::LoadK | Op::LoadNil | Op::LoadBool | Op::GetUpVal | Op::Test
            | Op::GetTableRK | Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Unm
            | Op::Jmp | Op::ForPrep | Op::ForLoop | Op::Return => true,
            Op::SetTableRK => true,
            Op::Call => matches!(call_kinds.get(p).copied().flatten(),
                Some(CallKind::Sqrt(_)) | Some(CallKind::Leaf(..))),
            _ => false,
        }
    });
    let mut inv_arr_map: std::collections::HashMap<usize, (u32, u32, u32)> = std::collections::HashMap::new();
    let mut inv_arr_reloads: Vec<(u32, u32, u32)> = Vec::new();
    if inv_hoist_ok {
        for (idx, &(r, slotoff)) in inv_regs_sorted.iter().enumerate() {
            let arr = 120 + (idx as u32) * 16;
            let len = 128 + (idx as u32) * 16;
            inv_arr_map.insert(r, (slotoff, arr, len));
            inv_arr_reloads.push((slotoff, arr, len));
        }
    }
    for &(r, slotoff) in &inv_regs_sorted {
        load_reg(&mut asm, RAX, r);
        asm.mov_r64_r64(RDX, RAX);
        asm.shr_r64_imm(RDX, 48);
        asm.cmp_imm(RDX, 0x7ffc);
        asm.jcc_label(CC_NE, "sig_fail");
        asm.mov_r64_r64(R8, RAX);
        asm.and_r64_r64(R8, R15);
        asm.mov_r64_mem(R9, R8, 48);
        asm.mov_r64_r64(RCX, R9);
        asm.shr_r64_imm(RCX, 48);
        asm.cmp_imm(RCX, 0x7ff9);
        asm.jcc_label(CC_NE, "sig_fail");
        asm.mov_mem_r64(R13, slotoff as i32, R8);
        if let Some(&(_, arr, len)) = inv_arr_map.get(&r) {
            asm.mov_r64_mem(R9, R8, 32);
            asm.mov_mem_r64(R13, arr as i32, R9);
            asm.mov_r64_mem(R9, R8, 40);
            asm.mov_mem_r64(R13, len as i32, R9);
        }
        sig_guard_used = true;
    }
    let mut deferred: Vec<Deferred> = Vec::new();
    let mut branch_targets: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut has_closure_op = false;
    for p in 0..code.len() {
        let ins = code[p];
        let op = opcode::opcode(ins);
        let b = opcode::b(ins);
        let c = opcode::c(ins);
        match op {
            Op::Closure => {
                has_closure_op = true;
                let pidx = ((c as usize) << 9) | (b & 0x1ff);
                let nup = proto.protos.get(pidx).map(|&pp| unsafe { (*pp).upvals_info.len() }).unwrap_or(0);
                branch_targets.insert((p + 1 + nup).min(code.len()));
            }
            Op::Jmp => {
                let t = (p as i32 + 1 + opcode::sbx(ins)).max(0) as usize;
                branch_targets.insert(t.min(code.len()));
            }
            Op::LoadBool => {
                if c != 0 { branch_targets.insert((p + 2).min(code.len())); }
            }
            Op::Eq | Op::Lt | Op::Le | Op::Test => {
                branch_targets.insert(p + 1);
                branch_targets.insert((p + 2).min(code.len()));
            }
            Op::ForPrep => {
                branch_targets.insert((p + b).min(code.len()));
                branch_targets.insert((p + 1).min(code.len()));
            }
            Op::ForLoop | Op::ForLoopStep1 | Op::TForLoop => {
                branch_targets.insert((p + 1).min(code.len()));
                branch_targets.insert((p + 2).min(code.len()));
            }
            _ => {}
        }
    }
    // Source list per branch target: lets us recognise a pc whose only
    // incoming edges come from fused/dead instructions (e.g. the fallthrough
    // of a fused comparison chain).
    let mut branch_sources: std::collections::HashMap<usize, Vec<usize>> = std::collections::HashMap::new();
    for p in 0..code.len() {
        let ins = code[p];
        let op = opcode::opcode(ins);
        let b = opcode::b(ins);
        let c = opcode::c(ins);
        let mut srcs: Vec<usize> = Vec::new();
        match op {
            Op::Closure => {
                let pidx = ((c as usize) << 9) | (b & 0x1ff);
                let nup = proto.protos.get(pidx).map(|&pp| unsafe { (*pp).upvals_info.len() }).unwrap_or(0);
                srcs.push((p + 1 + nup).min(code.len()));
            }
            Op::Jmp => {
                let t = (p as i32 + 1 + opcode::sbx(ins)).max(0) as usize;
                srcs.push(t.min(code.len()));
            }
            Op::LoadBool => { if c != 0 { srcs.push((p + 2).min(code.len())); } }
            Op::Eq | Op::Lt | Op::Le | Op::Test => {
                srcs.push((p + 1).min(code.len()));
                srcs.push((p + 2).min(code.len()));
            }
            Op::ForPrep => {
                srcs.push((p + b).min(code.len()));
                srcs.push((p + 1).min(code.len()));
            }
            Op::ForLoop | Op::ForLoopStep1 | Op::TForLoop => {
                srcs.push((p + 1).min(code.len()));
                srcs.push((p + 2).min(code.len()));
            }
            _ => {}
        }
        for t in srcs { branch_sources.entry(t).or_default().push(p); }
    }
    let mut skipped_pcs: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let live_in = compute_liveness(proto);
    // Constant LoadBool immediately feeding a numeric-key SetTableRK whose
    // destination is dead afterwards: omit the stack store and use the
    // constant directly on the hot store path.  Cold/slow paths materialize
    // the register before helper calls or deopt.
    let mut fused_test_after_get: std::collections::HashSet<usize> = std::collections::HashSet::new();
    for p in 0..code.len().saturating_sub(1) {
        if opcode::opcode(code[p]) != Op::GetTableRK { continue; }
        let t = code[p + 1];
        if opcode::opcode(t) != Op::Test || opcode::a(t) != opcode::a(code[p]) { continue; }
        if branch_targets.contains(&(p + 1)) { continue; }
        let ra = opcode::a(t) as usize;
        if ra >= proto.max_stack { continue; }
        let s1 = (p + 2).min(code.len());
        let s2 = (p + 3).min(code.len());
        let dead = |si: usize| live_in.get(si).map(|lv| !live_has(lv, ra)).unwrap_or(true);
        if dead(s1) && dead(s2) {
            fused_test_after_get.insert(p);
        }
    }
    let mut fused_set_const: std::collections::HashMap<usize, u64> = std::collections::HashMap::new();
    for p in 1..code.len() {
        let ins = code[p];
        if opcode::opcode(ins) != Op::SetTableRK { continue; }
        let bf = opcode::b(ins);
        let cf = opcode::c(ins);
        if bf & 0x100 != 0 || cf & 0x100 != 0 { continue; }
        if branch_targets.contains(&p) { continue; }
        let tr = opcode::a(ins) as usize;
        let kr = (bf & 0xff) as usize;
        let vr = (cf & 0xff) as usize;
        if vr == tr || vr == kr || vr >= proto.max_stack { continue; }
        let prev = code[p - 1];
        if opcode::opcode(prev) != Op::LoadBool || opcode::c(prev) != 0 { continue; }
        if opcode::a(prev) as usize != vr { continue; }
        let dead = live_in.get(p + 1).map(|lv| !live_has(lv, vr)).unwrap_or(true);
        if !dead { continue; }
        let val = if opcode::b(prev) != 0 { TRUE } else { FALSE };
        fused_set_const.insert(p, val);
    }
    let mut both_num_count = 0usize;
    let mut arith_count = 0usize;
    for p in 0..code.len() {
        let ins = code[p];
        if matches!(opcode::opcode(ins), Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod) {
            arith_count += 1;
            let bt = operand_ty(proto, &types[p], opcode::b(ins));
            let ct = operand_ty(proto, &types[p], opcode::c(ins));
            if ty_is_num(bt) && ty_is_num(ct) { both_num_count += 1; }
        }
    }
    let _ = has_closure_op;
    let has_for_loop = code.iter().any(|&ins| matches!(opcode::opcode(ins), Op::ForLoop | Op::ForPrep));
    let cache_enabled = has_for_loop || both_num_count >= 1 || arith_count >= 1;
    let mut loop_infos = if cache_enabled {
        compute_loop_cache_infos(proto, closure, &types, &live_in, &call_kinds, &inv_arr_map)
    } else { Vec::new() };
    if cache_enabled {
        for li in loop_infos.iter_mut() {
            li.hoist_tbl = loop_hoist_tbl_ok(proto, &types, &branch_sources, li);
            li.hoist_arr = li.hoist_tbl && loop_hoist_arr_ok(proto, &types, li);
            li.for_arr = loop_for_arr_ok(proto, &branch_sources, li);
            li.shift_arr = false;
            if li.pin_int && !li.for_arr && li.for_base.is_some() && li.tbl_regs.len() == 1 {
                let fb = li.for_base.unwrap();
                let tr = li.tbl_regs[0];
                let h = li.header;
                let b = li.backedge;
                let mut add: Option<(usize, usize)> = None;
                let mut get: Option<(usize, usize, usize)> = None;
                let mut set: Option<(usize, usize)> = None;
                let mut ok = h < b && b < code.len();
                if ok {
                    for p in h..=b {
                        let ins = code[p];
                        let op = opcode::opcode(ins);
                        match op {
                            Op::Move | Op::LoadK | Op::LoadBool | Op::LoadNil | Op::ForLoop | Op::Jmp => {}
                            Op::Add => {
                                if add.is_some() { ok = false; break; }
                                let a = opcode::a(ins) as usize;
                                let bf = opcode::b(ins);
                                let cf = opcode::c(ins);
                                let is_one = |f: usize| f & 0x100 != 0
                                    && proto.constants.get(f & 0xff)
                                        .map(|&v| !is_tagged(v) && as_number(v) == Some(1.0)).unwrap_or(false);
                                let okp = (bf & 0x100 == 0 && (bf & 0xff) as usize == fb + 4 && is_one(cf))
                                    || (cf & 0x100 == 0 && (cf & 0xff) as usize == fb + 4 && is_one(bf));
                                if !okp { ok = false; break; }
                                add = Some((p, a));
                            }
                            Op::GetTableRK => {
                                if get.is_some() { ok = false; break; }
                                let bf = opcode::b(ins);
                                let cf = opcode::c(ins);
                                if bf & 0x100 != 0 || (bf & 0xff) as usize != tr || cf & 0x100 != 0 {
                                    ok = false; break;
                                }
                                get = Some((p, (cf & 0xff) as usize, opcode::a(ins) as usize));
                            }
                            Op::SetTableRK => {
                                if set.is_some() { ok = false; break; }
                                let bf = opcode::b(ins);
                                let cf = opcode::c(ins);
                                if opcode::a(ins) as usize != tr || bf & 0x100 != 0
                                    || (bf & 0xff) as usize != fb + 4 || cf & 0x100 != 0 {
                                    ok = false; break;
                                }
                                set = Some((p, (cf & 0xff) as usize));
                            }
                            _ => { ok = false; break; }
                        }
                    }
                }
                if ok {
                    if let (Some((ap, ares)), Some((gp, gkey, gva)), Some((sp, sva))) = (add, get, set) {
                        let ms = proto.max_stack.max(1);
                        ok = gkey == ares && gva == sva && gva != tr && gkey != tr
                            && gva != fb + 4 && gkey != fb + 4
                            && gkey < ms && gva < ms
                            && !(ares >= fb + 1 && ares <= fb + 4)
                            && gp == ap + 1 && sp == gp + 1
                            && !branch_sources.get(&gp).map(|v| !v.is_empty()).unwrap_or(false)
                            && !branch_sources.get(&sp).map(|v| !v.is_empty()).unwrap_or(false)
                            && !branch_sources.get(&ap).map(|v| !v.is_empty()).unwrap_or(false);
                    } else { ok = false; }
                }
                if ok {
                    for (&t, srcs) in branch_sources.iter() {
                        if t >= h && t <= b {
                            let bad = srcs.iter().any(|&s| {
                                if s >= h && s <= b { return false; }
                                !(t == h && s == h.saturating_sub(1))
                            });
                            if bad { ok = false; break; }
                        }
                    }
                }
                if ok {
                    li.shift_arr = true;
                    li.for_arr = true;
                }
            }
            li.int_for_var_step = false;
            if li.hoist_tbl && li.hoist_arr && !li.for_arr && !li.pin_int
                && li.int_pins.is_empty() && li.inv_regs.is_empty()
                && li.hoisted.is_empty()
            {
                if let Some(fb) = li.for_base {
                let h = li.header;
                let b = li.backedge;
                let tr = li.tbl_regs[0];
                let mut ok = h < b && b < code.len();
                let mut sets = 0usize;
                let mut gets = 0usize;
                let mut has_test = false;
                if ok {
                    for p in h..=b {
                        let ins = code[p];
                        let op = opcode::opcode(ins);
                        let bf = opcode::b(ins);
                        let cf = opcode::c(ins);
                        match op {
                            Op::Move | Op::LoadK | Op::LoadBool | Op::LoadNil | Op::ForLoop | Op::Jmp => {}
                            Op::Test => { has_test = true; }
                            Op::GetTableRK => {
                                if p >= b || (bf & 0xff) as usize != tr || cf & 0x100 != 0
                                    || (cf & 0xff) as usize != fb + 4
                                { ok = false; break; }
                                if types.get(p).and_then(|v| v.get(fb + 4)).copied() != Some(Ty::Int) {
                                    ok = false; break;
                                }
                                gets += 1;
                            }
                            Op::SetTableRK => {
                                if p >= b || opcode::a(ins) as usize != tr
                                    || bf & 0x100 != 0 || (bf & 0xff) as usize != fb + 4
                                { ok = false; break; }
                                if cf & 0x100 == 0 {
                                    let vr = (cf & 0xff) as usize;
                                    if vr >= fb + 1 && vr <= fb + 4 { ok = false; break; }
                                }
                                sets += 1;
                            }
                            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod => {
                                if !ty_is_num(operand_ty(proto, &types[p], bf))
                                    || !ty_is_num(operand_ty(proto, &types[p], cf))
                                { ok = false; break; }
                            }
                            _ => { ok = false; break; }
                        }
                        if op != Op::ForLoop {
                            for r in (fb + 1)..=(fb + 4) {
                                if ins_writes_reg(&code, p, r) { ok = false; break; }
                            }
                        }
                        if !ok { break; }
                    }
                }
                let init_pos = li.for_base.map(|fb| preheader_const_num(proto, fb, li.header.saturating_sub(1))
                    .map(|v| v >= 1.0).unwrap_or(false)).unwrap_or(false);
                let pat_ok = (sets > 0 && gets == 0) || (gets > 0 && sets == 0 && has_test && init_pos);
                if ok && pat_ok { li.int_for_var_step = true; }
                }
            }
            li.leaf_pre_consts.clear();
            li.leaf_call_pc = None;
            if li.header < li.backedge && li.backedge < code.len() {
                let body_calls: Vec<usize> = (li.header..=li.backedge)
                    .filter(|&p| opcode::opcode(code[p]) == Op::Call).collect();
                if body_calls.len() == 1 {
                    let cp = body_calls[0];
                    if let Some(CallKind::Leaf(lp, _)) = call_kinds.get(cp).copied().flatten() {
                        let leaf = unsafe { &*lp };
                        let body_ok = (li.header..=li.backedge).all(|p| {
                            let op = opcode::opcode(code[p]);
                            matches!(op, Op::Move | Op::LoadK | Op::LoadBool | Op::LoadNil
                                | Op::GetUpVal | Op::GetTableRK | Op::Add | Op::Sub | Op::Mul
                                | Op::Div | Op::Unm | Op::Call | Op::ForLoop | Op::Jmp
                                | Op::Eq | Op::Lt | Op::Le)
                        });
                        if body_ok && inline_leaf_supported(leaf)
                            && (opcode::b(code[cp]) as usize) == leaf.param_count + 1
                            && opcode::c(code[cp]) == 2
                        {
                            let vals = inline_leaf_const_values(leaf);
                            let avail = 4usize.saturating_sub(li.inv_regs.len());
                            if !vals.is_empty() && vals.len() <= avail {
                                li.leaf_pre_consts = vals;
                                li.leaf_call_pc = Some(cp);
                            }
                        }
                    }
                }
                li.inv_pin = None;
                if li.pin_int && li.for_base.is_some() && !li.hoist_tbl && !li.hoist_arr && !li.for_arr {
                    let fb = li.for_base.unwrap();
                    let mut tr_opt: Option<usize> = None;
                    let mut ok = true;
                    for p in li.header..=li.backedge {
                        let ins = code[p];
                        let op = opcode::opcode(ins);
                        match op {
                            Op::Move | Op::LoadK | Op::LoadBool | Op::LoadNil
                            | Op::GetUpVal | Op::Add | Op::Sub | Op::Mul | Op::Div
                            | Op::ForLoop | Op::Jmp => {}
                            Op::GetTableRK => {
                                let tr = (opcode::b(ins) & 0xff) as usize;
                                if let Some(x) = tr_opt { if x != tr { ok = false; break; } }
                                else { tr_opt = Some(tr); }
                                let cf = opcode::c(ins);
                                if cf & 0x100 != 0 { ok = false; break; }
                                let kr = (cf & 0xff) as usize;
                                if !(kr == fb + 3 || kr == fb + 4) { ok = false; break; }
                            }
                            Op::Call => {
                                if !matches!(call_kinds.get(p).copied().flatten(), Some(CallKind::Leaf(..))) {
                                    ok = false; break;
                                }
                            }
                            _ => { ok = false; break; }
                        }
                    }
                    if ok {
                        if let Some(tr) = tr_opt {
                            if let Some(&(_slot, arr, len)) = inv_arr_map.get(&tr) {
                                li.inv_pin = Some((tr, arr, len));
                            }
                        }
                    }
                }
            }
            // Monotonic two-key swap loop specialization:
            //   while inc < dec do t[inc], t[dec] = t[dec], t[inc]
            // Pinned phis in RSI/R11; header bounds-checks both initial keys
            // against the hoisted array length, removing per-iteration bounds
            // and zero-key handling for the high key, and skipping the dead
            // double-valued phi updates.
            li.swap_no_bounds = false;
            li.swap_high_gpr = None;
            li.int_pin_no_double = false;
            if li.hoist_tbl && li.hoist_arr && !li.for_arr && li.tbl_regs.len() == 1
                && li.int_pins.len() == 2 && li.int_pins.iter().any(|&(_, g)| g == RSI)
                && li.int_pins.iter().any(|&(_, g)| g == R11)
            {
                let tr = li.tbl_regs[0];
                let h = li.header;
                let b = li.backedge;
                let mut ok = h < b && b < code.len();
                let const_int = |field: usize| -> Option<i64> {
                    if field & 0x100 == 0 { return None; }
                    let kv = *proto.constants.get(field & 0xff)?;
                    if is_tagged(kv) { return None; }
                    let x = as_number(kv)?;
                    if x.fract() == 0.0 && x.abs() <= 1.0e9 { Some(x as i64) } else { None }
                };
                let mut sw_pc: Option<usize> = None;
                if ok {
                    for pc in (h + 1)..=b.saturating_sub(3) {
                        let g1 = code[pc];
                        let g2 = code[pc + 1];
                        let s1 = code[pc + 2];
                        let s2 = code[pc + 3];
                        if !matches!(opcode::opcode(g1), Op::GetTableRK)
                            || !matches!(opcode::opcode(g2), Op::GetTableRK)
                            || opcode::opcode(s1) != Op::SetTableRK
                            || opcode::opcode(s2) != Op::SetTableRK { continue; }
                        let g1b = opcode::b(g1);
                        let g1c = opcode::c(g1);
                        let g2b = opcode::b(g2);
                        let g2c = opcode::c(g2);
                        let s2c = opcode::c(s2);
                        let s1c = opcode::c(s1);
                        if g1b & 0x100 != 0 || (g1b & 0xff) as usize != tr
                            || g2b & 0x100 != 0 || (g2b & 0xff) as usize != tr
                            || g1c & 0x100 != 0 || g2c & 0x100 != 0
                            || opcode::a(s1) as usize != tr || opcode::a(s2) as usize != tr
                            || opcode::b(s1) & 0x100 != 0 || opcode::b(s2) & 0x100 != 0
                            || s1c & 0x100 != 0 || s2c & 0x100 != 0 { continue; }
                        let k1 = (g1c & 0xff) as usize;
                        let k2 = (g2c & 0xff) as usize;
                        let va = opcode::a(g1) as usize;
                        let vb = opcode::a(g2) as usize;
                        if (opcode::b(s1) & 0xff) as usize != k2 || s1c != va
                            || (opcode::b(s2) & 0xff) as usize != k1 || s2c != vb { continue; }
                        if (k1 == li.int_pins[0].0 && k2 == li.int_pins[1].0)
                            || (k1 == li.int_pins[1].0 && k2 == li.int_pins[0].0)
                        {
                            sw_pc = Some(pc);
                            break;
                        }
                    }
                }
                if ok && sw_pc.is_none() { ok = false; }
                let mut steps: Vec<Option<i64>> = vec![None; 2];
                let mut step_pcs: Vec<Vec<usize>> = vec![Vec::new(); 2];
                if ok {
                    for pi in 0..2 {
                        let r = li.int_pins[pi].0;
                        let mut st: Option<i64> = None;
                        let mut good = true;
                        for pc in h..=b {
                            if !ins_writes_reg(&code, pc, r) { continue; }
                            let ins = code[pc];
                            let op = opcode::opcode(ins);
                            let a = opcode::a(ins) as usize;
                            if op == Op::Move && a == r {
                                if opcode::b(ins) & 0x100 == 0
                                    && ((opcode::b(ins) & 0xff) as usize) == r { continue; }
                                let src = (opcode::b(ins) & 0xff) as usize;
                                if pc == 0 { good = false; break; }
                                let prev = code[pc - 1];
                                let pop = opcode::opcode(prev);
                                if opcode::a(prev) as usize != src
                                    || !matches!(pop, Op::Add | Op::Sub) { good = false; break; }
                                let pbf = opcode::b(prev);
                                let pcf = opcode::c(prev);
                                let delta = if pop == Op::Add {
                                    if pbf & 0x100 == 0 && (pbf & 0xff) as usize == r { const_int(pcf) }
                                    else if pcf & 0x100 == 0 && (pcf & 0xff) as usize == r { const_int(pbf) }
                                    else { None }
                                } else {
                                    if pbf & 0x100 == 0 && (pbf & 0xff) as usize == r { const_int(pcf).map(|k| -k) }
                                    else { None }
                                };
                                if let Some(d) = delta { if st.is_some() { good = false; break; } st = Some(d); step_pcs[pi].push(pc - 1); step_pcs[pi].push(pc); }
                                else { good = false; break; }
                            } else if matches!(op, Op::Add | Op::Sub) && a == r {
                                let bf = opcode::b(ins);
                                let cf = opcode::c(ins);
                                let delta = if op == Op::Add {
                                    if bf & 0x100 == 0 && (bf & 0xff) as usize == r { const_int(cf) }
                                    else if cf & 0x100 == 0 && (cf & 0xff) as usize == r { const_int(bf) }
                                    else { None }
                                } else {
                                    if bf & 0x100 == 0 && (bf & 0xff) as usize == r { const_int(cf).map(|k| -k) }
                                    else { None }
                                };
                                if let Some(d) = delta { if st.is_some() { good = false; break; } st = Some(d); step_pcs[pi].push(pc); }
                                else { good = false; break; }
                            } else { good = false; break; }
                        }
                        if !good || st.is_none() { ok = false; break; }
                        steps[pi] = st;
                    }
                }
                if ok {
                    let (inc_i, dec_i) = match (steps[0], steps[1]) {
                        (Some(x), Some(y)) if x > 0 && y < 0 => (0usize, 1usize),
                        (Some(x), Some(y)) if x < 0 && y > 0 => (1usize, 0usize),
                        _ => { ok = false; (0, 0) }
                    };
                    if ok {
                        let inc_r = li.int_pins[inc_i].0;
                        let dec_r = li.int_pins[dec_i].0;
                        let hi = code[h];
                        if opcode::opcode(hi) != Op::Lt || opcode::a(hi) == 0
                            || opcode::b(hi) & 0x100 != 0 || opcode::c(hi) & 0x100 != 0
                            || (opcode::b(hi) & 0xff) as usize != inc_r
                            || (opcode::c(hi) & 0xff) as usize != dec_r
                        { ok = false; }
                        if ok {
                            let sw = sw_pc.unwrap();
                            for pc in h..=b {
                                if pc == h { continue; }
                                let ins = code[pc];
                                let op = opcode::opcode(ins);
                                let bf = opcode::b(ins);
                                let cf = opcode::c(ins);
                                let is_step_pc = step_pcs[0].contains(&pc) || step_pcs[1].contains(&pc);
                                let is_swap_pc = pc >= sw && pc <= sw + 3;
                                for &r in &[inc_r, dec_r] {
                                    let mut used = false;
                                    match op {
                                        Op::Move => {
                                            if bf & 0x100 == 0 && (bf & 0xff) as usize == r { used = true; }
                                        }
                                        Op::GetTableRK => {
                                            if cf & 0x100 == 0 && (cf & 0xff) as usize == r { used = true; }
                                        }
                                        Op::SetTableRK => {
                                            if bf & 0x100 == 0 && (bf & 0xff) as usize == r { used = true; }
                                            if cf & 0x100 == 0 && (cf & 0xff) as usize == r { used = true; }
                                        }
                                        Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Eq | Op::Lt | Op::Le | Op::Unm => {
                                            if bf & 0x100 == 0 && (bf & 0xff) as usize == r { used = true; }
                                            if cf & 0x100 == 0 && (cf & 0xff) as usize == r { used = true; }
                                        }
                                        _ => {}
                                    }
                                    if used && !is_step_pc && !is_swap_pc {
                                        ok = false; break;
                                    }
                                }
                                if !ok { break; }
                            }
                        }
                        if ok {
                            let mut exits: Vec<usize> = Vec::new();
                            for pc in h..=b {
                                let ins = code[pc];
                                let op = opcode::opcode(ins);
                                match op {
                                    Op::Jmp => {
                                        let t = (pc as i32 + 1 + opcode::sbx(ins)).max(0) as usize;
                                        if t < h || t > b { exits.push(t); }
                                    }
                                    Op::Eq | Op::Lt | Op::Le | Op::Test => {
                                        for t in [pc + 1, pc + 2] {
                                            if t < h || t > b { exits.push(t); }
                                        }
                                    }
                                    Op::LoadBool => {
                                        if opcode::c(ins) != 0 {
                                            let t = pc + 2;
                                            if t < h || t > b { exits.push(t); }
                                        }
                                    }
                                    Op::ForPrep => {
                                        let t = (pc + opcode::b(ins)).min(code.len());
                                        if t < h || t > b { exits.push(t); }
                                    }
                                    Op::ForLoop | Op::ForLoopStep1 | Op::TForLoop => {
                                        for t in [pc + 1, pc + 2] {
                                            if t < h || t > b { exits.push(t); }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            for t in exits {
                                if t <= code.len() {
                                    if let Some(lv) = live_in.get(t) {
                                        if live_has(lv, inc_r) || live_has(lv, dec_r) { ok = false; break; }
                                    }
                                }
                            }
                        }
                        if ok {
                            li.swap_no_bounds = true;
                            li.int_pin_no_double = true;
                            li.swap_high_gpr = li.int_pins.iter()
                                .find(|&&(r, _)| r == dec_r).map(|&(_, g)| g);
                        }
                    }
                }
            }
            // Preheader cancellation: k = x + 1; ...; j = k - 1 immediately
            // before a monotonic swap-loop header.  Header validation proves j
            // is a small exact integer; fold j = x on the hot path and only
            // reconstruct (x+1)-1 on the header-failure deopt path.
            li.pre_cancel = None;
            let hh = li.header;
            if li.swap_no_bounds && hh > 2 && li.backedge < code.len() {
                let h = hh;
                let sub_pc = h - 1;
                let sub = code[sub_pc];
                if opcode::opcode(sub) == Op::Sub && !branch_targets.contains(&sub_pc) {
                    let phi = opcode::a(sub) as usize;
                    let bf = opcode::b(sub);
                    let cf = opcode::c(sub);
                    let kbits = if cf & 0x100 != 0 {
                        proto.constants.get(cf & 0xff).copied()
                            .filter(|&v| !is_tagged(v))
                            .filter(|&bits| bits == 1.0f64.to_bits())
                    } else { None };
                    if bf & 0x100 == 0 && kbits.is_some()
                        && li.int_pins.iter().any(|&(r, _)| r == phi)
                        && !live_in.get(h).map(|lv| live_has(lv, opcode::b(sub) as usize)).unwrap_or(true)
                    {
                        let tmp = (bf & 0xff) as usize;
                        // Find the previous write to tmp.
                        let mut add_pc: Option<usize> = None;
                        if sub_pc > 2 {
                            let probe = sub_pc - 1;
                            let ins = code[probe];
                            if opcode::opcode(ins) == Op::Add && (bf & 0xff) as usize == tmp {
                                // direct previous instruction writes tmp via Add
                                add_pc = Some(probe);
                            }
                        }
                        // Allow up to 4 intervening simple LoadK/LoadBool/LoadNil/Move
                        // instructions between Add and Sub (as in fannkuch's
                        // LoadK i=0; LoadK tmp2=1; Sub j=k-1).
                        if add_pc.is_none() {
                            for back in 1..=4usize {
                                if sub_pc < back + 1 { break; }
                                let p = sub_pc - back;
                                if branch_targets.contains(&p) { break; }
                                let ins = code[p];
                                let op = opcode::opcode(ins);
                                if matches!(op, Op::LoadK | Op::LoadBool | Op::LoadNil | Op::Move) {
                                    continue;
                                }
                                if op == Op::Add && opcode::a(ins) as usize == tmp {
                                    add_pc = Some(p);
                                }
                                break;
                            }
                        }
                        let mut done = false;
                        if let (Some(apc), Some(kb)) = (add_pc, kbits) {
                            let ains = code[apc];
                            let ab = opcode::b(ains);
                            let ac = opcode::c(ains);
                            let src_opt = if ac & 0x100 != 0 {
                                proto.constants.get(ac & 0xff).copied()
                                    .filter(|&v| !is_tagged(v))
                                    .filter(|&bits| bits == kb)
                                    .and_then(|_| if ab & 0x100 == 0 { Some((ab & 0xff) as usize) } else { None })
                            } else if ab & 0x100 != 0 {
                                proto.constants.get(ab & 0xff).copied()
                                    .filter(|&v| !is_tagged(v))
                                    .filter(|&bits| bits == kb)
                                    .and_then(|_| if ac & 0x100 == 0 { Some((ac & 0xff) as usize) } else { None })
                            } else { None };
                            if let Some(src) = src_opt {
                                let mut clean = src != phi && src != tmp && tmp != phi
                                    && apc < sub_pc && !branch_targets.contains(&apc);
                                for p in (apc + 1)..sub_pc {
                                    if branch_targets.contains(&p) { clean = false; break; }
                                    let pi = code[p];
                                    let pop = opcode::opcode(pi);
                                    if ins_writes_reg(&code, p, tmp) || ins_writes_reg(&code, p, src) {
                                        clean = false; break;
                                    }
                                    match pop {
                                        Op::LoadK | Op::LoadBool | Op::LoadNil | Op::Move => {}
                                        _ => { clean = false; break; }
                                    }
                                }
                                if clean {
                                    li.pre_cancel = Some((apc, sub_pc, phi, src, tmp, kb));
                                    done = true;
                                }
                            }
                        }
                        let _ = done;
                    }
                }
            }
        }
    }
    // Nested numeric for-loop whose body contains an inner int_for_var_step
    // sparse-write loop (e.g. sieve's prime scan): keep the outer index in R11,
    // array ptr/len in R9/RDI (preserved by the inner loop), and specialize the
    // header Get/Test and outer ForLoop.
    let mut nested_for_int: Option<NestedForInt> = None;
    if cache_enabled {
        for b in 0..code.len() {
            if opcode::opcode(code[b]) != Op::Jmp { continue; }
            let h = (b as i32 + 1 + opcode::sbx(code[b])).max(0) as usize;
            if h >= b || b < 4 { continue; }
            if loop_infos.iter().any(|li| li.header == h && li.backedge == b) { continue; }
            if opcode::opcode(code[b - 1]) != Op::ForLoop { continue; }
            let fb = opcode::a(code[b - 1]) as usize;
            if opcode::opcode(code[h]) != Op::GetTableRK
                || opcode::opcode(code[h + 1]) != Op::Test
                || opcode::opcode(code[h + 2]) != Op::Jmp
            { continue; }
            let g = code[h];
            let t = code[h + 1];
            let j = code[h + 2];
            let res = opcode::a(g) as usize;
            let tr = (opcode::b(g) & 0xff) as usize;
            let gk = opcode::c(g);
            if opcode::b(g) & 0x100 != 0 || gk & 0x100 != 0 || (gk & 0xff) as usize != fb + 4 { continue; }
            if opcode::a(t) as usize != res { continue; }
            if types.get(h).and_then(|v| v.get(fb + 4)).copied() != Some(Ty::Int) { continue; }
            let jt = (h as i32 + 3 + opcode::sbx(j)).max(0) as usize;
            if jt != b - 1 { continue; }
            if opcode::a(code[b - 1]) as usize != fb { continue; }
            let end_pc = (b + 1).min(code.len());
            let mut prep_pc = None;
            for q in (0..h).rev() {
                if opcode::opcode(code[q]) == Op::ForPrep && opcode::a(code[q]) as usize == fb {
                    let ep = (q + opcode::b(code[q])).min(code.len());
                    if ep == end_pc { prep_pc = Some(q); break; }
                }
            }
            let Some(prep) = prep_pc else { continue; };
            if preheader_const_num(proto, fb + 2, prep) != Some(1.0) { continue; }
            let inners: Vec<&LoopCacheInfo> = loop_infos.iter().filter(|li| {
                li.header > h && li.backedge < b && li.int_for_var_step
                    && li.tbl_regs.len() == 1 && li.tbl_regs[0] == tr
            }).collect();
            if inners.len() != 1 { continue; }
            let inner = inners[0];
            let true_pc = h + 3;
            let mut ok = true;
            for p in (true_pc)..=b {
                if p == b - 1 || p == b { continue; }
                if p >= inner.header && p <= inner.backedge { continue; }
                let ins = code[p];
                let op = opcode::opcode(ins);
                if p + 1 == inner.header && op == Op::ForPrep {
                    if opcode::a(ins) as usize != inner.for_base.unwrap_or(usize::MAX) {
                        ok = false; break;
                    }
                    continue;
                }
                if p > inner.backedge {
                    if op != Op::Jmp { ok = false; break; }
                    continue;
                }
                match op {
                    Op::Move | Op::LoadK | Op::LoadBool | Op::LoadNil
                    | Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Unm => {}
                    _ => { ok = false; break; }
                }
            }
            if !ok { continue; }
            for p in h..=b {
                if p == b - 1 { continue; }
                if ins_writes_reg(code, p, tr) { ok = false; break; }
                for r in (fb + 1)..=(fb + 4) {
                    if ins_writes_reg(code, p, r) { ok = false; break; }
                }
                if !ok { break; }
            }
            if !ok { continue; }
            for (&tgt, srcs) in branch_sources.iter() {
                if tgt >= h && tgt <= b {
                    for &sp in srcs {
                        if sp >= h && sp <= b { continue; }
                        if tgt == h && sp + 1 == h && opcode::opcode(code[sp]) == Op::ForPrep { continue; }
                        ok = false; break;
                    }
                }
                if !ok { break; }
            }
            if !ok { continue; }
            nested_for_int = Some(NestedForInt { header: h, backedge: b, for_base: fb, tbl: tr, true_pc });
            break;
        }
    }
    // Skip argument-prep Moves for hoisted inline numeric leaf calls: the leaf
    // binds its arguments directly from the loop-invariant/phi source registers.
    // For local numeric-leaf calls inside a loop, the function register Move
    // right before the Call is dead on the hot inlined path; skip it in the
    // loop and reconstruct it only on cold deopt fallback.
    let mut skip_fn_move: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
    let mut call_fn_src: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
    let fn_ms = proto.max_stack.max(1);
    for li in &loop_infos {
        let h = li.header;
        let b = li.backedge;
        if h >= b || b >= code.len() { continue; }
        for cp in h..=b {
            if opcode::opcode(code[cp]) != Op::Call { continue; }
            let Some(CallKind::Leaf(lp, 0)) = call_kinds.get(cp).copied().flatten() else { continue; };
            let pcnt = unsafe { (*lp).param_count };
            let ca = opcode::a(code[cp]) as usize;
            let cb = opcode::b(code[cp]) as usize;
            let cc = opcode::c(code[cp]) as usize;
            if cc != 2 || cb != pcnt + 1 || ca >= fn_ms { continue; }
            let mut q = cp;
            let mut found: Option<(usize, usize)> = None;
            let mut steps = 0usize;
            while q > h {
                q -= 1;
                if branch_targets.contains(&(q + 1)) && q + 1 != cp { break; }
                let ins = code[q];
                if opcode::opcode(ins) != Op::Move || (opcode::b(ins) & 0x100) != 0 { break; }
                let d = opcode::a(ins) as usize;
                let sr = (opcode::b(ins) & 0xff) as usize;
                if d < ca || d > ca + pcnt { break; }
                if d == ca {
                    found = Some((q, sr));
                    break;
                }
                steps += 1;
                if steps > 16 { break; }
            }
            let Some((mp, srcr)) = found else { continue; };
            if srcr >= fn_ms || li.phis.iter().any(|&(r, _)| r == ca) || li.phis.iter().any(|&(r, _)| r == srcr) { continue; }
            if (h..=b).any(|z| ins_writes_reg(code, z, srcr)) { continue; }
            let st = types.get(h).and_then(|v| v.get(srcr)).copied().unwrap_or(Ty::Unknown);
            if ty_is_num(st) { continue; }
            let exit_pc = (b + 1).min(code.len());
            if live_in.get(exit_pc).map(|lv| live_has(lv, ca)).unwrap_or(true) { continue; }
            skip_fn_move.insert(mp, cp);
            call_fn_src.insert(cp, srcr);
        }
    }
    let mut call_arg_srcs: std::collections::HashMap<usize, Vec<usize>> = std::collections::HashMap::new();
    let mut arg_move_skip: std::collections::HashSet<usize> = std::collections::HashSet::new();
    for cp in 0..code.len() {
        if opcode::opcode(code[cp]) != Op::Call { continue; }
        let Some(CallKind::Leaf(lp, _)) = call_kinds.get(cp).copied().flatten() else { continue; };
        let leaf = unsafe { &*lp };
        let a = opcode::a(code[cp]);
        let b = opcode::b(code[cp]);
        let c = opcode::c(code[cp]);
        let pcnt = leaf.param_count;
        if c != 2 || b as usize != pcnt + 1 || !inline_leaf_supported(leaf) { continue; }
        if !loop_infos.iter().any(|li| li.hoisted.iter().any(|hi| hi.call_pc == cp)) { continue; }
        let Some(li) = loop_infos.iter().find(|li| li.header <= cp && cp <= li.backedge) else { continue; };
        if branch_targets.contains(&cp) { continue; }
        let arg_lo = a + 1;
        let arg_hi = arg_lo + pcnt;
        let mut src_list = vec![0usize; pcnt];
        let mut dest_seen = vec![false; pcnt];
        let mut skip_pcs: Vec<(usize, usize, usize)> = Vec::new();
        let mut q = cp;
        while q > 0 {
            q -= 1;
            if branch_targets.contains(&q) { break; }
            let ins = code[q];
            if opcode::opcode(ins) != Op::Move || (opcode::b(ins) & 0x100) != 0 { break; }
            let d = opcode::a(ins);
            let s = opcode::b(ins) & 0xff;
            if d < arg_lo || d >= arg_hi { break; }
            let idx = d - arg_lo;
            if dest_seen[idx] { break; }
            dest_seen[idx] = true;
            skip_pcs.push((q, idx, s));
        }
        if dest_seen.iter().any(|&x| !x) { continue; }
        let mut ok = true;
        for &(q, idx, s_val) in &skip_pcs {
            if s_val >= arg_lo && s_val < arg_hi { ok = false; break; }
            let in_loop_num = li.inv_regs.contains(&s_val) || li.phis.iter().any(|&(r, _)| r == s_val);
            if !in_loop_num { ok = false; break; }
            let st = types.get(cp).and_then(|v| v.get(s_val)).copied().unwrap_or(Ty::Unknown);
            if !ty_is_num(st) { ok = false; break; }
            if ((q + 1)..cp).any(|r| ins_writes_reg(&code, r, s_val)) { ok = false; break; }
            let d = arg_lo + idx;
            for check_pc in [cp + 1, cp + 2] {
                if let Some(lv) = live_in.get(check_pc.min(code.len())) {
                    if live_has(lv, d) { ok = false; break; }
                }
            }
            if !ok { break; }
            src_list[idx] = s_val;
        }
        if !ok { continue; }
        for &(q, _, _) in &skip_pcs { arg_move_skip.insert(q); }
        call_arg_srcs.insert(cp, src_list);
    }
    // Rotatable while-loops: header condition block emitted once at entry and
    // cloned at the backedge so the hot path ends with a conditional branch
    // back to the body instead of an unconditional jmp to the header.
    let mut rot_candidates: std::collections::HashMap<usize, (usize, usize)> = std::collections::HashMap::new();
    for li in &loop_infos {
        if li.phis.is_empty() || li.header >= li.backedge || li.backedge >= code.len() { continue; }
        let h = li.header;
        let b = li.backedge;
        let bi = code[b];
        if opcode::opcode(bi) != Op::Jmp { continue; }
        let bt = (b as i32 + 1 + opcode::sbx(bi)).max(0) as usize;
        if bt != h { continue; }
        let exit_pc = b + 1;
        if exit_pc >= code.len() { continue; }
        if !matches!(opcode::opcode(code[h]), Op::Eq | Op::Lt | Op::Le) { continue; }
        let mut ranges: Vec<(usize, usize)> = Vec::new();
        let mut p = h;
        let mut body_start = 0usize;
        while p < b {
            if let Some((after_pc, target_pc, _)) = branch_fusion_target(p, code, &live_in, &ranges) {
                if target_pc == exit_pc && after_pc > p && after_pc <= b {
                    ranges.push((p, after_pc));
                    if after_pc > body_start { body_start = after_pc; }
                    p = after_pc;
                    continue;
                }
            }
            p += 1;
        }
        if body_start <= h || body_start >= b { continue; }
        let mut ok = true;
        for p in h..body_start {
            if ranges.iter().any(|&(a, e)| p >= a && p < e) { continue; }
            let op = opcode::opcode(code[p]);
            if !matches!(op, Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Unm | Op::LoadK | Op::Move) {
                ok = false; break;
            }
        }
        if ok {
            rot_candidates.insert(h, (body_start, exit_pc));
        }
    }
    struct RotCapture { header: usize, start: usize, body_start: usize, exit_pc: usize }
    let mut rot_capture: Option<RotCapture> = None;
    let mut rot_clones: std::collections::HashMap<usize, (Vec<u8>, Vec<(String, usize)>, usize, usize)> = std::collections::HashMap::new();
    // Loop-exit targets immediately after a general-loop backedge: if every
    // register live at the target that is written in the loop is a loop phi,
    // the phi XMM slots are already valid at any exit point and the exit stub
    // can jump straight to the target without flushing the cache.
    let mut phi_exit_targets: std::collections::HashSet<usize> = std::collections::HashSet::new();
    if cache_enabled {
        let ms = proto.max_stack.max(1);
        for li in &loop_infos {
            if li.phis.is_empty() || li.for_base.is_some() { continue; }
            if opcode::opcode(code[li.backedge]) != Op::Jmp { continue; }
            let t = li.backedge + 1;
            if t >= code.len() { continue; }
            let srcs_ok = branch_sources.get(&t)
                .map(|srcs| !srcs.is_empty() && srcs.iter().all(|&sp| sp >= li.header && sp <= li.backedge))
                .unwrap_or(false);
            if !srcs_ok { continue; }
            let mut ok = true;
            for r in 0..ms {
                if !live_has(&live_in[t], r) { continue; }
                if (li.header..=li.backedge).any(|p| ins_writes_reg(&code, p, r))
                    && !li.phis.iter().any(|&(pr, _)| pr == r)
                {
                    ok = false; break;
                }
            }
            if ok { phi_exit_targets.insert(t); }
        }
    }
    if std::env::var_os("LUA514RS_CDBG").is_some() {
        eprintln!("CDBG len={} params={} both={} closure={} cache={} loops={}", code.len(), proto.param_count, both_num_count, has_closure_op, cache_enabled, loop_infos.len());
        for li in &loop_infos {
            eprintln!("  LOOP h={} b={} phis={:?} inv={:?} tbl={:?} types={:?}", li.header, li.backedge, li.phis, li.inv_regs, li.tbl_regs, li.phis.iter().map(|&(r,_)| types.get(li.header).and_then(|v| v.get(r)).copied()).collect::<Vec<_>>());
        }
    }
    let mut active_loop: Option<usize> = None;
    let mut pin_rsi: bool = false;
    let mut active_int_pins: Vec<(usize, u8)> = Vec::new();
    let mut active_phi: Vec<Option<usize>> = Vec::new();
    let mut cache = XmmCache::new(proto.max_stack);
    let mut has_deopt = false;
    let mut err_patch: Vec<usize> = Vec::new();
    let mut err_label_count = 0usize;
    let mut skip_until = 0usize;
    let mut call_site_ctr = 0usize;
    let mut field_site_ctr = 0usize;
    let mut fused_skip: Vec<(usize, usize)> = Vec::new();
    // Conditional table-pointer guard in R10:
    //   tbl_cond_reg == Some(r) means R10 is either 0 (guard invalid / side-effect
    //   slow path taken) or the untagged pointer of Lua register r whose table
    //   tag and nil-metatable have been validated.
    let mut tc_r10: Option<usize> = None;
    let mut tc_r10_pc: usize = 0;
    let mut tc_rsi: Option<usize> = None;
    let mut tc_rsi_pc: usize = 0;
    let mut r10_valid: bool = false;
    let mut fast_tbl_valid: bool = false;
    // Last freshly-loaded string field: (table_reg, const_idx, value_reg, pc).
    // Valid only when R10 != 0 (no side-effecting slow path since that pc).
    let mut cse_last: Option<(usize, usize, usize, usize)> = None;
    // Constant-key Get CSE: (table_reg, full rk field, value_reg, pc).
    // A runtime R10!=0 guard proves the defining Get took the fast path.
    let mut rk_cse: Option<(usize, usize, usize, usize)> = None;
    // After an opt numeric string Get with a normal field cache hit/miss path,
    // R8 equals that site's cached shape and R9 is the table's hash_vals.
    // Track the Get site's cache displacements for a following Set of the
    // same table+key in the same straight-line block.
    let mut field_verified: Option<(usize, usize, i32, i32)> = None;
    let mut active_group: Option<ActiveGroup> = None;
    let mut pc = 0usize;
    let mut rax_holds_reg: Option<usize> = None;
    let mut rax_table_verified = false;
    let mut rax_unstored_reg: Option<usize> = None;
    while pc < code.len() {
        let incoming_rax = rax_holds_reg.take();
        let mut incoming_rax_table = rax_table_verified;
        rax_table_verified = false;
        let incoming_unstored = if branch_targets.contains(&pc) { None } else { rax_unstored_reg.take() };
        rax_unstored_reg = None;
        if branch_targets.contains(&pc) { incoming_rax_table = false; }
        if pc > 0 {
            let prev = pc - 1;
            let pop = opcode::opcode(code[prev]);
            let prev_preserves_tbl = matches!(pop, Op::Move | Op::LoadK | Op::Add | Op::Sub | Op::Mul | Op::Div | Op::GetTableRK | Op::SetTableRK | Op::ForLoop | Op::Jmp | Op::LoadBool | Op::LoadNil | Op::Eq | Op::Lt | Op::Le | Op::Test | Op::GetUpVal)
                || (matches!(pop, Op::Call) && call_kinds.get(prev).and_then(|x| *x).is_some());
            let fused_after_keep_prev = branch_sources.get(&pc)
                .map(|srcs| !srcs.is_empty() && srcs.iter().all(|s| skipped_pcs.contains(s)))
                .unwrap_or(false);
            let prev_fallthrough_keep = pc < skip_until || fused_after_keep_prev
                || (!branch_targets.contains(&pc)
                    && matches!(pop, Op::Eq | Op::Lt | Op::Le | Op::Test | Op::Jmp | Op::LoadBool));
            if (!prev_preserves_tbl || matches!(pop, Op::Eq | Op::Lt | Op::Le | Op::Test | Op::Jmp | Op::ForLoop | Op::ForLoopStep1 | Op::TForLoop | Op::LoadBool | Op::Return | Op::TailCall)) && !prev_fallthrough_keep {
                close_active_group(&mut active_group, &mut deferred);
                tc_r10 = None;
                tc_rsi = None;
                cse_last = None; field_verified = None;
                rk_cse = None;
                r10_valid = false; fast_tbl_valid = false;
            } else {
                if let Some(tr) = tc_r10 {
                    if prev != tc_r10_pc && ins_writes_reg(&code, prev, tr) {
                        close_active_group(&mut active_group, &mut deferred);
                        tc_r10 = None;
                        cse_last = None; field_verified = None;
                        rk_cse = None;
                        r10_valid = false; fast_tbl_valid = false;
                    }
                }
                if tc_r10.is_none() { close_active_group(&mut active_group, &mut deferred); r10_valid = false; fast_tbl_valid = false; }
                if let Some(tr) = tc_rsi {
                    if prev != tc_rsi_pc && ins_writes_reg(&code, prev, tr) {
                        tc_rsi = None;
                    }
                }
                if let Some((tr, _k, src, epc)) = cse_last {
                    if prev > epc && (ins_writes_reg(&code, prev, tr) || ins_writes_reg(&code, prev, src)) {
                        cse_last = None; field_verified = None;
                    }
                }
                if let Some((tr, _k, src, epc)) = rk_cse {
                    if prev > epc && (ins_writes_reg(&code, prev, tr) || ins_writes_reg(&code, prev, src)) {
                        rk_cse = None;
                    }
                }
            }
        }
        if let Some(rc) = rot_capture.as_ref() {
            if pc == rc.body_start {
                let rc = rot_capture.take().unwrap();
                let start = rc.start;
                let end = asm.buf.len();
                let bytes = asm.buf[start..end].to_vec();
                let exit_label = format!("pc{}", rc.exit_pc);
                let fxs: Vec<(String, usize)> = asm.fixups.iter()
                    .filter(|(_, pos)| *pos >= start && *pos < end)
                    .map(|(lbl, pos)| (lbl.clone(), *pos - start))
                    .collect();
                let mut valid = !bytes.is_empty() && !fxs.is_empty();
                for (lbl, rel) in &fxs {
                    if *lbl != exit_label || *rel < 2
                        || bytes[*rel - 2] != 0x0f
                        || (bytes[*rel - 1] & 0xf0) != 0x80
                    {
                        valid = false;
                    }
                }
                if valid {
                    rot_clones.insert(rc.header, (bytes, fxs, rc.body_start, rc.exit_pc));
                }
            }
        }
        let ins = code[pc];
        if pc < skip_until {
            asm.label(&format!("pc{}", pc));
            skipped_pcs.insert(pc);
            rax_holds_reg = incoming_rax;
            rax_table_verified = incoming_rax_table;
            pc += 1;
            continue;
        }
        let op = opcode::opcode(ins);
        let a = opcode::a(ins);
        let b = opcode::b(ins);
        let c = opcode::c(ins);
        let tys: &[Ty] = types.get(pc).map(|v| v.as_slice()).unwrap_or(&[]);
        // Deferred string-field loads may cross straight-line numeric
        // arithmetic only; materialize them before any other instruction,
        // branch label, snapshot, or flush.
        if cache_enabled && cache.has_pending()
            && !(matches!(op, Op::Add | Op::Sub | Op::Mul | Op::Div) && !branch_targets.contains(&pc))
        {
            materialize_pending_fields(&mut asm, &mut cache, &mut active_group);
        }
        if cache_enabled && cache.has_pending_arr() {
            let pending_reg = |r: usize| cache.pending_arr.get(r).map_or(false, |p| p.is_some());
            let keep = !branch_targets.contains(&pc) && match op {
                Op::Move => {
                    let br = (b & 0xff) as usize;
                    !pending_reg(a) && !pending_reg(br)
                }
                Op::GetUpVal => loop_infos.iter().any(|li| li.hoisted.iter().any(|h| h.guv_pc == pc)),
                Op::Call => {
                    let mut ok = call_arg_srcs.contains_key(&pc);
                    if ok {
                        let pcnt = b as usize - 1;
                        if pending_reg(a) { ok = false; }
                        for r in (a + 1)..(a + 1 + pcnt) {
                            if pending_reg(r) { ok = false; }
                        }
                        if pc + 1 < code.len() {
                            let ni = code[pc + 1];
                            if opcode::opcode(ni) == Op::Move && (opcode::b(ni) & 0xff) == a {
                                if pending_reg(opcode::a(ni)) { ok = false; }
                            }
                        }
                    }
                    ok
                }
                Op::Add | Op::Sub | Op::Mul | Op::Div => {
                    let bp = b & 0x100 == 0 && pending_reg((b & 0xff) as usize);
                    let cp = c & 0x100 == 0 && pending_reg((c & 0xff) as usize);
                    bp || cp
                }
                _ => false,
            };
            if !keep {
                materialize_pending_arr(&mut asm, &mut cache);
            }
        }
        let fused_after_keep = branch_sources.get(&pc)
            .map(|srcs| !srcs.is_empty() && srcs.iter().all(|s| skipped_pcs.contains(s)))
            .unwrap_or(false);
        let pre_branch_tc_r10 = tc_r10;
        if branch_targets.contains(&pc) && !fused_after_keep {
            close_active_group(&mut active_group, &mut deferred);
            for e in reg_leaf.iter_mut() { *e = None; }
            cse_last = None; field_verified = None;
            rk_cse = None;
            r10_valid = false; fast_tbl_valid = false;
            let loop_tbl_carry = active_loop.map(|li| !loop_infos[li].tbl_regs.is_empty()).unwrap_or(false);
            if !loop_tbl_carry {
                tc_r10 = None;
                tc_rsi = None;
            } else if let Some(li) = active_loop {
                if tc_r10.is_none() { tc_r10 = loop_infos[li].tbl_regs.get(0).copied(); tc_r10_pc = pc; }
                if tc_rsi.is_none() { tc_rsi = loop_infos[li].tbl_regs.get(1).copied(); tc_rsi_pc = pc; }
            }
        }
        if !matches!(op, Op::Move | Op::GetUpVal | Op::Call) && a < reg_leaf.len() {
            reg_leaf[a] = None;
        }
        let mut fast_hdr_entry = false;
        let mut fast_hdr_incoming: Vec<Option<CacheEntry>> = Vec::new();
        if cache_enabled {
            let cse_keep = cse_last.and_then(|(_, _, src, _)| cache.regs.get(src).copied().flatten().map(|e| (src, e)));
            if let Some(lv) = live_in.get(pc) {
                cache.retain_live(lv);
            }
            if let Some((src, e)) = cse_keep {
                if src < cache.regs.len() && cache.regs[src].is_none() {
                    cache.regs[src] = Some(e);
                }
            }
            if let Some(li) = active_loop {
                for &(r, sl) in &loop_infos[li].phis {
                    if r < cache.regs.len() {
                        let keep = matches!(cache.regs[r], Some(e) if e.slot == sl);
                        if !keep {
                            cache.regs[r] = Some(CacheEntry { slot: sl, dirty: true });
                        }
                    }
                }
            }
            {
                let mut pins: Vec<(usize, usize)> = active_loop.map(|li| loop_infos[li].phis.clone()).unwrap_or_default();
                if let Some((_, _, src, _)) = cse_last {
                    if let Some(e) = cache.regs.get(src).copied().flatten() {
                        if !pins.iter().any(|&(r, _)| r == src) {
                            pins.push((src, e.slot));
                        }
                    }
                }
                cache.pinned = pins;
            }
            if let Some(li) = loop_infos.iter().position(|li| li.header == pc) {
                let info = &loop_infos[li];
                let no_other_entries = branch_sources.get(&pc)
                    .map(|srcs| srcs.iter().all(|&s| s == info.backedge))
                    .unwrap_or(true);
                let simple = info.hoisted.is_empty() && info.for_base.is_none()
                    && !info.pin_int && info.int_pins.is_empty() && info.inv_pin.is_none()
                    && info.tbl_regs.is_empty() && !info.hoist_tbl && !info.hoist_arr && !info.for_arr
                    && info.leaf_pre_consts.is_empty() && info.int_phis.is_empty()
                    && info.inv_regs.len() <= 8;
                let phis_ok = !info.phis.is_empty() && info.phis.iter().all(|&(r, _)| {
                    types.get(pc).and_then(|t| t.get(r)).copied().map(ty_is_num).unwrap_or(false)
                        && cache.regs.get(r).copied().flatten().is_some()
                });
                let mut body_ok = true;
                for p in pc..=info.backedge.min(code.len().saturating_sub(1)) {
                    let pi = code[p];
                    let pop = opcode::opcode(pi);
                    let pb = opcode::b(pi);
                    let pc2 = opcode::c(pi);
                    let ptys = types.get(p).map(|v| v.as_slice()).unwrap_or(&[]);
                    let nf = |f: usize| -> bool {
                        if f & 0x100 != 0 { proto_const_num(proto, f) } else {
                            let rr = f & 0xff;
                            ty_is_num(operand_ty(proto, ptys, rr)) || cache.regs.get(rr).copied().flatten().is_some()
                                || cache.inv_reg(rr).is_some()
                        }
                    };
                    let ok = match pop {
                        Op::Move | Op::LoadBool | Op::LoadNil | Op::Test | Op::Jmp => true,
                        Op::LoadK => {
                            let kidx = ((pi >> 14) & 0x3ffff) as usize;
                            proto.constants.get(kidx).map(|&v| !is_tagged(v)).unwrap_or(false)
                        }
                        Op::Add | Op::Sub | Op::Mul | Op::Div => {
                            let bt = operand_ty(proto, ptys, pb);
                            let ct = operand_ty(proto, ptys, pc2);
                            ty_is_num(bt) && ty_is_num(ct)
                        }
                        Op::Unm => ty_is_num(operand_ty(proto, ptys, pb)),
                        Op::Eq | Op::Lt | Op::Le => nf(pb) && nf(pc2),
                        _ => false,
                    };
                    if !ok { body_ok = false; break; }
                }
                if no_other_entries && simple && phis_ok && body_ok
                    && !cache.has_pending() && !cache.has_pending_arr()
                {
                    fast_hdr_entry = true;
                    fast_hdr_incoming = cache.regs.clone();
                }
            }
            if branch_targets.contains(&pc) && cache.has_any() {
                let internal_phi_target = active_loop.map(|li| {
                    let info = &loop_infos[li];
                    !info.phis.is_empty() && pc > info.header && pc <= info.backedge
                }).unwrap_or(false);
                if !internal_phi_target && !phi_exit_targets.contains(&pc) && !fast_hdr_entry {
                    flush_cache_all(&mut asm, &mut cache);
                }
            }
        }
        if loop_infos.iter().any(|li| li.header == pc) && !fast_hdr_entry {
            asm.align(32);
        }
        if rot_candidates.values().any(|&(bs, _)| bs == pc) {
            asm.align(32);
            asm.pad_bytes(4);
        }
        asm.label(&format!("pc{}", pc));
        if let Some(li) = loop_infos.iter().position(|li| li.header == pc) {
            let hbody = format!("pc{}_body", pc);
            if fast_hdr_entry {
                let info = &loop_infos[li];
                let exit_pc = rot_candidates.get(&pc).map(|&(_, ep)| ep).unwrap_or(info.backedge);
                let mut inv_assign: Vec<(usize, u8)> = Vec::new();
                let scratch = [XMM0, XMM1, XMM2, XMM3];
                let mut used_slots: Vec<usize> = info.phis.iter().map(|&(_, sl)| sl).collect();
                let mut inv_ok = true;
                for (i, &r) in info.inv_regs.iter().enumerate() {
                    let x = if i < scratch.len() {
                        scratch[i]
                    } else {
                        let mut pick = None;
                        for sl in (0..CACHE_XMM.len()).rev() {
                            if !used_slots.contains(&sl) && !inv_assign.iter().any(|&(_, xx)| xx == CACHE_XMM[sl]) {
                                pick = Some(CACHE_XMM[sl]);
                                used_slots.push(sl);
                                break;
                            }
                        }
                        match pick { Some(x) => x, None => { inv_ok = false; break; } }
                    };
                    inv_assign.push((r, x));
                }
                if inv_ok {
                    for &(r, x) in &inv_assign {
                        let mut reused = false;
                        if r < fast_hdr_incoming.len() {
                            if let Some(e) = fast_hdr_incoming[r] {
                                let sx = CACHE_XMM[e.slot];
                                if sx != x { asm.movsd_xmm_xmm(x, sx); }
                                let exit_live = live_in.get(exit_pc).map(|lv| live_has(lv, r)).unwrap_or(true);
                                if exit_live {
                                    let _ = e.dirty;
                                    asm.movsd_mem_xmm(RBX, reg_disp(r), x);
                                }
                                reused = true;
                            }
                        }
                        if !reused {
                            reload_inv_one(&mut asm, r, x);
                        }
                    }
                    let mut moves: Vec<(u8, u8)> = Vec::new();
                    for &(r, sl) in &info.phis {
                        let e = fast_hdr_incoming.get(r).copied().flatten().unwrap();
                        let dst = CACHE_XMM[sl];
                        let src = CACHE_XMM[e.slot];
                        if dst != src { moves.push((dst, src)); }
                    }
                    if !moves.is_empty() {
                        let candidates = [10u8, 11, 12, 13, 9, 8, 7, 6, 5, 4];
                        let used_x = |x: u8| -> bool {
                            moves.iter().any(|&(d, s)| d == x || s == x)
                                || inv_assign.iter().any(|&(_, xx)| xx == x)
                        };
                        let temp = candidates.iter().copied().find(|&x| !used_x(x)).unwrap_or(10);
                        while !moves.is_empty() {
                            if let Some(pos) = moves.iter().position(|&(d, _)| !moves.iter().any(|&(_, s)| s == d)) {
                                let (d, src) = moves.remove(pos);
                                asm.movsd_xmm_xmm(d, src);
                            } else {
                                let (d, _) = moves[0];
                                asm.movsd_xmm_xmm(temp, d);
                                for m in moves.iter_mut() {
                                    if m.1 == d { m.1 = temp; }
                                }
                            }
                        }
                    }
                    cache.clear();
                    cache.pinned.clear();
                    cache.inv_xmm.clear();
                    for &(r, sl) in &info.phis {
                        if r < cache.regs.len() {
                            cache.regs[r] = Some(CacheEntry { slot: sl, dirty: false });
                        }
                    }
                    for &(r, x) in &inv_assign {
                        cache.inv_xmm.push((r, x));
                    }
                }
            } else {
            cache.clear();
            cache.pinned.clear();
            cache.inv_xmm.clear();
            let hfail = format!("loop_hf{}", pc);
            let has_phis = !loop_infos[li].phis.is_empty();
            let has_hoist = !loop_infos[li].hoisted.is_empty();
            let mut loaded_phi_slots = vec![false; CACHE_XMM.len()];

            for &(r, sl) in &loop_infos[li].phis {
                let pinned_gpr = loop_infos[li].int_pins.iter()
                    .find(|&&(pr, _)| pr == r).map(|&(_, g)| g);
                let is_hidden_for = loop_infos[li].for_base
                    .map(|fb| r == fb + 3 || r == fb + 4).unwrap_or(false);
                if let Some(gpr) = pinned_gpr {
                    if let Some((bits, iv)) = preheader_const_int(proto, &branch_targets, &branch_sources, &loop_infos[li], r) {
                        let x = CACHE_XMM[sl];
                        if bits == 0 {
                            asm.pxor(x, x);
                        } else {
                            asm.mov_imm64(RAX, bits);
                            asm.movq_xmm_r64(x, RAX);
                        }
                        if iv == 0 {
                            asm.xor_r64_r64(gpr, gpr);
                        } else if iv >= 0 && iv <= i32::MAX as i64 {
                            asm.mov_imm64(gpr, iv as u64);
                        } else {
                            asm.mov_imm64(gpr, iv as u64);
                        }
                        if sl < loaded_phi_slots.len() { loaded_phi_slots[sl] = true; }
                        if r < cache.regs.len() {
                            cache.regs[r] = Some(CacheEntry { slot: sl, dirty: false });
                        }
                        continue;
                    }
                }
                if let Some(gpr) = pinned_gpr {
                    if loop_infos[li].int_phis.contains(&r) {
                        let x = CACHE_XMM[sl];
                        asm.movsd_xmm_mem(x, RBX, reg_disp(r));
                        asm.cvttsd2si(gpr, x);
                        asm.cvtsi2sd(XMM1, gpr);
                        asm.ucomisd(x, XMM1);
                        asm.jcc_label(CC_JP, &hfail);
                        asm.jcc_label(CC_NE, &hfail);
                        if sl < loaded_phi_slots.len() { loaded_phi_slots[sl] = true; }
                        if r < cache.regs.len() {
                            cache.regs[r] = Some(CacheEntry { slot: sl, dirty: false });
                        }
                        continue;
                    }
                }
                let direct_phi = pinned_gpr.is_none() && !loop_infos[li].int_phis.contains(&r)
                    && !(is_hidden_for && sl < loaded_phi_slots.len() && loaded_phi_slots[sl]);
                if pinned_gpr.is_none() && is_hidden_for && sl < loaded_phi_slots.len() && loaded_phi_slots[sl] {
                    // Hidden for-loop index/var phis share their initial value and slot.
                } else if direct_phi {
                    asm.movsd_xmm_mem(CACHE_XMM[sl], RBX, reg_disp(r));
                } else {
                    load_reg(&mut asm, RAX, r);
                    asm.movq_xmm_r64(CACHE_XMM[sl], RAX);
                }
                if sl < loaded_phi_slots.len() { loaded_phi_slots[sl] = true; }
                if let Some(gpr) = pinned_gpr {
                    // |x| < 2^52 via raw bit pattern (sign dropped by doubling).
                    // This also rejects NaN, infinities and all tagged non-number
                    // values (their exponent bits double to >= 0x8660...), so no
                    // separate NaN guard is needed for pinned phis.
                    asm.mov_imm64(RCX, 0x8660_0000_0000_0000u64);
                    asm.add_r64_r64(RAX, RAX);
                    asm.cmp_r64_r64(RAX, RCX);
                    asm.jcc_label(CC_AE, &hfail);
                    asm.cvttsd2si(gpr, CACHE_XMM[sl]);
                    if loop_infos[li].int_phis.contains(&r) {
                        // Must be integral as well; check independently of GPR
                        // conversion to avoid a cvttsd2si->cvtsi2sd->ucomisd chain.
                        asm.roundsd_trunc(XMM1, CACHE_XMM[sl]);
                        asm.ucomisd(CACHE_XMM[sl], XMM1);
                        asm.jcc_label(CC_NE, &hfail);
                    }
                    if r < cache.regs.len() {
                        cache.regs[r] = Some(CacheEntry { slot: sl, dirty: false });
                    }
                    continue;
                }
                let is_for_hidden = loop_infos[li].for_base
                    .map(|fb| r == fb + 3 || r == fb + 4).unwrap_or(false);
                let proven_num = types.get(pc).and_then(|v| v.get(r)).copied().map(ty_is_num).unwrap_or(false);
                if !is_for_hidden && !proven_num {
                    asm.ucomisd(CACHE_XMM[sl], CACHE_XMM[sl]);
                    asm.jcc_label(CC_JP, &hfail);
                }
                if r < cache.regs.len() {
                    cache.regs[r] = Some(CacheEntry { slot: sl, dirty: false });
                }
                if loop_infos[li].int_phis.contains(&r) {
                    // Once checked integral, +/-1 updates via IEEE double arithmetic
                    // always stay integral.
                    asm.movq_xmm_r64(XMM0, RAX);
                    asm.cvttsd2si(RDX, XMM0);
                    asm.cvtsi2sd(XMM1, RDX);
                    asm.ucomisd(XMM0, XMM1);
                    asm.jcc_label(CC_JP, &hfail);
                    asm.jcc_label(CC_NE, &hfail);
                }
            }
            for hi in loop_infos[li].hoisted.clone() {
                // Revalidate that the upvalue still holds the expected closure once
                // at loop entry (the loop body contains no operation that can mutate it).
                asm.mov_r64_mem(RAX, R13, 64);
                asm.mov_r64_mem(RAX, RAX, 32);
                asm.mov_r64_mem(RAX, RAX, (hi.upval_idx as i32) * 8);
                asm.mov_r64_mem(RAX, RAX, 16);
                asm.mov_r64_mem(RAX, RAX, 0);
                asm.mov_imm64(RDX, hi.expected);
                asm.cmp_r64_r64(RAX, RDX);
                asm.jcc_label(CC_NE, &hfail);
                store_reg(&mut asm, hi.dest, RAX);
            }
            if let Some(fb) = loop_infos[li].for_base {
                for r in [fb + 1, fb + 2] {
                    if r < cache.regs.len() && cache.regs[r].is_none() {
                        if let Some(sl) = cache.alloc_slot() {
                            asm.movsd_xmm_mem(CACHE_XMM[sl], RBX, reg_disp(r));
                            cache.regs[r] = Some(CacheEntry { slot: sl, dirty: false });
                        }
                    }
                }
            }
            if !loop_infos[li].tbl_regs.is_empty() {
                if loop_infos[li].for_arr {
                    let trs = loop_infos[li].tbl_regs.clone();
                    for (i, tr) in trs.iter().take(2).enumerate() {
                        let (ar, lr) = if i == 0 { (R9, RDI) } else { (R11, R8) };
                        load_reg(&mut asm, RAX, *tr);
                        asm.mov_r64_r64(RDX, RAX);
                        asm.shr_r64_imm(RDX, 48);
                        asm.cmp_imm(RDX, 0x7ffc);
                        asm.jcc_label(CC_NE, &hfail);
                        asm.mov_r64_r64(R10, RAX);
                        asm.and_r64_r64(R10, R15);
                        asm.mov_r64_mem(RDX, R10, 0);
                        asm.bt_r64_imm(RDX, 62);
                        asm.jcc_label(CC_B, &hfail);
                        asm.mov_r64_mem(ar, R10, 32);
                        asm.mov_r64_mem(lr, R10, 40);
                    }
                } else if loop_infos[li].hoist_tbl {
                    let tr = loop_infos[li].tbl_regs[0];
                    let hdr_r10_ok = tc_r10 == Some(tr)
                        || (loop_infos[li].for_base.is_none() && pre_branch_tc_r10 == Some(tr));
                    if !hdr_r10_ok {
                        load_reg(&mut asm, RAX, tr);
                        asm.mov_r64_r64(RDX, RAX);
                        asm.shr_r64_imm(RDX, 48);
                        asm.cmp_imm(RDX, 0x7ffc);
                        asm.jcc_label(CC_NE, &hfail);
                        asm.mov_r64_r64(R10, RAX);
                        asm.and_r64_r64(R10, R15);
                    }
                    asm.mov_r64_mem(RDX, R10, 0);
                    asm.bt_r64_imm(RDX, 62);
                    asm.jcc_label(CC_B, &hfail);
                    if loop_infos[li].hoist_arr {
                        asm.mov_r64_mem(R9, R10, 32);
                        asm.mov_r64_mem(RDI, R10, 40);
                    }
                } else {
                    asm.xor_r64_r64(R10, R10);
                }
                let mut hdr_pin_mask: u8 = 0;
                for &(_, g) in &loop_infos[li].int_pins {
                    if g == RSI { hdr_pin_mask |= 1; }
                    if g == R11 { hdr_pin_mask |= 2; }
                }
                if hdr_pin_mask & 1 == 0 { asm.xor_r64_r64(RSI, RSI); }
            }
            if loop_infos[li].swap_no_bounds {
                let pins = loop_infos[li].int_pins.clone();
                for (_, g) in pins {
                    asm.cmp_r64_r64(g, RDI);
                    asm.jcc_label(CC_A, &hfail);
                }
            }
            if loop_infos[li].int_for_var_step {
                let has_get = (loop_infos[li].header..=loop_infos[li].backedge)
                    .any(|p| opcode::opcode(code[p]) == Op::GetTableRK);
                if has_get {
                    asm.mov_r64_mem(RCX, R10, 72);
                    asm.test_r64_r64(RCX, RCX);
                    asm.jcc_label(CC_NE, &hfail);
                }
                if let Some(fb) = loop_infos[li].for_base {
                    let e_slot = |r: usize| cache.regs.get(r).copied().flatten().map(|e| e.slot);
                    if let (Some(init_sl), Some(step_sl), Some(lim_sl)) =
                        (e_slot(fb + 4), e_slot(fb + 2), e_slot(fb + 1))
                    {
                        let xinit = CACHE_XMM[init_sl];
                        let xstep = CACHE_XMM[step_sl];
                        let xlim = CACHE_XMM[lim_sl];
                        asm.mov_imm64(RCX, 0x8660_0000_0000_0000u64);
                        for x in [xinit, xstep, xlim] {
                            asm.movq_r64_xmm(RAX, x);
                            asm.add_r64_r64(RAX, RAX);
                            asm.cmp_r64_r64(RAX, RCX);
                            asm.jcc_label(CC_AE, &hfail);
                        }
                        // init exact positive integer -> RSI
                        asm.cvttsd2si(RSI, xinit);
                        asm.cvtsi2sd(XMM1, RSI);
                        asm.ucomisd(xinit, XMM1);
                        asm.jcc_label(CC_JP, &hfail);
                        asm.jcc_label(CC_NE, &hfail);
                        asm.test_r64_r64(RSI, RSI);
                        asm.jcc_label(CC_LE, &hfail);
                        // step exact positive integer -> RDX
                        asm.cvttsd2si(RDX, xstep);
                        asm.cvtsi2sd(XMM1, RDX);
                        asm.ucomisd(xstep, XMM1);
                        asm.jcc_label(CC_JP, &hfail);
                        asm.jcc_label(CC_NE, &hfail);
                        asm.test_r64_r64(RDX, RDX);
                        asm.jcc_label(CC_LE, &hfail);
                        // limit exact integer >= init and <= array len -> R8
                        asm.cvttsd2si(R8, xlim);
                        asm.cvtsi2sd(XMM1, R8);
                        asm.ucomisd(xlim, XMM1);
                        asm.jcc_label(CC_JP, &hfail);
                        asm.jcc_label(CC_NE, &hfail);
                        asm.cmp_r64_r64(R8, RSI);
                        asm.jcc_label(CC_L, &hfail);
                        asm.cmp_r64_r64(R8, RDI);
                        asm.jcc_label(CC_A, &hfail);
                    } else {
                        asm.jmp_label(&hfail);
                    }
                }
            }
            if let Some((_, arr, len)) = loop_infos[li].inv_pin {
                asm.mov_r64_mem(R9, R13, arr as i32);
                asm.add_imm(R9, -8);
                asm.mov_r64_mem(RDI, R13, len as i32);
            }
            pin_rsi = false;
            if loop_infos[li].pin_int {
                if let Some(fb) = loop_infos[li].for_base {
                    let e_slot = |r: usize| cache.regs.get(r).copied().flatten().map(|e| e.slot);
                    if let (Some(init_sl), Some(step_sl), Some(lim_sl)) = (e_slot(fb + 4), e_slot(fb + 2), e_slot(fb + 1)) {
                        let init_x = CACHE_XMM[init_sl];
                        let lim_x = CACHE_XMM[lim_sl];
                        let _ = step_sl;
                        // Require |init| < 2^52 and |limit| < 2^52: (bits<<1) < 2*2^52.
                        // Step is statically known to be exactly 1.0 (integer-typed
                        // loop index), so RSI += 1 tracks the IEEE double index.
                        asm.mov_imm64(RCX, 0x8660_0000_0000_0000u64);
                        for x in [init_x, lim_x] {
                            asm.movq_r64_xmm(RAX, x);
                            asm.add_r64_r64(RAX, RAX);
                            asm.cmp_r64_r64(RAX, RCX);
                            asm.jcc_label(CC_AE, &hfail);
                        }
                        asm.cvttsd2si(RSI, init_x);
                        if loop_infos[li].shift_arr || loop_infos[li].int_pure {
                            asm.cvtsi2sd(XMM1, RSI);
                            asm.ucomisd(init_x, XMM1);
                            asm.jcc_label(CC_JP, &hfail);
                            asm.jcc_label(CC_NE, &hfail);
                        }
                        if loop_infos[li].int_pure {
                            asm.cvttsd2si(R10, lim_x);
                            asm.cvtsi2sd(XMM1, R10);
                            asm.ucomisd(lim_x, XMM1);
                            asm.jcc_label(CC_JP, &hfail);
                            asm.jcc_label(CC_NE, &hfail);
                        }
                        pin_rsi = true;
                        if loop_infos[li].inv_pin.is_some() {
                            asm.test_r64_r64(RSI, RSI);
                            asm.jcc_label(CC_LE, &hfail);
                            // Limit must be an exact positive integer <= array len so
                            // every loop index is a valid array index without a
                            // per-iteration bounds check.
                            asm.cvttsd2si(R10, lim_x);
                            asm.cvtsi2sd(XMM1, R10);
                            asm.ucomisd(lim_x, XMM1);
                            asm.jcc_label(CC_NE, &hfail);
                            asm.test_r64_r64(R10, R10);
                            asm.jcc_label(CC_LE, &hfail);
                            asm.cmp_r64_r64(R10, RDI);
                            asm.jcc_label(CC_NE, &hfail);
                        }
                    }
                }
            }
            if !loop_infos[li].inv_regs.is_empty() {
                let scratch = [XMM0, XMM1, XMM2, XMM3];
                for (i, &r) in loop_infos[li].inv_regs.iter().enumerate() {
                    // Type analysis guarantees numeric stack values here
                    // (JIT entry guards / opt-numeric gets / spec deopt).
                    let x = if i < scratch.len() {
                        scratch[i]
                    } else {
                        let mut pick = None;
                        for sl in (0..CACHE_XMM.len()).rev() {
                            if !cache.slot_used(sl) { pick = Some(CACHE_XMM[sl]); break; }
                        }
                        match pick { Some(x) => x, None => break }
                    };
                    reload_inv_one(&mut asm, r, x);
                    cache.inv_xmm.push((r, x));
                }
            }
            if !loop_infos[li].leaf_pre_consts.is_empty() {
                let scratch = [XMM0, XMM1, XMM2, XMM3];
                let base = loop_infos[li].inv_regs.len();
                for (i, &bits) in loop_infos[li].leaf_pre_consts.iter().enumerate() {
                    let off = 152i32 + (i as i32) * 8;
                    let x = scratch[base + i];
                    asm.mov_imm64(RAX, bits);
                    asm.mov_mem_r64(R13, off, RAX);
                    asm.movq_xmm_r64(x, RAX);
                    cache.inv_xmm.push((INV_CTX_FLAG | (off as usize), x));
                }
            }
            for &(_pc, dst, src) in &loop_infos[li].pre_moves {
                load_reg(&mut asm, RAX, src);
                store_reg(&mut asm, dst, RAX);
            }
            asm.jmp_label(&hbody);
            if has_phis || has_hoist || loop_infos[li].pin_int || loop_infos[li].hoist_tbl || loop_infos[li].for_arr {
                asm.label(&hfail);
                if let Some((_, _, phi, src, _, kbits)) = loop_infos[li].pre_cancel {
                    load_reg(&mut asm, RAX, src);
                    asm.movq_xmm_r64(XMM0, RAX);
                    asm.mov_imm64(RAX, kbits);
                    asm.movq_xmm_r64(XMM1, RAX);
                    asm.addsd(XMM0, XMM1);
                    asm.subsd(XMM0, XMM1);
                    asm.movsd_mem_xmm(RBX, reg_disp(phi), XMM0);
                }
                emit_deopt(&mut asm, pc);
                has_deopt = true;
            }
            if loop_infos[li].hoist_tbl { asm.align(64); } else { asm.align(32); }
            }
            asm.label(&hbody);
            active_loop = Some(li);
            active_int_pins = loop_infos[li].int_pins.clone();
            cache.pinned = loop_infos[li].phis.clone();
            active_phi = vec![None; proto.max_stack.max(1)];
            for &(r, sl) in &loop_infos[li].phis {
                if r < active_phi.len() { active_phi[r] = Some(sl); }
            }
            tc_r10 = loop_infos[li].tbl_regs.get(0).copied();
            tc_r10_pc = pc;
            tc_rsi = loop_infos[li].tbl_regs.get(1).copied();
            tc_rsi_pc = pc;
            cse_last = None; field_verified = None;
            rk_cse = None;
            if let Some(&(bs, ep)) = rot_candidates.get(&pc) {
                rot_capture = Some(RotCapture { header: pc, start: asm.buf.len(), body_start: bs, exit_pc: ep });
            }
        }
        if let Some(nf) = nested_for_int {
            if pc == nf.header {
                let hfail = format!("nfor_hf{}", pc);
                let hbody = format!("pc{}_body", pc);
                let fb = nf.for_base;
                let tr = nf.tbl;
                load_reg(&mut asm, RAX, tr);
                asm.mov_r64_r64(RDX, RAX);
                asm.shr_r64_imm(RDX, 48);
                asm.cmp_imm(RDX, 0x7ffc);
                asm.jcc_label(CC_NE, &hfail);
                asm.mov_r64_r64(R10, RAX);
                asm.and_r64_r64(R10, R15);
                asm.mov_r64_mem(RDX, R10, 0);
                asm.bt_r64_imm(RDX, 62);
                asm.jcc_label(CC_B, &hfail);
                asm.mov_r64_mem(RCX, R10, 72);
                asm.test_r64_r64(RCX, RCX);
                asm.jcc_label(CC_NE, &hfail);
                asm.mov_r64_mem(R9, R10, 32);
                asm.mov_r64_mem(RDI, R10, 40);
                asm.movsd_xmm_mem(XMM0, RBX, reg_disp(fb + 4));
                asm.movsd_xmm_mem(XMM1, RBX, reg_disp(fb + 1));
                asm.movsd_xmm_mem(XMM2, RBX, reg_disp(fb + 2));
                asm.mov_imm64(RCX, 0x8660_0000_0000_0000u64);
                for x in [XMM0, XMM1, XMM2] {
                    asm.movq_r64_xmm(RAX, x);
                    asm.add_r64_r64(RAX, RAX);
                    asm.cmp_r64_r64(RAX, RCX);
                    asm.jcc_label(CC_AE, &hfail);
                }
                asm.cvttsd2si(R11, XMM0);
                asm.cvtsi2sd(XMM3, R11);
                asm.ucomisd(XMM0, XMM3);
                asm.jcc_label(CC_JP, &hfail);
                asm.jcc_label(CC_NE, &hfail);
                asm.test_r64_r64(R11, R11);
                asm.jcc_label(CC_LE, &hfail);
                asm.cvttsd2si(RAX, XMM2);
                asm.cvtsi2sd(XMM3, RAX);
                asm.ucomisd(XMM2, XMM3);
                asm.jcc_label(CC_JP, &hfail);
                asm.jcc_label(CC_NE, &hfail);
                asm.cmp_imm(RAX, 1);
                asm.jcc_label(CC_NE, &hfail);
                asm.cvttsd2si(RAX, XMM1);
                asm.cvtsi2sd(XMM3, RAX);
                asm.ucomisd(XMM1, XMM3);
                asm.jcc_label(CC_JP, &hfail);
                asm.jcc_label(CC_NE, &hfail);
                asm.test_r64_r64(RAX, RAX);
                asm.jcc_label(CC_LE, &hfail);
                asm.cmp_r64_r64(RAX, RDI);
                asm.jcc_label(CC_NE, &hfail);
                asm.cmp_r64_r64(R11, RAX);
                asm.jcc_label(CC_G, &hfail);
                asm.jmp_label(&hbody);
                asm.label(&hfail);
                emit_deopt(&mut asm, pc);
                has_deopt = true;
                asm.label(&hbody);
            }
            if pc == nf.true_pc {
                asm.pxor(4u8, 4u8);
                asm.cvtsi2sd(4u8, R11);
                asm.movsd_mem_xmm(RBX, reg_disp(nf.for_base + 3), 4u8);
                asm.movsd_mem_xmm(RBX, reg_disp(nf.for_base + 4), 4u8);
            }
        }
        let fused_loop_cmp = cache_enabled
            && matches!(op, Op::Eq | Op::Lt | Op::Le)
            && active_loop.map(|li| !loop_infos[li].phis.is_empty()).unwrap_or(false)
            && branch_fusion_target(pc, code, &live_in, &fused_skip).is_some();
        let fused_safe_cmp = cache_enabled && !fused_loop_cmp
            && matches!(op, Op::Eq | Op::Lt | Op::Le)
            && branch_fusion_target(pc, code, &live_in, &fused_skip).is_some()
            && {
                let operand_ok = |f: usize| -> bool {
                    if f & 0x100 != 0 {
                        proto_const_num(proto, f)
                    } else {
                        let r = f & 0xff;
                        cache.regs.get(r).copied().flatten().is_some()
                            || cache.inv_reg(r).is_some()
                            || ty_is_num(operand_ty(proto, tys, f))
                    }
                };
                operand_ok(b) && operand_ok(c)
            };
        let cache_pure = matches!(op, Op::Move | Op::LoadK | Op::LoadBool | Op::LoadNil | Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod | Op::Unm | Op::GetTableRK | Op::SetTableRK | Op::GetUpVal | Op::Call)
            || (active_loop.is_some() && matches!(op, Op::ForLoop | Op::Jmp))
            || fused_loop_cmp || fused_safe_cmp;
        if cache_enabled && !cache_pure && op != Op::Return && cache.has_any() {
            flush_cache_all(&mut asm, &mut cache);
        }
        match op {
            Op::Move => {
                let br = b & 0xff;
                if arg_move_skip.contains(&pc)
                    && !active_int_pins.iter().any(|&(r, _)| r == a)
                    && active_loop.and_then(|li| loop_infos[li].phis.iter().find(|&&(r, _)| r == a)).is_none()
                {
                    if a < cache.regs.len() { cache.regs[a] = None; cache.pending[a] = None; }
                    if a < reg_leaf.len() { reg_leaf[a] = None; }
                    rax_holds_reg = None;
                    rax_unstored_reg = None;
                    pc += 1;
                    continue;
                }
                if active_loop.map(|li| loop_infos[li].pre_moves.iter().any(|&(mp, _, _)| mp == pc)).unwrap_or(false) {
                    if a < cache.regs.len() { cache.regs[a] = None; cache.pending[a] = None; }
                    if a < reg_leaf.len() { reg_leaf[a] = None; }
                    rax_holds_reg = None;
                    rax_unstored_reg = None;
                    pc += 1;
                    continue;
                }
                if active_loop.is_some() && skip_fn_move.contains_key(&pc) {
                    if a < cache.regs.len() { cache.regs[a] = None; cache.pending[a] = None; }
                    if a < reg_leaf.len() { reg_leaf[a] = None; }
                    rax_holds_reg = None;
                    rax_unstored_reg = None;
                    pc += 1;
                    continue;
                }

                if (b & 0x100) == 0 && a == br {
                    // self-move no-op (also used by compiler for erased lvalue reads)
                    if !branch_targets.contains(&pc) && !branch_targets.contains(&(pc + 1)) {
                        rax_holds_reg = incoming_rax;
                        rax_table_verified = incoming_rax_table;
                        rax_unstored_reg = incoming_unstored;
                    }
                } else {
                let b_ty = tys.get(br).copied().unwrap_or(Ty::Unknown);
                let move_phi_fs = active_phi.get(a).and_then(|x| *x);
                if !cache_enabled {
                    load_reg(&mut asm, RAX, br);
                    store_reg(&mut asm, a, RAX);
                } else if let Some(Some(e)) = cache.regs.get(br).copied() {
                    if let Some(fs) = move_phi_fs {
                        if e.slot != fs {
                            asm.movsd_xmm_xmm(CACHE_XMM[fs], CACHE_XMM[e.slot]);
                        }
                        cache.regs[a] = Some(CacheEntry { slot: fs, dirty: e.dirty });
                    } else {
                        cache.regs[a] = Some(e);
                    }
                } else if ty_is_num(b_ty) {
                    let slot;
                    if let Some(fs) = move_phi_fs {
                        slot = fs;
                    } else {
                        if cache.free_count() < 1 {
                            flush_cache_all(&mut asm, &mut cache);
                        }
                        slot = cache.alloc_slot().unwrap();
                    }
                    let x = CACHE_XMM[slot];
                    if let Some(inv) = cache.inv_reg(br) {
                        if inv != x { asm.movsd_xmm_xmm(x, inv); }
                    } else {
                        asm.movsd_xmm_mem(x, RBX, reg_disp(br));
                    }
                    cache.regs[a] = Some(CacheEntry { slot, dirty: false });
                } else {
                    // A raw non-numeric Move does not invalidate unrelated
                    // numeric cache entries. Only flush if its destination is
                    // itself cached/pinned, otherwise just drop that entry.
                    let dst_cached = cache.regs.get(a).copied().flatten().is_some()
                        || active_phi.get(a).and_then(|x| *x).is_some();
                    if dst_cached {
                        if cache.has_any() { flush_cache_all(&mut asm, &mut cache); }
                    } else if a < cache.regs.len() {
                        cache.regs[a] = None;
                    }
                    load_reg(&mut asm, RAX, br);
                    store_reg(&mut asm, a, RAX);
                }
                }
                if a < reg_leaf.len() {
                    reg_leaf[a] = if b & 0x100 == 0 {
                        reg_leaf.get(br).copied().flatten()
                    } else { None };
                }
                if let Some(&(_, gpr)) = active_int_pins.iter().find(|&&(r, _)| r == a) {
                    if let Some(Some(e)) = cache.regs.get(a).copied() {
                        asm.cvttsd2si(gpr, CACHE_XMM[e.slot]);
                    } else {
                        load_reg(&mut asm, RAX, a);
                        asm.movq_xmm_r64(XMM0, RAX);
                        asm.cvttsd2si(gpr, XMM0);
                    }
                }
            }
            Op::LoadK => {
                let kidx = ((ins >> 14) & 0x3ffff) as usize;
                let kv = proto.constants.get(kidx).copied().unwrap_or(NIL);
                if cache_enabled && !is_tagged(kv)
                    && !live_in.get((pc + 1).min(code.len())).map(|lv| live_has(lv, a)).unwrap_or(true)
                    && !loop_infos.iter().any(|li| li.header == pc + 1)
                {
                    // Dead constant load (e.g. constant already folded as K
                    // operand of the next instruction): skip entirely.
                    if a < cache.regs.len() { cache.regs[a] = None; }
                    if a < reg_leaf.len() { reg_leaf[a] = None; }
                    let fused_entry = branch_sources.get(&pc)
                        .map(|srcs| !srcs.is_empty() && srcs.iter().all(|s| skipped_pcs.contains(s)))
                        .unwrap_or(false);
                    if !branch_targets.contains(&pc) || fused_entry {
                        rax_holds_reg = incoming_rax;
                        rax_table_verified = incoming_rax_table;
                    }
                } else if !cache_enabled {
                    asm.mov_r64_mem(RAX, R12, reg_disp(kidx));
                    store_reg(&mut asm, a, RAX);
                } else if !is_tagged(kv) {
                    let slot;
                    if let Some(fs) = active_phi.get(a).and_then(|x| *x) {
                        slot = fs;
                    } else {
                        if cache.free_count() < 1 {
                            flush_cache_all(&mut asm, &mut cache);
                        }
                        slot = cache.alloc_slot().unwrap();
                    }
                    let x = CACHE_XMM[slot];
                    asm.movsd_xmm_mem(x, R12, reg_disp(kidx));
                    cache.regs[a] = Some(CacheEntry { slot, dirty: false });
                } else {
                    if cache.has_any() {
                        flush_cache_all(&mut asm, &mut cache);
                    }
                    asm.mov_r64_mem(RAX, R12, reg_disp(kidx));
                    store_reg(&mut asm, a, RAX);
                }
            }
            Op::LoadBool => {
                if cache_enabled {
                    if a < cache.regs.len() { cache.regs[a] = None; }
                }
                if fused_set_const.contains_key(&(pc + 1)) {
                    // Value is materialized only on SetTableRK cold paths.
                } else {
                    asm.mov_imm64(RAX, if b != 0 { TRUE } else { FALSE });
                    store_reg(&mut asm, a, RAX);
                }
                if c != 0 {
                    asm.jmp_label(&format!("pc{}", pc + 2));
                }
            }
            Op::LoadNil => {
                if cache_enabled {
                    for i in 0..=b {
                        if a + i < cache.regs.len() { cache.regs[a + i] = None; }
                    }
                }
                for i in 0..=b {
                    asm.mov_imm64(RAX, NIL);
                    store_reg(&mut asm, a + i, RAX);
                }
            }
            Op::GetUpVal => {
                let hoist_skip = loop_infos.iter().any(|li| li.hoisted.iter().any(|hi| hi.guv_pc == pc));
                if hoist_skip {
                    skip_until = pc + 2;
                } else {
                let mut g_dst = a;
                let mut g_fuse = false;
                if let Some(t) = move_fusion_target(pc, a, code, &branch_targets, &live_in) {
                    g_dst = t; g_fuse = true;
                }
                let mut uleaf: Option<(*mut Proto, Value)> = None;
                if !closure.is_null() {
                    unsafe {
                        if let Some(&uvp) = (&*closure).upvals.get(b as usize) {
                            if !uvp.is_null() {
                                let uv = *(*uvp).value_ptr;
                                if tag_of(uv) == TAG_FUNCTION {
                                    let cp = payload(uv) as *mut u8;
                                    if !cp.is_null() && (*(cp as *mut GcHeader)).kind == GcKind::Closure {
                                        let cl = cp as *mut LuaClosure;
                                        let lp = (&*cl).proto;
                                        if !lp.is_null() && inline_leaf_supported(&*lp) {
                                            uleaf = Some((lp, uv));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                if cache_enabled {
                    if a < cache.regs.len() { cache.regs[a] = None; }
                    if g_fuse && g_dst < cache.regs.len() { cache.regs[g_dst] = None; }
                }
                reg_leaf[a] = uleaf;
                if g_fuse && g_dst < reg_leaf.len() {
                    reg_leaf[g_dst] = uleaf;
                }
                asm.mov_r64_mem(RAX, R13, 64);
                asm.mov_r64_mem(RAX, RAX, 32);
                asm.mov_r64_mem(RAX, RAX, (b as i32) * 8);
                asm.mov_r64_mem(RAX, RAX, 16);
                asm.mov_r64_mem(RAX, RAX, 0);
                store_reg(&mut asm, g_dst, RAX);
                if g_fuse { skip_until = pc + 2; }
                }
            }

            Op::SetUpVal => {
                load_reg(&mut asm, RAX, a);
                asm.mov_r64_mem(RCX, R13, 64);
                asm.mov_r64_mem(RCX, RCX, 32);
                asm.mov_r64_mem(RCX, RCX, (b as i32) * 8);
                asm.mov_r64_mem(RCX, RCX, 16);
                asm.mov_mem_r64(RCX, 0, RAX);
            }
            Op::GetGlobal => {
                emit_helper_checked_pin(&mut asm, jit_get_global as usize, &[a as u64, ((ins >> 14) & 0x3ffff) as u64], "jit_err", pin_mask_of(pin_rsi, &active_int_pins));
            }
            Op::SetGlobal => {
                let _ = emit_helper_call_interm(&mut asm, jit_set_global as usize, &[a as u64, ((ins >> 14) & 0x3ffff) as u64], &mut err_patch, &mut err_label_count, pin_mask_of(pin_rsi, &active_int_pins));
            }
            Op::NewTable => {
                let _ = emit_helper_call_interm(&mut asm, jit_new_table as usize, &[a as u64, b as u64, c as u64], &mut err_patch, &mut err_label_count, pin_mask_of(pin_rsi, &active_int_pins));
            }
            Op::Closure => {
                let pidx = ((c as usize) << 9) | (b & 0x1ff);
                let nup = {
                    let pp = &*proto;
                    pp.protos.get(pidx).map(|&p| unsafe { (*p).upvals_info.len() }).unwrap_or(0)
                };
                let _ = emit_helper_call_interm(&mut asm, jit_closure as usize, &[a as u64, pidx as u64, pc as u64], &mut err_patch, &mut err_label_count, pin_mask_of(pin_rsi, &active_int_pins));
                let next = pc + 1 + nup;
                asm.jmp_label(&format!("pc{}", next.min(code.len())));
                skip_until = next;
            }
            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod | Op::Pow => {
                if (op == Op::Add || op == Op::Sub) && active_loop.is_none() {
                    let pcancel = loop_infos.iter().find_map(|li| li.pre_cancel)
                        .filter(|&(apc, spc, _, _, _, _)| pc == apc || pc == spc);
                    if let Some((apc, spc, phi, src, tmp, kbits)) = pcancel {
                        if pc == apc {
                            if cache.has_pending() {
                                materialize_pending_fields(&mut asm, &mut cache, &mut active_group);
                            }
                            if cache.has_pending_arr() {
                                materialize_pending_arr(&mut asm, &mut cache);
                            }
                            let cold = format!("pcancel{}", pc);
                            load_reg(&mut asm, RAX, src);
                            asm.mov_r64_r64(RDX, RAX);
                            asm.and_r64_r64(RDX, R14);
                            asm.cmp_r64_r64(RDX, R14);
                            asm.jcc_label(CC_E, &cold);
                            let snap = if cache_enabled { cache_snapshot(&cache) } else { Vec::new() };
                            deferred.push(Deferred::DeoptFlush { label: cold, flush: snap, pc, copies: Vec::new() });
                            has_deopt = true;
                            for rr in [tmp, src] {
                                if rr < cache.regs.len() {
                                    cache.regs[rr] = None;
                                    cache.pending[rr] = None;
                                    cache.pending_arr[rr] = None;
                                }
                            }
                            rax_holds_reg = None; rax_unstored_reg = None; rax_table_verified = false;
                            pc += 1;
                            continue;
                        } else {
                            load_reg(&mut asm, RAX, src);
                            store_reg(&mut asm, phi, RAX);
                            for rr in [phi, tmp] {
                                if rr < cache.regs.len() {
                                    cache.regs[rr] = None;
                                    cache.pending[rr] = None;
                                    cache.pending_arr[rr] = None;
                                }
                            }
                            rax_holds_reg = Some(phi); rax_unstored_reg = None; rax_table_verified = false;
                            cse_last = None; field_verified = None; rk_cse = None;
                            pc += 1;
                            continue;
                        }
                        let _ = (spc, kbits);
                    }
                }
                if op == Op::Pow {
                    if cache.has_any() { flush_cache_all(&mut asm, &mut cache); }
                    emit_helper_checked_pin(&mut asm, jit_arith_slow as usize, &[(op as u64), a as u64, b as u64, c as u64], "jit_err", pin_mask_of(pin_rsi, &active_int_pins));
                } else {
                    let mut ar_dst = a;
                    let mut ar_fuse = false;
                    if let Some(t) = move_fusion_target(pc, a, code, &branch_targets, &live_in) {
                        ar_dst = t;
                        ar_fuse = true;
                    }
                    let bt = operand_ty(proto, tys, b);
                    let ct = operand_ty(proto, tys, c);
                    let both_num = ty_is_num(bt) && ty_is_num(ct);
                    // Fold the common complex-square update sequence
                    //   t0 = Tr - Ti; t1 = t0 + Cr; Zr = t1;
                    //   t2 = Zr * Zr; Tr = t2
                    // into a scratch-slot computation so the recurrence does not
                    // bounce through the Zr/Tr phi slots on the critical path.
                    if cache_enabled && active_loop.is_some() && pc + 5 <= code.len()
                        && !branch_targets.contains(&(pc + 1)) && !branch_targets.contains(&(pc + 2))
                        && !branch_targets.contains(&(pc + 3)) && !branch_targets.contains(&(pc + 4))
                        && !branch_targets.contains(&(pc + 5))
                    {
                        let i0 = code[pc];
                        let i1 = code[pc + 1];
                        let i2 = code[pc + 2];
                        let i3 = code[pc + 3];
                        let i4 = code[pc + 4];
                        let o0 = opcode::opcode(i0);
                        let o1 = opcode::opcode(i1);
                        let o2 = opcode::opcode(i2);
                        let o3 = opcode::opcode(i3);
                        let o4 = opcode::opcode(i4);
                        if matches!(o0, Op::Add | Op::Sub) && matches!(o1, Op::Add | Op::Sub)
                            && o2 == Op::Move && o3 == Op::Mul && o4 == Op::Move
                        {
                            let t0 = opcode::a(i0) as usize;
                            let b0f = opcode::b(i0) as usize;
                            let c0f = opcode::c(i0) as usize;
                            let t1 = opcode::a(i1) as usize;
                            let b1f = opcode::b(i1) as usize;
                            let c1f = opcode::c(i1) as usize;
                            let a2 = opcode::a(i2) as usize;
                            let b2f = opcode::b(i2) as usize;
                            let t2 = opcode::a(i3) as usize;
                            let b3f = opcode::b(i3) as usize;
                            let c3f = opcode::c(i3) as usize;
                            let a4 = opcode::a(i4) as usize;
                            let b4f = opcode::b(i4) as usize;
                            let regf = |f: usize| -> Option<usize> { if f & 0x100 == 0 { Some(f & 0xff) } else { None } };
                            let ok_fields = b0f & 0x100 == 0 && c0f & 0x100 == 0
                                && b1f & 0x100 == 0
                                && b2f & 0x100 == 0 && b3f & 0x100 == 0 && c3f & 0x100 == 0
                                && b4f & 0x100 == 0;
                            if ok_fields && b1f == t0 && b2f == t1 && b3f == a2 && c3f == a2 && b4f == t2
                                && t0 != a2 && t0 != a4 && t1 != a2 && t1 != a4 && t2 != a2 && t2 != a4
                                && active_phi.get(t0).and_then(|x| *x).is_none()
                                && active_phi.get(t1).and_then(|x| *x).is_none()
                                && active_phi.get(t2).and_then(|x| *x).is_none()
                            {
                                let zr_slot = active_phi.get(a2).and_then(|x| *x);
                                let tr_slot = active_phi.get(a4).and_then(|x| *x);
                                let b0r = regf(b0f).unwrap();
                                let c0r = regf(c0f).unwrap();
                                let c1r = regf(c1f);
                                let after = live_in.get(pc + 5);
                                let temp_dead = after.map(|lv| !live_has(lv, t0) && !live_has(lv, t1) && !live_has(lv, t2)).unwrap_or(false);
                                let b0_ok = cache.regs.get(b0r).copied().flatten().is_some() || cache.inv_reg(b0r).is_some();
                                let c0_ok = cache.regs.get(c0r).copied().flatten().is_some() || cache.inv_reg(c0r).is_some();
                                let c1_ok = if c1f & 0x100 != 0 {
                                    proto_const_num(proto, c1f) || cache.inv_reg(INV_CONST_FLAG | (c1f & 0xff)).is_some()
                                } else {
                                    let cr = c1r.unwrap();
                                    cache.regs.get(cr).copied().flatten().is_some() || cache.inv_reg(cr).is_some()
                                };
                                if let (Some(zs), Some(ts)) = (zr_slot, tr_slot) {
                                    if zs != ts && temp_dead && b0_ok && c0_ok && c1_ok
                                        && !cache.has_pending() && !cache.has_pending_arr()
                                    {
                                        if let Some(tmp_slot) = cache.alloc_slot() {
                                            let tmp = CACHE_XMM[tmp_slot];
                                            let zr_x = CACHE_XMM[zs];
                                            let tr_x = CACHE_XMM[ts];
                                            cache_source_to_xmm(&mut asm, proto, &cache, b0f, tmp);
                                            cache_apply_second(&mut asm, &cache, c0f, tmp, o0);
                                            cache_apply_second(&mut asm, &cache, c1f, tmp, o1);
                                            asm.movsd_xmm_xmm(tr_x, tmp);
                                            asm.mulsd(tr_x, tr_x);
                                            asm.movsd_xmm_xmm(zr_x, tmp);
                                            for rr in [t0, t1, t2] {
                                                if rr < cache.regs.len() {
                                                    cache.regs[rr] = None;
                                                    cache.pending[rr] = None;
                                                    cache.pending_arr[rr] = None;
                                                }
                                            }
                                            for (rr, sl) in [(a2, zs), (a4, ts)] {
                                                if rr < cache.regs.len() {
                                                    cache.regs[rr] = Some(CacheEntry { slot: sl, dirty: true });
                                                    cache.pending[rr] = None;
                                                    cache.pending_arr[rr] = None;
                                                }
                                            }
                                            rax_holds_reg = None;
                                            rax_unstored_reg = None;
                                            rax_table_verified = false;
                                            cse_last = None;
                                            field_verified = None;
                                            rk_cse = None;
                                            pc += 5;
                                            continue;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if cache_enabled && cache.has_pending_arr()
                        && matches!(op, Op::Add | Op::Sub | Op::Mul | Op::Div)
                    {
                        let br = if b & 0x100 == 0 { (b & 0xff) as usize } else { usize::MAX };
                        let cr = if c & 0x100 == 0 { (c & 0xff) as usize } else { usize::MAX };
                        let bp = cache.pending_arr.get(br).copied().flatten();
                        let cp = cache.pending_arr.get(cr).copied().flatten();
                        let phi_fs0 = active_phi.get(ar_dst).and_then(|x| *x);
                        let only_one = (bp.is_some() ^ cp.is_some())
                            && cache.pending_arr.iter().filter(|p| p.is_some()).count() == 1;
                        let other_f0 = if cp.is_some() { b } else { c };
                        let other_cached = if other_f0 & 0x100 != 0 {
                            proto_const_num(proto, other_f0)
                        } else {
                            let or = (other_f0 & 0xff) as usize;
                            cache.regs.get(or).copied().flatten().is_some() || cache.inv_reg(or).is_some()
                        };
                        if !ar_fuse && only_one && phi_fs0.is_none() && other_cached {
                            let (field_f, other_f, (base, idx)) = if let Some(pp) = cp {
                                (c, b, pp)
                            } else {
                                (b, c, bp.unwrap())
                            };
                            let fr = (field_f & 0xff) as usize;
                            let field_slot = cache.regs.get(fr).copied().flatten().map(|e| e.slot).unwrap_or(0);
                            let after = live_in.get((pc + 1).min(code.len()));
                            let dead_after = |r: usize| after.map(|lv| !live_has(lv, r)).unwrap_or(false);
                            let mut dst_slot = field_slot;
                            let mut reused_other = false;
                            if other_f & 0x100 == 0 {
                                let or = (other_f & 0xff) as usize;
                                if let Some(oe) = cache.regs.get(or).copied().flatten() {
                                    if oe.slot != field_slot {
                                        let mut refs = 0usize;
                                        for ent in cache.regs.iter() {
                                            if let Some(ce) = ent {
                                                if ce.slot == oe.slot { refs += 1; }
                                            }
                                        }
                                        if refs == 1 && (ar_dst == or || dead_after(or)) {
                                            dst_slot = oe.slot;
                                            reused_other = true;
                                        }
                                    }
                                }
                            }
                            let dst_xmm = CACHE_XMM[dst_slot];
                            if !reused_other {
                                cache_source_to_xmm(&mut asm, proto, &cache, other_f, dst_xmm);
                            }
                            match op {
                                Op::Add => asm.addsd_mem_idx(dst_xmm, base, idx, 0),
                                Op::Sub => asm.subsd_mem_idx(dst_xmm, base, idx, 0),
                                Op::Mul => asm.mulsd_mem_idx(dst_xmm, base, idx, 0),
                                _ => asm.divsd_mem_idx(dst_xmm, base, idx, 0),
                            }
                            if fr < cache.regs.len() {
                                cache.regs[fr] = None;
                                cache.pending_arr[fr] = None;
                            }
                            if reused_other {
                                let or = (other_f & 0xff) as usize;
                                if or != ar_dst && or != fr && or < cache.regs.len() {
                                    cache.regs[or] = None;
                                }
                            }
                            if ar_dst != a && a < cache.regs.len() {
                                cache.regs[a] = None;
                            }
                            if ar_dst < cache.regs.len() {
                                cache.regs[ar_dst] = Some(CacheEntry { slot: dst_slot, dirty: true });
                                cache.pending[ar_dst] = None;
                            }
                            pc += 1;
                            continue;
                        } else {
                            materialize_pending_arr(&mut asm, &mut cache);
                        }
                    }
                    if cache_enabled && cache.has_pending() {
                        let bpend = if b & 0x100 == 0 { cache.pending.get((b & 0xff) as usize).copied().flatten() } else { None };
                        let cpend = if c & 0x100 == 0 { cache.pending.get((c & 0xff) as usize).copied().flatten() } else { None };
                        let only_one = (bpend.is_some() ^ cpend.is_some())
                            && cache.pending.iter().filter(|p| p.is_some()).count() == 1;
                        let foldable_op = if cpend.is_some() {
                            matches!(op, Op::Add | Op::Sub | Op::Mul | Op::Div)
                        } else {
                            matches!(op, Op::Add | Op::Mul)
                        };
                        let phi_fs = active_phi.get(ar_dst).and_then(|x| *x);
                        if bpend.is_none() && cpend.is_none() && both_num && !ar_fuse {
                            // Intervening numeric arithmetic that does not touch the
                            // deferred field: leave the pending load in place.
                        } else if both_num && !ar_fuse && only_one && foldable_op && phi_fs.is_none() {
                            let (field_f, other_f, pf) = if let Some(p) = cpend { (c, b, p) } else { (b, c, bpend.unwrap()) };
                            let fr = (field_f & 0xff) as usize;
                            let field_slot = cache.regs.get(fr).copied().flatten().map(|e| e.slot).unwrap_or(0);
                            let after = live_in.get((pc + 1).min(code.len()));
                            let dead_after = |r: usize| after.map(|lv| !live_has(lv, r)).unwrap_or(false);
                            let mut dst_slot = field_slot;
                            let mut reused_other = false;
                            if other_f & 0x100 == 0 {
                                let or = (other_f & 0xff) as usize;
                                if let Some(oe) = cache.regs.get(or).copied().flatten() {
                                    if cache.pending.get(or).copied().flatten().is_none() && oe.slot != field_slot {
                                        let mut refs = 0usize;
                                        for ent in cache.regs.iter() {
                                            if let Some(ce) = ent {
                                                if ce.slot == oe.slot { refs += 1; }
                                            }
                                        }
                                        if refs == 1 && (ar_dst == or || dead_after(or)) {
                                            dst_slot = oe.slot;
                                            reused_other = true;
                                        }
                                    }
                                }
                            }
                            let dst_xmm = CACHE_XMM[dst_slot];
                            if !reused_other {
                                cache_source_to_xmm(&mut asm, proto, &cache, other_f, dst_xmm);
                            }
                            let doff = asm.buf.len() + 5;
                            match op {
                                Op::Add => asm.addsd_mem_disp32(dst_xmm, R9, 0),
                                Op::Sub => asm.subsd_mem_disp32(dst_xmm, R9, 0),
                                Op::Mul => asm.mulsd_mem_disp32(dst_xmm, R9, 0),
                                _ => asm.divsd_mem_disp32(dst_xmm, R9, 0),
                            }
                            if let Some(gr) = active_group.as_mut() {
                                if let Some(site) = gr.sites.get_mut(pf.site) {
                                    site.patch_off = doff; site.patch_disp = true;
                                }
                            }
                            if fr < cache.regs.len() {
                                cache.regs[fr] = None;
                                cache.pending[fr] = None;
                            }
                            if reused_other {
                                let or = (other_f & 0xff) as usize;
                                if or != ar_dst && or != fr && or < cache.regs.len() {
                                    cache.regs[or] = None;
                                    cache.pending[or] = None;
                                }
                            }
                            if ar_dst != a && a < cache.regs.len() {
                                cache.regs[a] = None;
                                cache.pending[a] = None;
                            }
                            if ar_dst < cache.regs.len() {
                                cache.regs[ar_dst] = Some(CacheEntry { slot: dst_slot, dirty: true });
                                cache.pending[ar_dst] = None;
                            }
                            pc += 1;
                            continue;
                        } else {
                            materialize_pending_fields(&mut asm, &mut cache, &mut active_group);
                        }
                    }
                    if both_num && cache_enabled {
                        let live_at = if ar_fuse { pc + 2 } else { pc + 1 };
                        let after = live_in.get(live_at.min(code.len()));
                        let dead_after = |r: usize| after.map(|lv| !live_has(lv, r)).unwrap_or(false);
                        let cse_src = cse_last.map(|(_, _, s, _)| s);
                        let unique_slot = |r: usize| -> Option<usize> {
                            if cse_src == Some(r) { return None; }
                            let e = match cache.regs.get(r).copied() {
                                Some(Some(e)) => e,
                                _ => return None,
                            };
                            let mut refs = 0usize;
                            for ent in cache.regs.iter() {
                                if let Some(ce) = ent {
                                    if ce.slot == e.slot { refs += 1; }
                                }
                            }
                            if refs == 1 { Some(e.slot) } else { None }
                        };
                        let phi_fs = active_phi.get(ar_dst).and_then(|x| *x);
                        let mut reuse: Option<(usize, usize, bool)> = None;
                        if phi_fs.is_none() && op != Op::Mod {
                            if b & 0x100 == 0 {
                                let br = b & 0xff;
                                if let Some(sl) = unique_slot(br) {
                                    if ar_dst == br || dead_after(br) {
                                        reuse = Some((sl, br, false));
                                    }
                                }
                            }
                            if reuse.is_none() && (op == Op::Add || op == Op::Mul) && c & 0x100 == 0 {
                                let cr = c & 0xff;
                                if let Some(sl) = unique_slot(cr) {
                                    if ar_dst == cr || dead_after(cr) {
                                        reuse = Some((sl, cr, true));
                                    }
                                }
                            }
                        }
                        let dst_slot;
                        let dst_xmm;
                        let skip_double_pin = phi_fs.is_some()
                            && active_loop.map(|li| loop_infos[li].int_pin_no_double).unwrap_or(false)
                            && active_int_pins.iter().any(|&(r, _)| r == ar_dst);
                        if let Some(fs) = phi_fs {
                            dst_slot = fs;
                            dst_xmm = CACHE_XMM[fs];
                            if skip_double_pin {
                                // GPR-pinned phi: value is maintained only in its GPR.
                            } else {
                            let b_slot = if b & 0x100 == 0 {
                                cache.regs.get(b & 0xff).copied().flatten().map(|e| e.slot)
                            } else { None };
                            let c_slot = if c & 0x100 == 0 {
                                cache.regs.get(c & 0xff).copied().flatten().map(|e| e.slot)
                            } else { None };
                            if b_slot == Some(fs) {
                                cache_apply_second(&mut asm, &cache, c, dst_xmm, op);
                            } else if c_slot == Some(fs) && matches!(op, Op::Add | Op::Mul) {
                                cache_apply_second(&mut asm, &cache, b, dst_xmm, op);
                            } else if c_slot == Some(fs) {
                                cache_source_to_xmm(&mut asm, proto, &cache, b, XMM0);
                                cache_apply_second(&mut asm, &cache, c, XMM0, op);
                                asm.movsd_xmm_xmm(dst_xmm, XMM0);
                                if let Some(inv_r) = cache.inv_reg_for_xmm(XMM0) {
                                    // XMM0 may hold a hoisted invariant; reload it.
                                    reload_inv_one(&mut asm, inv_r, XMM0);
                                }
                            } else {
                                cache_source_to_xmm(&mut asm, proto, &cache, b, dst_xmm);
                                cache_apply_second(&mut asm, &cache, c, dst_xmm, op);
                            }
                            }
                        } else if let Some((sl, src_reg, apply_b)) = reuse {
                            dst_slot = sl;
                            dst_xmm = CACHE_XMM[sl];
                            let mul2 = op == Op::Mul && if apply_b { field_const_bits2(proto, b) } else { field_const_bits2(proto, c) };
                            if mul2 {
                                asm.addsd(dst_xmm, dst_xmm);
                            } else if apply_b {
                                cache_apply_second(&mut asm, &cache, b, dst_xmm, op);
                            } else {
                                cache_apply_second(&mut asm, &cache, c, dst_xmm, op);
                            }
                            if src_reg != ar_dst && src_reg < cache.regs.len() {
                                cache.regs[src_reg] = None;
                            }
                        } else {
                            let need = if op == Op::Mod { 2 } else { 1 };
                            if cache.free_count() < need {
                                if cache.has_pending() {
                                    materialize_pending_fields(&mut asm, &mut cache, &mut active_group);
                                }
                                flush_cache_all(&mut asm, &mut cache);
                            }
                            dst_slot = cache.alloc_slot().unwrap();
                            dst_xmm = CACHE_XMM[dst_slot];
                            if op == Op::Mul && field_const_bits2(proto, b) {
                                cache_source_to_xmm(&mut asm, proto, &cache, c, dst_xmm);
                                asm.addsd(dst_xmm, dst_xmm);
                            } else {
                            cache_source_to_xmm(&mut asm, proto, &cache, b, dst_xmm);
                            if op == Op::Mul && field_const_bits2(proto, c) {
                                asm.addsd(dst_xmm, dst_xmm);
                            } else {
                            match op {
                                Op::Add => cache_apply_second(&mut asm, &cache, c, dst_xmm, Op::Add),
                                Op::Sub => cache_apply_second(&mut asm, &cache, c, dst_xmm, Op::Sub),
                                Op::Mul => cache_apply_second(&mut asm, &cache, c, dst_xmm, Op::Mul),
                                Op::Div => cache_apply_second(&mut asm, &cache, c, dst_xmm, Op::Div),
                                Op::Mod => {
                                    let tmp_slot = (0..CACHE_XMM.len())
                                        .find(|&sl| sl != dst_slot && !cache.slot_used(sl)).unwrap();
                                    let tmp_xmm = CACHE_XMM[tmp_slot];
                                    asm.movsd_xmm_xmm(tmp_xmm, dst_xmm);
                                    cache_apply_second_mod(&mut asm, &cache, c, tmp_xmm, Op::Div);
                                    asm.roundsd_floor(tmp_xmm, tmp_xmm);
                                    cache_apply_second_mod(&mut asm, &cache, c, tmp_xmm, Op::Mul);
                                    asm.subsd(dst_xmm, tmp_xmm);
                                }
                                _ => {}
                            }
                            }
                            }
                        }
                        if ar_dst != a && a < cache.regs.len() {
                            cache.regs[a] = None;
                        }
                        if ar_dst < cache.regs.len() {
                            cache.regs[ar_dst] = Some(CacheEntry { slot: dst_slot, dirty: true });
                        } else {
                            cache.regs[a] = Some(CacheEntry { slot: dst_slot, dirty: true });
                        }
                        if let Some(&(_, gpr)) = active_int_pins.iter().find(|&&(r, _)| r == ar_dst) {
                            let const_int = |f: usize| -> Option<i64> {
                                if f & 0x100 == 0 { return None; }
                                let kv = *proto.constants.get(f & 0xff)?;
                                if is_tagged(kv) { return None; }
                                let x = as_number(kv)?;
                                if x.fract() == 0.0 && x.abs() <= 1.0e9 { Some(x as i64) } else { None }
                            };
                            let step: Option<i64> = match op {
                                Op::Add => {
                                    if b & 0x100 == 0 && (b & 0xff) as usize == ar_dst { const_int(c) }
                                    else if c & 0x100 == 0 && (c & 0xff) as usize == ar_dst { const_int(b) }
                                    else { None }
                                }
                                Op::Sub => {
                                    if b & 0x100 == 0 && (b & 0xff) as usize == ar_dst { const_int(c).map(|k| -k) }
                                    else { None }
                                }
                                _ => None,
                            };
                            if let Some(k) = step { asm.add_imm(gpr, k as i32); }
                        }
                        if ar_fuse { skip_until = pc + 2; }
                    } else if both_num {
                        let nanl = format!("ar_nan{}", pc);
                        let next = (pc + 1).min(code.len());
                        load_xmm_num(&mut asm, proto, b, XMM0);
                        load_xmm_num(&mut asm, proto, c, XMM1);
                        match op {
                            Op::Add => asm.addsd(XMM0, XMM1),
                            Op::Sub => asm.subsd(XMM0, XMM1),
                            Op::Mul => asm.mulsd(XMM0, XMM1),
                            Op::Div => asm.divsd(XMM0, XMM1),
                            Op::Mod => {
                                asm.movsd_xmm_xmm(XMM2, XMM0);
                                asm.divsd(XMM2, XMM1);
                                asm.roundsd_floor(XMM2, XMM2);
                                asm.mulsd(XMM2, XMM1);
                                asm.subsd(XMM0, XMM2);
                            }
                            _ => {}
                        }
                        asm.movq_r64_xmm(RAX, XMM0);
                        store_reg(&mut asm, ar_dst, RAX);
                        let _ = (&nanl, next);
                        if ar_fuse { skip_until = pc + 2; }
                    } else if cache_enabled && op != Op::Mod
                        && (b & 0x100 == 0 || proto_const_num(proto, b))
                        && (c & 0x100 == 0 || proto_const_num(proto, c))
                    {
                        // Mixed/unknown operand types: keep the XMM cache alive.
                        // Any untyped operand that is not already cached gets an
                        // inline tag guard; a slow stub flushes the cache, calls
                        // the generic arithmetic helper, reloads cache slots and
                        // resumes at the next instruction.
                        let phi_fs = active_phi.get(ar_dst).and_then(|x| *x);
                        if phi_fs.is_none() && cache.free_count() < 1 {
                            flush_cache_all(&mut asm, &mut cache);
                        }
                        let b_slot = if b & 0x100 == 0 {
                            cache.regs.get(b & 0xff).copied().flatten().map(|e| e.slot)
                        } else { None };
                        let c_slot = if c & 0x100 == 0 {
                            cache.regs.get(c & 0xff).copied().flatten().map(|e| e.slot)
                        } else { None };
                        let slow = format!("ar_uc{}", pc);
                        let live_at = if ar_fuse { pc + 2 } else { pc + 1 };
                        let after = live_in.get(live_at.min(code.len()));
                        let dead_after = |r: usize| after.map(|lv| !live_has(lv, r)).unwrap_or(false);
                        let b_reuse = if phi_fs.is_none() && op != Op::Mod && b & 0x100 == 0 {
                            let br = b & 0xff;
                            let cand = cache.regs.get(br).copied().flatten().map(|e| {
                                let refs = cache.regs.iter().filter(|x| matches!(x, Some(ce) if ce.slot == e.slot)).count();
                                (e.slot, refs)
                            });
                            cand.filter(|&(_, refs)| refs == 1 && (ar_dst == br || dead_after(br)))
                                .map(|(sl, _)| (sl, br))
                        } else { None };
                        let dst_slot = if let Some(fs) = phi_fs { fs }
                            else if let Some((sl, _)) = b_reuse { sl }
                            else { cache.alloc_slot().unwrap() };
                        let dst_xmm = CACHE_XMM[dst_slot];
                        let use_temp = phi_fs.is_some() && b_slot != phi_fs && c_slot == phi_fs;
                        let work_xmm = if use_temp { XMM0 } else { dst_xmm };
                        let mut slow_needed = false;
                        if b & 0x100 != 0 {
                            asm.movsd_xmm_mem(work_xmm, R12, reg_disp(b & 0xff));
                        } else if let Some(sl) = b_slot {
                            asm.movsd_xmm_xmm(work_xmm, CACHE_XMM[sl]);
                        } else if ty_is_num(bt) {
                            asm.movsd_xmm_mem(work_xmm, RBX, reg_disp(b & 0xff));
                        } else {
                            asm.mov_r64_mem(RAX, RBX, reg_disp(b & 0xff));
                            emit_untagged_guard(&mut asm, RAX, &slow);
                            asm.movq_xmm_r64(work_xmm, RAX);
                            slow_needed = true;
                        }
                        if c & 0x100 != 0 {
                            let d = reg_disp(c & 0xff);
                            match op {
                                Op::Add => asm.addsd_mem(work_xmm, R12, d),
                                Op::Sub => asm.subsd_mem(work_xmm, R12, d),
                                Op::Mul => asm.mulsd_mem(work_xmm, R12, d),
                                _ => asm.divsd_mem(work_xmm, R12, d),
                            }
                        } else if let Some(sl) = c_slot {
                            let x = CACHE_XMM[sl];
                            match op {
                                Op::Add => asm.addsd(work_xmm, x),
                                Op::Sub => asm.subsd(work_xmm, x),
                                Op::Mul => asm.mulsd(work_xmm, x),
                                _ => asm.divsd(work_xmm, x),
                            }
                        } else if ty_is_num(ct) {
                            let d = reg_disp(c & 0xff);
                            match op {
                                Op::Add => asm.addsd_mem(work_xmm, RBX, d),
                                Op::Sub => asm.subsd_mem(work_xmm, RBX, d),
                                Op::Mul => asm.mulsd_mem(work_xmm, RBX, d),
                                _ => asm.divsd_mem(work_xmm, RBX, d),
                            }
                        } else {
                            asm.mov_r64_mem(RDX, RBX, reg_disp(c & 0xff));
                            emit_untagged_guard(&mut asm, RDX, &slow);
                            asm.movq_xmm_r64(XMM1, RDX);
                            match op {
                                Op::Add => asm.addsd(work_xmm, XMM1),
                                Op::Sub => asm.subsd(work_xmm, XMM1),
                                Op::Mul => asm.mulsd(work_xmm, XMM1),
                                _ => asm.divsd(work_xmm, XMM1),
                            }
                            slow_needed = true;
                        }
                        if use_temp {
                            asm.movsd_xmm_xmm(dst_xmm, XMM0);
                        }
                        let flush_snap = cache_snapshot(&cache);
                        if let Some((_, br)) = b_reuse {
                            if br != ar_dst && br < cache.regs.len() {
                                cache.regs[br] = None;
                            }
                        }
                        if ar_dst != a && a < cache.regs.len() {
                            cache.regs[a] = None;
                        }
                        if ar_dst < cache.regs.len() {
                            cache.regs[ar_dst] = Some(CacheEntry { slot: dst_slot, dirty: true });
                        } else {
                            cache.regs[a] = Some(CacheEntry { slot: dst_slot, dirty: true });
                        }
                        if slow_needed {
                            let reload: Vec<(usize, usize)> = cache.regs.iter().enumerate()
                                .filter_map(|(r, e)| e.map(|ce| (r, ce.slot)))
                                .collect();
                            let next = (pc + 1).min(code.len());
                            has_deopt = true;
                            let restore = pin_mask_of(pin_rsi, &active_int_pins);
                            let inv_pin = active_loop.and_then(|li| loop_infos[li].inv_pin)
                                .map(|(_, arr, len)| (arr, len));
                            deferred.push(Deferred::SlowArithCached {
                                label: slow, op: op as usize, a, b, c, dst: ar_dst, next,
                                tag: format!("sf{}", pc), flush: flush_snap, reload,
                                hoist: cache.inv_xmm.clone(), restore, inv_pin,
                            });
                            r10_valid = false; fast_tbl_valid = false;
                        }
                        if ar_fuse { skip_until = pc + 2; }
                    } else {
                        if cache_enabled && cache.has_any() { flush_cache_all(&mut asm, &mut cache); }
                        r10_valid = false; fast_tbl_valid = false;
                        let nanl = format!("ar_nan{}", pc);
                        let next = (pc + 1).min(code.len());
                        let slow = format!("ar_slow{}", pc);
                        load_xmm_typed(&mut asm, proto, tys, b, XMM0, RAX, &slow);
                        load_xmm_typed(&mut asm, proto, tys, c, XMM1, RDX, &slow);
                        let restore = pin_mask_of(pin_rsi, &active_int_pins);
                        let inv_pin = active_loop.and_then(|li| loop_infos[li].inv_pin)
                            .map(|(_, arr, len)| (arr, len));
                        deferred.push(Deferred::SlowArith { label: slow, op: op as usize, a, b, c, dst: ar_dst, next, hoist: cache.inv_xmm.clone(), restore, inv_pin });
                        match op {
                            Op::Add => asm.addsd(XMM0, XMM1),
                            Op::Sub => asm.subsd(XMM0, XMM1),
                            Op::Mul => asm.mulsd(XMM0, XMM1),
                            Op::Div => asm.divsd(XMM0, XMM1),
                            Op::Mod => {
                                asm.movsd_xmm_xmm(XMM2, XMM0);
                                asm.divsd(XMM2, XMM1);
                                asm.roundsd_floor(XMM2, XMM2);
                                asm.mulsd(XMM2, XMM1);
                                asm.subsd(XMM0, XMM2);
                            }
                            _ => {}
                        }
                        asm.movq_r64_xmm(RAX, XMM0);
                        store_reg(&mut asm, ar_dst, RAX);
                        let _ = (&nanl, next);
                        if ar_fuse { skip_until = pc + 2; }
                    }
                }
            }

            Op::Unm => {
                let mut un_dst = a;
                let mut un_fuse = false;
                if let Some(t) = move_fusion_target(pc, a, code, &branch_targets, &live_in) {
                    un_dst = t;
                    un_fuse = true;
                }
                let bt = operand_ty(proto, tys, b);
                if ty_is_num(bt) && cache_enabled {
                    if cache.free_count() < 1 {
                        flush_cache_all(&mut asm, &mut cache);
                    }
                    let dst_slot = cache.alloc_slot().unwrap();
                    let dst_xmm = CACHE_XMM[dst_slot];
                    if b & 0x100 != 0 {
                        asm.mov_r64_mem(RAX, R12, reg_disp(b & 0xff));
                    } else {
                        let r = b & 0xff;
                        if let Some(Some(e)) = cache.regs.get(r).copied() {
                            asm.movq_r64_xmm(RAX, CACHE_XMM[e.slot]);
                        } else {
                            load_reg(&mut asm, RAX, r);
                        }
                    }
                    asm.mov_imm64(RCX, 0x8000_0000_0000_0000u64);
                    asm.xor_r64_r64(RAX, RCX);
                    asm.movq_xmm_r64(dst_xmm, RAX);
                    if un_dst != a && un_dst < cache.regs.len() {
                        cache.regs[a] = None;
                    }
                    if un_dst < cache.regs.len() {
                        cache.regs[un_dst] = Some(CacheEntry { slot: dst_slot, dirty: true });
                    } else {
                        cache.regs[a] = Some(CacheEntry { slot: dst_slot, dirty: true });
                    }
                    if un_fuse { skip_until = pc + 2; }
                } else if ty_is_num(bt) {
                    let nanl = format!("un_nan{}", pc);
                    let next = (pc + 1).min(code.len());
                    if b & 0x100 != 0 {
                        asm.mov_r64_mem(RAX, R12, reg_disp(b & 0xff));
                    } else {
                        load_reg(&mut asm, RAX, b & 0xff);
                    }
                    asm.mov_imm64(RCX, 0x8000_0000_0000_0000u64);
                    asm.xor_r64_r64(RAX, RCX);
                    asm.movq_xmm_r64(XMM0, RAX);
                    store_reg(&mut asm, un_dst, RAX);
                    let _ = (&nanl, next);
                    if un_fuse { skip_until = pc + 2; }
                } else {
                    if cache_enabled && cache.has_any() { flush_cache_all(&mut asm, &mut cache); }
                    r10_valid = false; fast_tbl_valid = false;
                    let nanl = format!("un_nan{}", pc);
                    let next = (pc + 1).min(code.len());
                    let slow = format!("un_slow{}", pc);
                    if b & 0x100 != 0 {
                        asm.mov_r64_mem(RAX, R12, reg_disp(b & 0xff));
                        if !proto_const_num(proto, b) {
                            emit_untagged_guard(&mut asm, RAX, &slow);
                        }
                    } else {
                        load_reg(&mut asm, RAX, b & 0xff);
                        emit_untagged_guard(&mut asm, RAX, &slow);
                    }
                    let restore = pin_mask_of(pin_rsi, &active_int_pins);
                    let inv_pin = active_loop.and_then(|li| loop_infos[li].inv_pin)
                        .map(|(_, arr, len)| (arr, len));
                    deferred.push(Deferred::SlowArith { label: slow, op: Op::Unm as usize, a, b, c, dst: un_dst, next, hoist: cache.inv_xmm.clone(), restore, inv_pin });
                    asm.mov_imm64(RCX, 0x8000_0000_0000_0000u64);
                    asm.xor_r64_r64(RAX, RCX);
                    asm.movq_xmm_r64(XMM0, RAX);
                    store_reg(&mut asm, un_dst, RAX);
                    let _ = (&nanl, next);
                    if un_fuse { skip_until = pc + 2; }
                }
            }

            Op::Not => {
                let falsel = format!("not_false{}", pc);
                let done = format!("not_done{}", pc);
                let mut n_dst = a;
                let mut n_fuse = false;
                if let Some(t) = move_fusion_target(pc, a, code, &branch_targets, &live_in) {
                    n_dst = t; n_fuse = true;
                }
                load_reg(&mut asm, RAX, b & 0xff);
                asm.mov_imm64(RCX, NIL);
                asm.cmp_r64_r64(RAX, RCX);
                asm.jcc_label(CC_E, &falsel);
                asm.mov_imm64(RCX, FALSE);
                asm.cmp_r64_r64(RAX, RCX);
                asm.jcc_label(CC_E, &falsel);
                asm.mov_imm64(RAX, FALSE);
                asm.jmp_label(&done);
                asm.label(&falsel);
                asm.mov_imm64(RAX, TRUE);
                asm.label(&done);
                store_reg(&mut asm, n_dst, RAX);
                if n_fuse { skip_until = pc + 2; }
            }

            Op::Len => {
                let _ = emit_helper_call_interm(&mut asm, jit_len as usize, &[a as u64, b as u64], &mut err_patch, &mut err_label_count, pin_mask_of(pin_rsi, &active_int_pins));
            }
            Op::Concat => {
                let _ = emit_helper_call_interm(&mut asm, jit_concat as usize, &[a as u64, b as u64, c as u64], &mut err_patch, &mut err_label_count, pin_mask_of(pin_rsi, &active_int_pins));
            }
            Op::GetTableRK => {
                let fuse_test = fused_test_after_get.contains(&pc);
                let nested_get_here = nested_for_int.map(|nf| pc == nf.header).unwrap_or(false);
                if nested_get_here {
                    let nf = nested_for_int.unwrap();
                    let tpc = pc + 1;
                    let test = code[tpc];
                    let ctest = opcode::c(test);
                    let next_jmp_t = if tpc + 1 < code.len() && opcode::opcode(code[tpc + 1]) == Op::Jmp {
                        let t = (tpc as i32 + 2 + opcode::sbx(code[tpc + 1])).max(0) as usize;
                        Some(t.min(code.len()))
                    } else { None };
                    let (false_pc, true_pc) = if ctest != 0 {
                        ((tpc + 2).min(code.len()), next_jmp_t.unwrap_or(tpc + 1).min(code.len()))
                    } else {
                        (next_jmp_t.unwrap_or(tpc + 1).min(code.len()), (tpc + 2).min(code.len()))
                    };
                    let false_l = format!("pc{}", false_pc);
                    let true_l = format!("pc{}", true_pc);
                    asm.cmp_word_mem_idx_imm(R9, R11, -2, 0x7ffa);
                    asm.jcc_label(CC_E, &false_l);
                    asm.cmp_word_mem_idx_imm(R9, R11, -2, 0x7ff9);
                    asm.jcc_label(CC_E, &false_l);
                    asm.jmp_label(&true_l);
                    let _ = nf;
                    skip_until = (pc + 3).min(code.len());
                    tc_r10 = None; tc_rsi = None;
                    cse_last = None; field_verified = None; rk_cse = None;
                    r10_valid = false; fast_tbl_valid = false;
                    rax_holds_reg = None; rax_unstored_reg = None;
                    pc += 1;
                    continue;
                }
                let int_var_get_here = active_loop.map(|li| {
                    let info = &loop_infos[li];
                    info.int_for_var_step && info.tbl_regs.len() == 1
                        && info.tbl_regs[0] == (b & 0xff) as usize
                        && pc >= info.header && pc < info.backedge
                        && b & 0x100 == 0 && c & 0x100 == 0
                        && info.for_base.map(|fb| (c & 0xff) as usize == fb + 4).unwrap_or(false)
                }).unwrap_or(false);
                if int_var_get_here {
                    if fuse_test && pc + 1 < code.len() && opcode::opcode(code[pc + 1]) == Op::Test {
                        let tpc = pc + 1;
                        let ctest = opcode::c(code[tpc]);
                        let next_jmp_t = if tpc + 1 < code.len() && opcode::opcode(code[tpc + 1]) == Op::Jmp {
                            let t = (tpc as i32 + 2 + opcode::sbx(code[tpc + 1])).max(0) as usize;
                            Some(t.min(code.len()))
                        } else { None };
                        let (false_pc, true_pc) = if ctest != 0 {
                            ((tpc + 2).min(code.len()), next_jmp_t.unwrap_or(tpc + 1).min(code.len()))
                        } else {
                            (next_jmp_t.unwrap_or(tpc + 1).min(code.len()), (tpc + 2).min(code.len()))
                        };
                        let false_l = format!("pc{}", false_pc);
                        let true_l = format!("pc{}", true_pc);
                        asm.cmp_word_mem_idx_imm(R9, RSI, -2, 0x7ffa);
                        asm.jcc_label(CC_E, &false_l);
                        asm.cmp_word_mem_idx_imm(R9, RSI, -2, 0x7ff9);
                        asm.jcc_label(CC_E, &false_l);
                        asm.jmp_label(&true_l);
                        skip_until = (pc + 3).min(code.len());
                        tc_r10 = None; tc_rsi = None;
                        cse_last = None; field_verified = None; rk_cse = None;
                        r10_valid = false; fast_tbl_valid = false;
                        rax_holds_reg = None; rax_unstored_reg = None;
                        pc += 1;
                        continue;
                    }
                    asm.mov_r64_mem_idx(RAX, R9, RSI, -8);
                    if !fuse_test { store_reg(&mut asm, a, RAX); }
                    tc_r10 = None;
                    tc_rsi = None;
                    cse_last = None; field_verified = None; rk_cse = None;
                    r10_valid = false; fast_tbl_valid = false;
                    rax_holds_reg = Some(a);
                    rax_unstored_reg = if fuse_test { Some(a) } else { None };
                    pc += 1;
                    continue;
                }
                let mut rk_cse_done: Option<String> = None;
                if let Some((ctr, ckey, cdst, _)) = rk_cse {
                    if c & 0x100 != 0 && ckey == c && !branch_targets.contains(&pc)
                        && tc_r10 == Some((b & 0xff) as usize)
                        && a != ctr && a < proto.max_stack.max(1) && cdst < proto.max_stack.max(1)
                        && !(proto.constants.get(c & 0xff).map(|&v| tag_of(v) == TAG_STRING).unwrap_or(false))
                    {
                        let no_l = format!("gt_cseno{}", pc);
                        let done_l = format!("gt_csedone{}", pc);
                        // R10 is cleared by raw/slow paths; if it still holds the
                        // verified pointer the defining Get took the fast path
                        // (no __index/metamethod side effect), so reuse the value.
                        asm.test_r64_r64(R10, R10);
                        asm.jcc_label(CC_E, &no_l);
                        if a != cdst {
                            if incoming_rax != Some(cdst) {
                                load_reg(&mut asm, RAX, cdst);
                            }
                            if !fuse_test { store_reg(&mut asm, a, RAX); }
                        }
                        asm.jmp_label(&done_l);
                        asm.label(&no_l);
                        rk_cse_done = Some(done_l);
                    }
                }
                let pre_clear_snap = if cache_enabled { cache_snapshot(&cache) } else { Vec::new() };
                let mut rax_table_ok = incoming_rax == Some((b & 0xff) as usize)
                    && !branch_targets.contains(&pc) && (b & 0x100 == 0);
                if cache_enabled {
                    let b_cached = b & 0x100 == 0
                        && cache.regs.get(b & 0xff).copied().flatten().is_some();
                    if b_cached {
                        rax_table_ok = false;
                        flush_cache_all(&mut asm, &mut cache);
                    }
                    if a < cache.regs.len() {
                        cache.regs[a] = None;
                        cache.pending[a] = None;
                    }
                }
                let opt_num_here = cache_enabled && opt_num_get.get(pc).copied().unwrap_or(false);
                let num_slot = if opt_num_here {
                    if cache.alloc_slot().is_none() {
                        rax_table_ok = false;
                        flush_cache_all(&mut asm, &mut cache);
                    }
                    Some(cache.alloc_slot().unwrap())
                } else { None };
                let gtk_snap = if cache_enabled { cache_snapshot(&cache) } else { Vec::new() };
                // Fused array copy: dst[k] = src[k] where the Get result is
                // dead immediately and both tables are hoisted loop arrays.
                // Out-of-bounds (array growth) and non-numeric/tagged values
                // take a cold raw helper path that preserves loop state.
                // Fused zero-key Get + Eq-zero branch: `local v = t[0]; if v == 0 ...`
                // where the Get result is consumed only by the fused comparison.
                let zero_cmp_here = if cache_enabled && b & 0x100 == 0 && !branch_targets.contains(&pc)
                    && active_loop.is_none() && pc + 2 < code.len()
                    && rk_const_zero(proto, c) && a != (b & 0xff)
                    && a < proto.max_stack && (b & 0xff) < proto.max_stack
                {
                    let tr = (b & 0xff) as usize;
                    let pre = code[pc + 1];
                    let eq = code[pc + 2];
                    let mut ok = matches!(opcode::opcode(pre), Op::LoadK | Op::LoadBool | Op::LoadNil | Op::Move)
                        && opcode::opcode(eq) == Op::Eq
                        && !branch_targets.contains(&(pc + 1))
                        && !branch_targets.contains(&(pc + 2));
                    let mut kfield = 0usize;
                    if ok {
                        let eb = opcode::b(eq);
                        let ec = opcode::c(eq);
                        if eb & 0x100 == 0 && (eb & 0xff) == a as usize && rk_const_zero(proto, ec) {
                            kfield = ec;
                        } else if ec & 0x100 == 0 && (ec & 0xff) == a as usize && rk_const_zero(proto, eb) {
                            kfield = eb;
                        } else {
                            ok = false;
                        }
                    }
                    let mut bf_after = 0usize;
                    let mut tgt = 0usize;
                    let mut on_tru = false;
                    if ok {
                        if let Some((after_pc, target_pc, t_on)) =
                            branch_fusion_target(pc + 2, code, &live_in, &fused_skip)
                        {
                            ok = after_pc > pc + 2 && target_pc < code.len();
                            bf_after = after_pc; tgt = target_pc; on_tru = t_on;
                            if ok {
                                let pre_dst = opcode::a(pre) as usize;
                                let pre_writes = opcode::opcode(pre) != Op::Move
                                    || (opcode::b(pre) & 0xff) != opcode::a(pre) as usize;
                                let dead_at = |q: usize| live_in.get(q).map(|lv| {
                                    !live_has(lv, a) && !live_has(lv, pre_dst)
                                }).unwrap_or(true);
                                if pre_writes && !dead_at(after_pc) { ok = false; }
                                if !dead_at(tgt) { ok = false; }
                                if pre_writes && pre_dst == a { ok = false; }
                            }
                        } else { ok = false; }
                    }
                    if ok {
                        let kdisp = reg_disp((kfield & 0xff) as usize);
                        let cold = format!("zec{}", pc);
                        let round_l = format!("zcr{}", pc);
                        load_reg(&mut asm, RAX, tr);
                        asm.mov_r64_r64(RDX, RAX);
                        asm.shr_r64_imm(RDX, 48);
                        asm.cmp_imm(RDX, 0x7ffc);
                        asm.jcc_label(CC_NE, &cold);
                        asm.mov_r64_r64(R10, RAX);
                        asm.and_r64_r64(R10, R15);
                        asm.mov_r64_mem(RAX, R10, 56);
                        asm.mov_r64_r64(RCX, RAX);
                        asm.sar_r64_imm(RCX, 48);
                        asm.cmp_imm(RCX, 0x7ff9);
                        asm.jcc_label(CC_E, &cold);
                        // Equality against numeric zero: both +0.0 and -0.0
                        // double to zero; any non-zero number, NaN pattern or
                        // tagged value stays non-zero.  The result register is
                        // dead at both successors; RAX carries it to the next
                        // CSE Get without touching the stack.
                        let kdisp_unused = kdisp;
                        let _ = kdisp_unused;
                        asm.mov_r64_r64(RCX, RAX);
                        asm.add_r64_r64(RCX, RCX);
                        let fall_l = format!("pc{}", bf_after);
                        let tgt_l = format!("pc{}", tgt);
                        if on_tru {
                            asm.jcc_label(CC_E, &tgt_l);
                        } else {
                            asm.jcc_label(CC_NE, &tgt_l);
                        }
                        let _ = &round_l;
                        let _ = &fall_l;
                        deferred.push(Deferred::ZeroEqCold {
                            label: cold.clone(),
                            fall: fall_l,
                            target: tgt_l,
                            target_on_tru: on_tru,
                            pc,
                            a,
                            b,
                            c,
                            const_disp: kdisp,
                            snap: gtk_snap.clone(),
                        });
                        fused_skip.push((pc, bf_after));
                        skip_until = bf_after;
                        if tc_r10 == Some(a) { tc_r10 = None; }
                        if tc_rsi == Some(a) { tc_rsi = None; }
                        tc_r10 = Some(tr); tc_r10_pc = pc;
                        tc_rsi = None;
                        cse_last = None; field_verified = None;
                        rk_cse = Some((tr, c, a, pc));
                        r10_valid = false; fast_tbl_valid = false;
                        rax_holds_reg = Some(a); rax_unstored_reg = None;
                        pc += 1;
                        continue;
                    } else { false }
                } else { false };
                let _ = zero_cmp_here;
                // In-place shift copy: t[i] = t[i+1] in a loop whose single table
                // array ptr/len/table-ptr are hoisted (R9/RDI/R10) and whose index
                // is pinned in RSI.  Source key is RSI+1 (array index RSI), dest key
                // is RSI (array index RSI-1 or the dense zero-key slot).
                let shift_here = if cache_enabled && b & 0x100 == 0 && c & 0x100 == 0
                    && pc + 1 < code.len() && pc > 0
                {
                    let tr = (b & 0xff) as usize;
                    let mut ok = false;
                    if let Some(li) = active_loop {
                        let info = &loop_infos[li];
                        if info.shift_arr && info.for_arr && pin_rsi && info.tbl_regs.len() == 1
                            && info.tbl_regs[0] == tr
                            && pc > info.header && pc + 1 <= info.backedge
                            && !branch_targets.contains(&pc)
                            && !branch_targets.contains(&(pc + 1))
                        {
                            if let Some(fb) = info.for_base {
                                let g = code[pc];
                                let st = code[pc + 1];
                                let ad = code[pc - 1];
                                let va = opcode::a(g) as usize;
                                let gk = opcode::c(g);
                                let ok_get = opcode::b(g) & 0x100 == 0
                                    && (opcode::b(g) & 0xff) as usize == tr
                                    && gk & 0x100 == 0;
                                let ok_set = opcode::opcode(st) == Op::SetTableRK
                                    && opcode::a(st) as usize == tr
                                    && opcode::b(st) & 0x100 == 0
                                    && (opcode::b(st) & 0xff) as usize == fb + 4
                                    && opcode::c(st) & 0x100 == 0
                                    && (opcode::c(st) & 0xff) as usize == va;
                                let ok_add = opcode::opcode(ad) == Op::Add
                                    && opcode::a(ad) as usize == (gk & 0xff) as usize
                                    && ((opcode::b(ad) & 0x100 == 0
                                            && (opcode::b(ad) & 0xff) as usize == fb + 4
                                            && opcode::c(ad) & 0x100 != 0
                                            && proto.constants.get(opcode::c(ad) & 0xff)
                                                .map(|&v| !is_tagged(v) && as_number(v) == Some(1.0)).unwrap_or(false))
                                        || (opcode::c(ad) & 0x100 == 0
                                            && (opcode::c(ad) & 0xff) as usize == fb + 4
                                            && opcode::b(ad) & 0x100 != 0
                                            && proto.constants.get(opcode::b(ad) & 0xff)
                                                .map(|&v| !is_tagged(v) && as_number(v) == Some(1.0)).unwrap_or(false)));
                                ok = ok_get && ok_set && ok_add
                                    && va < proto.max_stack && ((gk & 0xff) as usize) < proto.max_stack
                                    && va != tr && va != (gk & 0xff) as usize
                                    && va != fb + 4 && (gk & 0xff) as usize != tr
                                    && live_in.get(pc + 2)
                                        .map(|lv| !live_has(lv, va) && !live_has(lv, (gk & 0xff) as usize))
                                        .unwrap_or(false);
                            }
                        }
                    }
                    if !ok {
                        false
                    } else {
                        let key_get = (opcode::c(code[pc]) & 0xff) as usize;
                        let key_set = {
                            let fb = active_loop.and_then(|li| loop_infos[li].for_base).unwrap();
                            fb + 4
                        };
                        let va = opcode::a(code[pc]) as usize;
                        let sh_cold = format!("shcb{}", pc);
                        let sh_done = format!("shd{}", pc);
                        asm.cmp_r64_r64(RSI, RDI);
                        asm.jcc_label(CC_AE, &sh_cold);
                        asm.cmp_word_mem_idx_imm(R9, RSI, 6, 0x7ff9);
                        asm.jcc_label(CC_E, &sh_cold);
                        asm.mov_r64_mem_idx(RAX, R9, RSI, 0);
                        asm.lea_r64_disp8(RCX, RSI, -1);
                        asm.lea_r64_idx_scale8(RDX, R9, RCX, 0);
                        asm.lea_r64_disp8(R8, R10, 56);
                        asm.test_r64_r64(RSI, RSI);
                        asm.cmovz_r64_r64(RDX, R8);
                        asm.mov_mem_r64(RDX, 0, RAX);
                        asm.label(&sh_done);
                        deferred.push(Deferred::ShiftCold {
                            label: sh_cold,
                            cont: sh_done,
                            pc,
                            va,
                            tr,
                            key_get,
                            key_set,
                            snap: gtk_snap.clone(),
                        });
                        skip_until = pc + 2;
                        tc_r10 = None; tc_rsi = None;
                        cse_last = None; field_verified = None; rk_cse = None;
                        r10_valid = false; fast_tbl_valid = false;
                        rax_holds_reg = None; rax_unstored_reg = None;
                        pc += 1;
                        continue;
                    }
                } else { false };
                let _ = shift_here;
                let copy_here = if cache_enabled && b & 0x100 == 0 && c & 0x100 == 0
                    && pc + 1 < code.len()
                {
                    let tr_src = (b & 0xff) as usize;
                    let key = (c & 0xff) as usize;
                    let next = code[pc + 1];
                    let mut ok = opcode::opcode(next) == Op::SetTableRK
                        && !branch_targets.contains(&(pc + 1));
                    let mut tr_dst = 0usize;
                    let mut va = 0usize;
                    if ok {
                        let sa = opcode::a(next) as usize;
                        let sb = opcode::b(next);
                        let sc = opcode::c(next);
                        va = opcode::a(code[pc]) as usize;
                        tr_dst = sa;
                        ok = sb & 0x100 == 0 && (sb & 0xff) as usize == key
                            && sc & 0x100 == 0 && (sc & 0xff) as usize == va
                            && va < proto.max_stack && tr_dst < proto.max_stack
                            && tr_src != tr_dst && va != tr_src && va != tr_dst
                            && va != key && live_in.get(pc + 2)
                                .map(|lv| !live_has(lv, va)).unwrap_or(false);
                    }
                    let mut pos_src = None;
                    let mut pos_dst = None;
                    let mut key_ok = false;
                    let mut key_cached = false;
                    if ok {
                        key_cached = cache.regs.get(key).copied().flatten().is_some();
                        if let Some(li) = active_loop {
                            let info = &loop_infos[li];
                            if info.for_arr && info.tbl_regs.len() == 2 && pin_rsi {
                                if let Some(fb) = info.for_base {
                                    key_ok = key == fb + 4;
                                }
                                pos_src = info.tbl_regs.iter().position(|&r| r == tr_src);
                                pos_dst = info.tbl_regs.iter().position(|&r| r == tr_dst);
                                ok = key_cached && key_ok && pos_src.is_some() && pos_dst.is_some()
                                    && pos_src != pos_dst;
                            } else { ok = false; }
                        } else { ok = false; }
                    }
                    if !ok {
                        false
                    } else {
                        let (sp, sl) = if pos_src == Some(0) { (R9, RDI) } else { (R11, R8) };
                        let (dp, dl) = if pos_dst == Some(0) { (R9, RDI) } else { (R11, R8) };
                        let cpy_cold = format!("cpycb{}", pc);
                        let cpy_nz = format!("cpynz{}", pc);
                        let cpy_done = format!("cpyd{}", pc);
                        asm.test_r64_r64(RSI, RSI);
                        asm.jcc_label(CC_NE, &cpy_nz);
                        // key 0: copy dense zero-key slots
                        load_reg(&mut asm, RAX, tr_src);
                        asm.and_r64_r64(RAX, R15);
                        asm.mov_r64_mem(RCX, RAX, 56);
                        asm.mov_r64_r64(RDX, RCX);
                        asm.sar_r64_imm(RDX, 48);
                        asm.cmp_imm(RDX, 0x7ff9);
                        asm.jcc_label(CC_GE, &cpy_cold);
                        load_reg(&mut asm, RAX, tr_dst);
                        asm.and_r64_r64(RAX, R15);
                        asm.mov_mem_r64(RAX, 56, RCX);
                        asm.jmp_label(&cpy_done);
                        asm.label(&cpy_nz);
                        asm.lea_r64_disp8(RCX, RSI, -1);
                        asm.cmp_r64_r64(RCX, sl);
                        asm.jcc_label(CC_AE, &cpy_cold);
                        asm.cmp_r64_r64(RCX, dl);
                        asm.jcc_label(CC_AE, &cpy_cold);
                        asm.mov_r64_mem_idx(RAX, sp, RCX, 0);
                        asm.mov_r64_r64(RDX, RAX);
                        asm.sar_r64_imm(RDX, 48);
                        asm.cmp_imm(RDX, 0x7ff9);
                        asm.jcc_label(CC_GE, &cpy_cold);
                        asm.mov_mem_idx_r64(dp, RCX, 0, RAX);
                        asm.label(&cpy_done);
                        let li = active_loop.unwrap();
                        let trs = loop_infos[li].tbl_regs.clone();
                        deferred.push(Deferred::CopyCold {
                            label: cpy_cold,
                            cont: cpy_done,
                            pc,
                            va, tr_src, tr_dst, keyreg: key, tbl_regs: trs,
                            snap: gtk_snap.clone(),
                        });
                        skip_until = pc + 2;
                        tc_r10 = None; tc_rsi = None;
                        cse_last = None; field_verified = None; rk_cse = None;
                        r10_valid = false; fast_tbl_valid = false;
                        rax_holds_reg = None; rax_unstored_reg = None;
                        pc += 1;
                        continue;
                    }
                } else { false };
                let _ = copy_here;
                // Two-element swap on the loop-hoisted array:
                //   va = t[k1]; vb = t[k2]; t[k2] = va; t[k1] = vb
                // Fast path handles both array keys (1..=len) and the dense
                // zero-key slot without a branch on each key.  Rare misses
                // (nil/hash/out-of-range) deopt to let the interpreter do the
                // fully generic table access.
                let swap_here = if cache_enabled && b & 0x100 == 0 && c & 0x100 == 0
                    && pc + 3 < code.len()
                {
                    let tr = (b & 0xff) as usize;
                    if let Some(li) = active_loop {
                        let info = &loop_infos[li];
                        let get1 = code[pc];
                        let get2 = code[pc + 1];
                        let set1 = code[pc + 2];
                        let set2 = code[pc + 3];
                        let mut ok = info.hoist_tbl && info.hoist_arr && !info.for_arr
                            && info.tbl_regs.len() == 1 && info.tbl_regs[0] == tr
                            && pc > info.header && pc + 3 <= info.backedge
                            && !branch_targets.contains(&(pc + 1))
                            && !branch_targets.contains(&(pc + 2))
                            && !branch_targets.contains(&(pc + 3))
                            && opcode::opcode(get2) == Op::GetTableRK
                            && opcode::opcode(set1) == Op::SetTableRK
                            && opcode::opcode(set2) == Op::SetTableRK;
                        if ok {
                            let g1b = opcode::b(get1);
                            let g1c = opcode::c(get1);
                            let g2b = opcode::b(get2);
                            let g2c = opcode::c(get2);
                            let s1b = opcode::b(set1);
                            let s1c = opcode::c(set1);
                            let s2b = opcode::b(set2);
                            let s2c = opcode::c(set2);
                            let va = opcode::a(get1) as usize;
                            let vb = opcode::a(get2) as usize;
                            let k1 = (g1c & 0xff) as usize;
                            let k2 = (g2c & 0xff) as usize;
                            ok = g1b & 0x100 == 0 && (g1b & 0xff) as usize == tr
                                && g1c & 0x100 == 0 && g2b & 0x100 == 0
                                && (g2b & 0xff) as usize == tr && g2c & 0x100 == 0
                                && opcode::a(set1) as usize == tr
                                && opcode::a(set2) as usize == tr
                                && s1b & 0x100 == 0 && (s1b & 0xff) as usize == k2
                                && s1c & 0x100 == 0 && (s1c & 0xff) as usize == va
                                && s2b & 0x100 == 0 && (s2b & 0xff) as usize == k1
                                && s2c & 0x100 == 0 && (s2c & 0xff) as usize == vb
                                && k1 != k2 && va != vb && va != tr && vb != tr
                                && k1 != tr && k2 != tr
                                && k1 < proto.max_stack && k2 < proto.max_stack
                                && va < proto.max_stack && vb < proto.max_stack
                                && (info.header..pc).all(|q| matches!(
                                    opcode::opcode(code[q]),
                                    Op::Lt | Op::Le | Op::Eq | Op::Test | Op::Jmp
                                    | Op::LoadBool | Op::Move | Op::LoadK | Op::LoadNil))
                                && cache.regs.iter().enumerate().all(|(r, e)| e.is_none()
                                    || info.phis.iter().any(|&(pr, _)| pr == r))
                                && live_in.get(pc + 4).map(|lv| {
                                    !live_has(lv, va) && !live_has(lv, vb)
                                }).unwrap_or(false);
                            if ok {
                                let k1g = active_int_pins.iter()
                                    .find(|&&(r, _)| r == k1).map(|&(_, g)| g);
                                let k2g = active_int_pins.iter()
                                    .find(|&&(r, _)| r == k2).map(|&(_, g)| g);
                                ok = match (k1g, k2g) {
                                    (Some(g1), Some(g2)) => g1 != g2
                                        && (g1 == RSI || g1 == R11)
                                        && (g2 == RSI || g2 == R11),
                                    _ => false,
                                };
                                if ok {
                                    let swap_fb = format!("swapfb{}", pc);
                                    let k1 = k1g.unwrap();
                                    let k2 = k2g.unwrap();
                                    let nb = info.swap_no_bounds;
                                    let high = info.swap_high_gpr;
                                    // key1 -> addr RDX, value RAX; key2 -> addr RCX,
                                    // value R8.  R8 also holds the dense zero-key slot
                                    // address until key2's value is loaded.
                                    if nb && high == Some(k1) {
                                        asm.lea_r64_idx_scale8(RDX, R9, k1, -8);
                                        asm.cmp_word_mem_imm(RDX, 6, 0x7ff9);
                                        asm.jcc_label(CC_E, &swap_fb);
                                        asm.mov_r64_mem(RAX, RDX, 0);
                                        asm.lea_r64_idx_scale8(RCX, R9, k2, -8);
                                        asm.lea_r64_disp8(R8, R10, 56);
                                        asm.test_r64_r64(k2, k2);
                                        asm.cmovz_r64_r64(RCX, R8);
                                        asm.cmp_word_mem_imm(RCX, 6, 0x7ff9);
                                        asm.jcc_label(CC_E, &swap_fb);
                                        asm.mov_r64_mem(R8, RCX, 0);
                                        asm.mov_mem_r64(RDX, 0, R8);
                                        asm.mov_mem_r64(RCX, 0, RAX);
                                    } else if nb && high == Some(k2) {
                                        asm.lea_r64_idx_scale8(RDX, R9, k1, -8);
                                        asm.lea_r64_disp8(R8, R10, 56);
                                        asm.test_r64_r64(k1, k1);
                                        asm.cmovz_r64_r64(RDX, R8);
                                        asm.cmp_word_mem_imm(RDX, 6, 0x7ff9);
                                        asm.jcc_label(CC_E, &swap_fb);
                                        asm.mov_r64_mem(RAX, RDX, 0);
                                        asm.lea_r64_idx_scale8(RCX, R9, k2, -8);
                                        asm.cmp_word_mem_imm(RCX, 6, 0x7ff9);
                                        asm.jcc_label(CC_E, &swap_fb);
                                        asm.mov_r64_mem(R8, RCX, 0);
                                        asm.mov_mem_r64(RDX, 0, R8);
                                        asm.mov_mem_r64(RCX, 0, RAX);
                                    } else {
                                        asm.lea_r64_disp8(R8, R10, 56);
                                        asm.lea_r64_idx_scale8(RDX, R9, k1, -8);
                                        asm.cmp_r64_r64(k1, RDI);
                                        asm.jcc_label(CC_A, &swap_fb);
                                        asm.test_r64_r64(k1, k1);
                                        asm.cmovz_r64_r64(RDX, R8);
                                        asm.cmp_word_mem_imm(RDX, 6, 0x7ff9);
                                        asm.jcc_label(CC_E, &swap_fb);
                                        asm.mov_r64_mem(RAX, RDX, 0);
                                        asm.lea_r64_idx_scale8(RCX, R9, k2, -8);
                                        asm.cmp_r64_r64(k2, RDI);
                                        asm.jcc_label(CC_A, &swap_fb);
                                        asm.test_r64_r64(k2, k2);
                                        asm.cmovz_r64_r64(RCX, R8);
                                        asm.cmp_word_mem_imm(RCX, 6, 0x7ff9);
                                        asm.jcc_label(CC_E, &swap_fb);
                                        asm.mov_r64_mem(R8, RCX, 0);
                                        asm.mov_mem_r64(RDX, 0, R8);
                                        asm.mov_mem_r64(RCX, 0, RAX);
                                    }
                                    if info.int_pin_no_double {
                                        deferred.push(Deferred::DeoptFlushPins {
                                            label: swap_fb, flush: gtk_snap.clone(), pc,
                                            pins: active_int_pins.clone(),
                                        });
                                    } else {
                                        deferred.push(Deferred::DeoptFlush { label: swap_fb, flush: gtk_snap.clone(), pc, copies: Vec::new() });
                                    }
                                    has_deopt = true;
                                    skip_until = pc + 4;
                                    tc_r10 = None; tc_rsi = None;
                                    cse_last = None; field_verified = None; rk_cse = None;
                                    r10_valid = false; fast_tbl_valid = false;
                                    rax_holds_reg = None; rax_unstored_reg = None;
                                    pc += 1;
                                    continue;
                                }
                            }
                        }
                    }
                    false
                } else { false };
                let _ = swap_here;
                let c_is_str = c & 0x100 != 0 && proto.constants.get(c & 0xff)
                    .map(|&v| tag_of(v) == TAG_STRING).unwrap_or(false);
                if c_is_str {
                    field_verified = None;
                    let ci = (c & 0xff) as i32;
                    let tr = (b & 0xff) as usize;
                    let fs = field_site_ctr;
                    field_site_ctr += 1;
                    let cdisp_slot = -((((fs * 2 + 1) * 8) as i32));
                    let cdisp_shape = -((((fs * 2 + 2) * 8) as i32));
                    let slow = format!("gfs_slow{}", pc);
                    let cms = format!("gfs_cms{}", pc);
                    let full_l = format!("gfs_full{}", pc);
                    let field_l = format!("gfs_field{}", pc);
                    let nfail = format!("gfs_nfail{}", pc);
                    let cont = format!("gfs_cont{}", pc);
                    let can_cond = tc_r10 == Some(tr);
                    let cse_hit: Option<(usize, CacheEntry)> = if can_cond {
                        match cse_last {
                            Some((t, k, sr, _epc)) if t == tr && k == ci as usize => {
                                match cache.regs.get(sr).copied().flatten() {
                                    Some(e) => Some((sr, e)),
                                    None => None,
                                }
                            }
                            _ => None,
                        }
                    } else { None };
                    if std::env::var_os("LUA514RS_CDBG").is_some() {
                        if let Some((t, k, sr, ep)) = cse_last {
                            if t == tr && k == ci as usize {
                                eprintln!("CSEDBG pc={} can_cond={} src={} cache={:?} r10v={}", pc, can_cond, sr, cache.regs.get(sr).copied().flatten().map(|e| (e.slot,e.dirty)), r10_valid);
                            }
                        }
                    }
                    let cse_alias = cse_hit.and_then(|(sr, e)| {
                        let dead_after = live_in.get((pc + 1).min(code.len()))
                            .map(|lv| !live_has(lv, sr)).unwrap_or(false);
                        if dead_after || sr == a { Some((sr, e)) } else { None }
                    });
                    let res_slot = match (cse_alias, num_slot) {
                        (Some((_, e)), _) => e.slot,
                        (None, Some(sl)) => sl,
                        (None, None) => 0,
                    };
                    let direct_stack = opt_num_here && cse_hit.is_none()
                        && !result_used_in_cache_before_flush(proto, pc, a, &branch_targets);
                    // Shape-group handling: a run of field accesses on the same
                    // table in one straight-line block shares one shape guard.
                    #[derive(Clone, Copy)]
                    enum GroupMode { None, Start, Join, KeepCse }
                    let group_mode = if let Some(gr) = active_group.as_ref() {
                        if can_cond && r10_valid && fast_tbl_valid && gr.base == tr
                            && opt_num_here {
                            if cse_hit.is_some() {
                                // CSE hit reuses an earlier cached get; keep the
                                // group state (R8/R9/table pointer unchanged).
                                GroupMode::KeepCse
                            } else {
                                GroupMode::Join
                            }
                        } else {
                            close_active_group(&mut active_group, &mut deferred);
                            if opt_num_here && cse_hit.is_none() { GroupMode::Start } else { GroupMode::None }
                        }
                    } else if opt_num_here && cse_hit.is_none() {
                        GroupMode::Start
                    } else { GroupMode::None };
                    let mut my_site_idx: Option<usize> = None;
                    match group_mode {
                        GroupMode::Start => {
                            let store_from_rax = if incoming_unstored == Some(tr) { Some(tr) } else { None };
                            active_group = Some(ActiveGroup {
                                first_pc: pc,
                                base: tr,
                                shape_disp: cdisp_shape,
                                hot_label: format!("group_hot{}", pc),
                                cold_label: format!("group_cold{}", pc),
                                sites: vec![GroupSite { ci: ci as usize, slot_disp: cdisp_slot, patch_off: 0, patch_disp: true }],
                                snap: pre_clear_snap.clone(),
                                store_from_rax,
                            });
                            my_site_idx = Some(0);
                        }
                        GroupMode::Join => {
                            if let Some(gr) = active_group.as_mut() {
                                my_site_idx = Some(gr.sites.len());
                                gr.sites.push(GroupSite { ci: ci as usize, slot_disp: cdisp_slot, patch_off: 0, patch_disp: true });
                            }
                        }
                        GroupMode::None | GroupMode::KeepCse => {}
                    }
                    let defer_pending = opt_num_here && !direct_stack && cse_hit.is_none()
                        && cse_alias.is_none() && a != tr && a < cache.regs.len()
                        && matches!(group_mode, GroupMode::Start | GroupMode::Join)
                        && my_site_idx.is_some()
                        && can_defer_field_load(proto, pc, a, tr, ci as usize, code, &branch_targets, &live_in, &types);
                    if can_cond {
                        if !r10_valid {
                            asm.test_r64_r64(R10, R10);
                            asm.jcc_label(CC_E, &full_l);
                        }
                    } else {
                        if !rax_table_ok {
                            load_reg(&mut asm, RAX, b & 0xff);
                        }
                        if !(rax_table_ok && incoming_rax_table) {
                            asm.mov_r64_r64(RDX, RAX);
                            asm.shr_r64_imm(RDX, 48);
                            asm.cmp_imm(RDX, 0x7ffc);
                            asm.jcc_label(CC_NE, &slow);
                        }
                        asm.mov_r64_r64(R10, RAX);
                        asm.and_r64_r64(R10, R15);
                    }
                    if !can_cond || !fast_tbl_valid {
                        asm.mov_r64_mem(R8, R10, 0);
                        asm.mov_r64_mem(R9, R10, 112);
                    }
                    if let Some((sr, e)) = cse_hit {
                        if cse_alias.is_none() {
                            let x = CACHE_XMM[e.slot];
                            if opt_num_here {
                                let xmm = CACHE_XMM[res_slot];
                                if res_slot != e.slot {
                                    asm.movsd_xmm_xmm(xmm, x);
                                }
                            } else {
                                asm.movq_r64_xmm(RAX, x);
                                if !fuse_test { store_reg(&mut asm, a, RAX); }
                            }
                            let _ = sr;
                            asm.jmp_label(&cont);
                        }
                    }
                    if cse_alias.is_none() {
                        asm.label(&field_l);
                        let mut patched_direct = false;
                        let mut loaded_xmm = false;
                        match group_mode {
                            GroupMode::Start => {
                                asm.cmp_r64_mem(R8, RBP, cdisp_shape);
                                asm.jcc_label(CC_NE, &format!("group_cold{}", pc));
                                asm.label(&format!("group_hot{}", pc));
                                if !defer_pending {
                                    if opt_num_here && !direct_stack {
                                        let xmm = CACHE_XMM[res_slot];
                                        let doff = asm.buf.len() + 5;
                                        asm.movsd_xmm_mem_disp32(xmm, R9, 0);
                                        loaded_xmm = true;
                                        if let Some(gr) = active_group.as_mut() {
                                            if let Some(site) = gr.sites.last_mut() {
                                                site.patch_off = doff; site.patch_disp = true;
                                            }
                                        }
                                    } else {
                                        let doff = asm.buf.len() + 3;
                                        asm.mov_r64_mem_disp32(RAX, R9, 0);
                                        if let Some(gr) = active_group.as_mut() {
                                            if let Some(site) = gr.sites.last_mut() {
                                                site.patch_off = doff; site.patch_disp = true;
                                            }
                                        }
                                    }
                                }
                                patched_direct = true;
                            }
                            GroupMode::Join => {
                                if !defer_pending {
                                    if opt_num_here && !direct_stack {
                                        let xmm = CACHE_XMM[res_slot];
                                        let doff = asm.buf.len() + 5;
                                        asm.movsd_xmm_mem_disp32(xmm, R9, 0);
                                        loaded_xmm = true;
                                        if let Some(gr) = active_group.as_mut() {
                                            if let Some(site) = gr.sites.last_mut() {
                                                site.patch_off = doff; site.patch_disp = true;
                                            }
                                        }
                                    } else {
                                        let doff = asm.buf.len() + 3;
                                        asm.mov_r64_mem_disp32(RAX, R9, 0);
                                        if let Some(gr) = active_group.as_mut() {
                                            if let Some(site) = gr.sites.last_mut() {
                                                site.patch_off = doff; site.patch_disp = true;
                                            }
                                        }
                                    }
                                }
                                patched_direct = true;
                            }
                            GroupMode::None | GroupMode::KeepCse => {
                                asm.cmp_r64_mem(R8, RBP, cdisp_shape);
                                asm.jcc_label(CC_NE, &cms);
                                asm.mov_r64_mem(RDX, RBP, cdisp_slot);
                            }
                        }
                        if !defer_pending {
                            if !patched_direct {
                                asm.mov_r64_mem_idx(RAX, R9, RDX, 0);
                            }
                            if opt_num_here && !direct_stack {
                                if !loaded_xmm {
                                    let xmm = CACHE_XMM[res_slot];
                                    asm.movq_xmm_r64(xmm, RAX);
                                }
                            } else {
                                if !fuse_test { store_reg(&mut asm, a, RAX); }
                            }
                        }
                    }
                    asm.label(&cont);
                    let restore = pin_mask_of(pin_rsi, &active_int_pins);
                    deferred.push(Deferred::GetStrCold {
                        pc, a, b: b & 0xff, ci: ci as usize, tr,
                        opt: opt_num_here,
                        res_slot,
                        can_cond,
                        cold_field: cse_alias.is_some(),
                        cd_slot: cdisp_slot, cd_shape: cdisp_shape,
                        snap: gtk_snap.clone(),
                        hoist: cache.inv_xmm.clone(),
                        restore,
                    });
                    has_deopt = true;
                    if let Some((sr, e)) = cse_alias {
                        if sr != a && sr < cache.regs.len() {
                            cache.regs[sr] = None;
                        }
                        if opt_num_here && a < cache.regs.len() {
                            cache.regs[a] = Some(CacheEntry { slot: e.slot, dirty: false });
                            cache.pending[a] = None;
                        }
                    } else if opt_num_here {
                        let slot = num_slot.unwrap();
                        if a < cache.regs.len() {
                            if direct_stack {
                                cache.regs[a] = None;
                                cache.pending[a] = None;
                            } else {
                                cache.regs[a] = Some(CacheEntry { slot, dirty: false });
                                cache.pending[a] = if defer_pending {
                                    my_site_idx.map(|site| PendingField { site })
                                } else { None };
                            }
                        }
                    }
                    tc_rsi = None; // string lookup clobbers RSI
                    if a == tr {
                        close_active_group(&mut active_group, &mut deferred);
                        tc_r10 = None;
                        cse_last = None; field_verified = None;
                        rk_cse = None;
                        r10_valid = false; fast_tbl_valid = false;
                    } else {
                        tc_r10 = Some(tr);
                        tc_r10_pc = pc;
                        cse_last = Some((tr, ci as usize, a, pc));
                        if opt_num_here && cse_hit.is_none() {
                            field_verified = Some((tr, ci as usize, cdisp_slot, cdisp_shape));
                        }
                        r10_valid = true;
                        fast_tbl_valid = true;
                    }
                    pc += 1;
                    continue;
                }
                let mut verify_npc = pc + 1;
                let mut verify_next = pc + 1 < code.len() && skip_until <= pc + 1;
                while verify_next && verify_npc < code.len() {
                    let i2 = code[verify_npc];
                    if branch_targets.contains(&verify_npc) {
                        verify_next = false;
                        break;
                    }
                    let o2 = opcode::opcode(i2);
                    if o2 == Op::Move && (opcode::b(i2) & 0x100) == 0
                        && opcode::a(i2) == (opcode::b(i2) & 0xff)
                    {
                        verify_npc += 1;
                        continue;
                    }
                    break;
                }
                if verify_next {
                    verify_next = verify_npc < code.len()
                        && opcode::opcode(code[verify_npc]) == Op::GetTableRK
                        && (opcode::b(code[verify_npc]) & 0x100) == 0
                        && (opcode::b(code[verify_npc]) & 0xff) as usize == a;
                }
                let mut skipped_store = false;
                let can_skip_store = verify_next
                    && active_group.is_none()
                    && !opt_num_here
                    && opt_num_get.get(verify_npc).copied().unwrap_or(false)
                    && loop_infos.iter().any(|li| li.header == pc)
                    && live_in.get(pc).map(|lv| !live_has(lv, a)).unwrap_or(false);
                let done_verified = format!("gt_donev{}", pc);
                let slow = format!("gt_slow{}", pc);
                let raw = format!("gt_raw{}", pc);
                let done = format!("gt_done{}", pc);
                let ihash = format!("gt_ihash{}", pc);
                let ih_nz = format!("gt_ihnz{}", pc);
                let ih_hd = format!("gt_ihhd{}", pc);
                let ih_probe = format!("gt_ihprobe{}", pc);
                let ih_found = format!("gt_ihfound{}", pc);
                let tr = (b & 0xff) as usize;
                let for_arr_here = active_loop.map(|li| {
                    let info = &loop_infos[li];
                    info.for_arr && info.tbl_regs.contains(&tr)
                        && pc > info.header && pc <= info.backedge
                }).unwrap_or(false);
                let for_arr_regs = if for_arr_here {
                    active_loop.and_then(|li| loop_infos[li].tbl_regs.iter().position(|&r| r == tr))
                        .map(|i| if i == 0 { (R9, RDI) } else { (R11, R8) })
                } else { None };
                let inv_slot = inv_map.get(&tr).copied();
                let inv_hoist = inv_arr_map.get(&tr).copied();
                let treg: u8 = if inv_slot.is_some() { R10 } else if tc_r10 == Some(tr) { R10 } else if pin_mask_of(pin_rsi, &active_int_pins) & 1 == 0 && tc_rsi == Some(tr) { RSI } else if tc_r10.is_none() { R10 } else if pin_mask_of(pin_rsi, &active_int_pins) & 1 == 0 && tc_rsi.is_none() { RSI } else { R10 };
                let cond = for_arr_here || (inv_slot.is_none() && (tc_r10 == Some(tr) || (pin_mask_of(pin_rsi, &active_int_pins) & 1 == 0 && tc_rsi == Some(tr))));
                let arr_hoist_loop = active_loop.map(|li| {
                    let info = &loop_infos[li];
                    info.hoist_arr && info.tbl_regs.len() == 1 && info.tbl_regs[0] == tr
                        && pc > info.header && pc <= info.backedge
                }).unwrap_or(false);
                let r10_trusted = active_loop.map(|li| {
                    let info = &loop_infos[li];
                    info.hoist_tbl && info.tbl_regs.len() == 1 && info.tbl_regs[0] == tr
                        && pc > info.header && pc <= info.backedge
                }).unwrap_or(false);
                let full_l = format!("gt_full{}", pc);
                let field_l = format!("gt_field{}", pc);
                if let Some(slotoff) = inv_slot {
                    if inv_hoist.is_none() {
                        asm.mov_r64_mem(R10, R13, slotoff as i32);
                    }
                } else if cond {
                    if !r10_trusted && !for_arr_here {
                        asm.test_r64_r64(treg, treg);
                        asm.jcc_label(CC_E, &full_l);
                    }
                    asm.label(&field_l);
                } else {
                    load_reg(&mut asm, RAX, tr);
                    asm.mov_r64_r64(RDX, RAX);
                    asm.shr_r64_imm(RDX, 48);
                    asm.cmp_imm(RDX, 0x7ffc);
                    asm.jcc_label(CC_NE, &slow);
                    asm.mov_r64_r64(treg, RAX);
                    asm.and_r64_r64(treg, R15);
                }
                if rk_const_zero(proto, c) && inv_hoist.is_none() && !verify_next {
                    let zmiss = format!("gt_zm{}", pc);
                    asm.mov_r64_mem_disp32(RAX, treg, 56);
                    asm.mov_imm64(RCX, NIL);
                    asm.cmp_r64_r64(RAX, RCX);
                    asm.jcc_label(CC_E, &zmiss);
                    if !fuse_test { store_reg(&mut asm, a, RAX); }
                    asm.jmp_label(&done);
                    asm.label(&zmiss);
                }
                if let Some(ki) = rk_const_pos_int(proto, c) {
                    if let Some(&(_, arr, len)) = inv_hoist.as_ref() {
                        asm.mov_r64_mem(R8, R13, len as i32);
                        if ki == 1 {
                            asm.test_r64_r64(R8, R8);
                            asm.jcc_label(CC_E, &raw);
                        } else {
                            asm.cmp_imm(R8, ki as i32);
                            asm.jcc_label(CC_B, &raw);
                        }
                        asm.mov_r64_mem(R8, R13, arr as i32);
                    } else {
                        asm.mov_r64_mem(R8, treg, 40);
                        if ki == 1 {
                            asm.test_r64_r64(R8, R8);
                            asm.jcc_label(CC_E, &raw);
                        } else {
                            asm.cmp_imm(R8, ki as i32);
                            asm.jcc_label(CC_B, &raw);
                        }
                        asm.mov_r64_mem(R8, treg, 32);
                    }
                    if ki == 1 {
                        asm.mov_r64_mem(RAX, R8, 0);
                    } else {
                        asm.mov_r64_mem(RAX, R8, ((ki - 1) * 8) as i32);
                    }
                    asm.mov_r64_r64(RCX, RAX);
                    asm.shr_r64_imm(RCX, 48);
                    asm.cmp_imm(RCX, 0x7ff9);
                    asm.jcc_label(CC_E, &raw);
                    if !fuse_test { store_reg(&mut asm, a, RAX); }
                    asm.jmp_label(&done);
                }
                let gt_nil = format!("gt_nil{}", pc);
                let key_cached_x = if cache_enabled && c & 0x100 == 0 {
                    cache.regs.get(c & 0xff).copied().flatten().map(|e| CACHE_XMM[e.slot])
                } else { None };
                let key_is_int = operand_is_int(proto, tys, c)
                    || (c & 0x100 == 0 && active_loop.map(|li| loop_infos[li].int_phis.iter().any(|&pr| pr == (c & 0xff))).unwrap_or(false));
                let pin_key_x = if pin_rsi && key_is_int && c & 0x100 == 0 {
                    active_loop.and_then(|li| {
                        let (fb, _, px) = loop_pin_index_x(&loop_infos[li])?;
                        let kr = (c & 0xff) as usize;
                        if kr == fb + 3 || kr == fb + 4 {
                            Some(key_cached_x.unwrap_or(px))
                        } else { None }
                    })
                } else { None };
                let hash_key_xmm;
                let mut pin_key_deferred = false;
                let mut pin_gpr: u8 = RSI;
                let gpr_pin = if c & 0x100 == 0 {
                    active_int_pins.iter().find(|&&(r, _)| r == (c & 0xff) as usize).map(|&(_, g)| g)
                        .or(if for_arr_here && pin_rsi { Some(RSI) } else { None })
                } else { None };
                let gpr_key_direct = gpr_pin.is_some() && inv_hoist.is_none();
                if let Some(kx) = pin_key_x {
                    hash_key_xmm = kx;
                    if inv_hoist.is_some() && inv_hoist_ok {
                        pin_key_deferred = true;
                    } else if !for_arr_here {
                        asm.mov_r64_r64(RDX, RSI);
                    }
                } else if let Some(gpr) = gpr_pin {
                    pin_gpr = gpr;
                    hash_key_xmm = key_cached_x.unwrap_or_else(|| {
                        let kr = (c & 0xff) as usize;
                        let sl = active_phi.get(kr).copied().flatten().unwrap_or(0);
                        CACHE_XMM[sl]
                    });
                    if inv_hoist.is_some() && inv_hoist_ok {
                        pin_key_deferred = true;
                    } else if !gpr_key_direct {
                        asm.mov_r64_r64(RDX, gpr);
                    }
                } else if key_is_int {
                    if let Some(kx) = key_cached_x {
                        asm.cvttsd2si(RDX, kx);
                        hash_key_xmm = kx;
                    } else {
                        load_rk(&mut asm, proto, c, RDX);
                        asm.movq_xmm_r64(XMM1, RDX);
                        asm.cvttsd2si(RDX, XMM1);
                        hash_key_xmm = XMM1;
                    }
                } else {
                    if let Some(kx) = key_cached_x {
                        asm.movsd_xmm_xmm(XMM0, kx);
                        hash_key_xmm = kx;
                    } else {
                        load_rk(&mut asm, proto, c, RDX);
                        asm.movq_xmm_r64(XMM0, RDX);
                        hash_key_xmm = XMM0;
                    }
                    asm.cvttsd2si(RDX, XMM0);
                    asm.cvtsi2sd(XMM1, RDX);
                    asm.ucomisd(XMM0, XMM1);
                    asm.jcc_label(CC_JP, &raw);
                    asm.jcc_label(CC_NE, &raw);
                }
                let dyn_zero_get = if gpr_key_direct && !verify_next { gpr_pin } else { None };
                let num_zero_get = !gpr_key_direct && inv_hoist.is_none() && !verify_next;
                let defer_cold_inv = inv_hoist.is_some() && pin_key_deferred && pin_rsi && !verify_next
                    && rk_const_pos_int(proto, c).is_none();
                let defer_cold = ((r10_trusted || for_arr_here) && gpr_key_direct && gpr_pin.is_some()
                    && inv_hoist.is_none() && inv_slot.is_none() && !verify_next
                    && !rk_const_zero(proto, c) && rk_const_pos_int(proto, c).is_none()
                    && (for_arr_here || pin_key_x.is_none()) && !pin_key_deferred && cond)
                    || defer_cold_inv;
                let arr_hoist = arr_hoist_loop && defer_cold;
                let inv_num_fast = cache_enabled && inv_hoist.is_some() && pin_key_deferred && pin_rsi
                    && !verify_next && !rk_const_zero(proto, c) && rk_const_pos_int(proto, c).is_none()
                    && result_used_in_num_arith(proto, pc, a) && cache.alloc_slot().is_some();
                if inv_num_fast {
                    let slot = cache.alloc_slot().unwrap();
                    let x = CACHE_XMM[slot];
                    let cold = format!("gt_invnum{}", pc);
                    let (_, arr, len) = inv_hoist.unwrap();
                    let tr = (b & 0xff) as usize;
                    let inv_pin_here = active_loop.and_then(|li| loop_infos[li].inv_pin)
                        .filter(|&(pt, _, _)| pt == tr);
                    let pending_inv_elem = inv_pin_here.is_some();
                    if inv_pin_here.is_some() {
                        // High 16 bits >= 0x7ff9 (signed) identifies every tagged
                        // value; negative doubles have high bit set and compare
                        // below 0x7ff9 as signed values. The load is deferred so a
                        // following arithmetic op can fold it into a memory operand.
                        asm.cmp_word_mem_idx_imm(R9, pin_gpr, 6, 0x7ff9);
                        asm.jcc_label(CC_GE, &cold);
                    } else {
                        asm.test_r64_r64(pin_gpr, pin_gpr);
                        asm.jcc_label(CC_E, &cold);
                        asm.lea_r64_disp8(RCX, pin_gpr, -1);
                        asm.cmp_r64_mem(RCX, R13, len as i32);
                        asm.jcc_label(CC_AE, &cold);
                        asm.mov_r64_mem(R8, R13, arr as i32);
                        asm.mov_r64_mem_idx(RAX, R8, RCX, 0);
                        asm.movq_xmm_r64(x, RAX);
                        asm.sar_r64_imm(RAX, 48);
                        asm.cmp_imm(RAX, 0x7ff9);
                        asm.jcc_label(CC_GE, &cold);
                    }
                    cache.regs[a] = Some(CacheEntry { slot, dirty: false });
                    cache.pending[a] = None;
                    if pending_inv_elem {
                        cache.pending_arr[a] = Some((R9, pin_gpr));
                    }
                    deferred.push(Deferred::DeoptFlush { label: cold, flush: gtk_snap.clone(), pc, copies: Vec::new() });
                    has_deopt = true;
                }
                let zero_gl = format!("gt_zero{}", pc);
                if !inv_num_fast {
                if let Some(&(_, arr, len)) = inv_hoist.as_ref() {
                    if pin_key_deferred {
                        asm.test_r64_r64(pin_gpr, pin_gpr);
                        asm.jcc_label(CC_E, &zero_gl);
                        asm.lea_r64_disp8(RCX, pin_gpr, -1);
                    } else {
                        asm.lea_r64_disp8(RCX, RDX, -1);
                    }
                    asm.cmp_r64_mem(RCX, R13, len as i32);
                    asm.jcc_label(CC_AE, &ihash);
                    asm.mov_r64_mem(R8, R13, arr as i32);
                    asm.mov_r64_mem_idx(RAX, R8, RCX, 0);
                } else if let Some(gpr) = gpr_pin.filter(|_| gpr_key_direct) {
                    if dyn_zero_get.is_some() {
                        asm.test_r64_r64(gpr, gpr);
                        asm.jcc_label(CC_E, &zero_gl);
                    }
                    asm.lea_r64_disp8(RCX, gpr, -1);
                    if let Some((ar, lr)) = for_arr_regs {
                        asm.cmp_r64_r64(RCX, lr);
                        asm.jcc_label(CC_AE, &ihash);
                        asm.mov_r64_mem_idx(RAX, ar, RCX, 0);
                    } else if arr_hoist {
                        asm.cmp_r64_r64(RCX, RDI);
                        asm.jcc_label(CC_AE, &ihash);
                        asm.mov_r64_mem_idx(RAX, R9, RCX, 0);
                    } else {
                        asm.cmp_r64_mem(RCX, treg, 32);
                        asm.jcc_label(CC_AE, &ihash);
                        asm.mov_r64_mem(R8, treg, 32);
                        asm.mov_r64_mem_idx(RAX, R8, RCX, 0);
                    }
                } else {
                    if num_zero_get {
                        asm.test_r64_r64(RDX, RDX);
                        asm.jcc_label(CC_E, &zero_gl);
                    }
                    asm.lea_r64_disp8(RCX, RDX, -1);
                    asm.cmp_r64_mem(RCX, treg, 32);
                    asm.jcc_label(CC_AE, &ihash);
                    asm.mov_r64_mem(R8, treg, 32);
                    asm.mov_r64_mem_idx(RAX, R8, RCX, 0);
                }
                let fast_arr_tag = arr_hoist && !verify_next
                    && gpr_key_direct && gpr_pin.is_some();
                if fast_arr_tag {
                    asm.cmp_word_mem_idx_imm(R9, RCX, 6, 0x7ff9);
                    asm.jcc_label(CC_E, &ihash);
                    if !fuse_test { store_reg(&mut asm, a, RAX); }
                    if !defer_cold { asm.jmp_label(&done); }
                } else {
                asm.mov_r64_r64(RCX, RAX);
                asm.shr_r64_imm(RCX, 48);
                if verify_next {
                    asm.cmp_imm(RCX, 0x7ffc);
                    asm.jcc_label(CC_NE, &ihash);
                    if can_skip_store {
                        skipped_store = true;
                    } else {
                        if !fuse_test { store_reg(&mut asm, a, RAX); }
                    }
                    asm.jmp_label(&done_verified);
                } else {
                    asm.cmp_imm(RCX, 0x7ff9);
                    asm.jcc_label(CC_E, &ihash);
                    if !fuse_test { store_reg(&mut asm, a, RAX); }
                    if !defer_cold { asm.jmp_label(&done); }
                }
                }
                if !defer_cold {
                if dyn_zero_get.is_some() || num_zero_get || inv_hoist.is_some() {
                    asm.label(&zero_gl);
                    if let Some(&(slotoff, _, _)) = inv_hoist.as_ref() {
                        asm.mov_r64_mem(R10, R13, slotoff as i32);
                    }
                    asm.mov_r64_mem_disp32(RAX, treg, 56);
                    asm.mov_imm64(RCX, NIL);
                    asm.cmp_r64_r64(RAX, RCX);
                    asm.jcc_label(CC_E, &ihash);
                    if !fuse_test { store_reg(&mut asm, a, RAX); }
                    asm.jmp_label(&done);
                }
                // integer key in hash part (e.g. index 0 or sparse)
                asm.label(&ihash);
                if let Some(&(slotoff, _, _)) = inv_hoist.as_ref() {
                    asm.mov_r64_mem(R10, R13, slotoff as i32);
                }
                if let Some(gpr) = gpr_pin.filter(|_| gpr_key_direct) {
                    let hash_reg = if active_int_pins.iter().any(|&(_, pg)| pg == R11) { RCX } else { R11 };
                    asm.movq_r64_xmm(R9, hash_key_xmm);
                    asm.mov_r64_r64(hash_reg, gpr);
                    asm.test_r64_r64(hash_reg, hash_reg);
                    asm.jcc_label(CC_NE, &ih_nz);
                    asm.mov_imm64(hash_reg, 0x9e37_79b9_7f4a_7c15);
                    asm.jmp_label(&ih_hd);
                    asm.label(&ih_nz);
                    asm.mov_r64_r64(RAX, hash_reg);
                    asm.shr_r64_imm(RAX, 33);
                    asm.xor_r64_r64(hash_reg, RAX);
                    asm.mov_imm64(RDX, HASH_MUL); asm.imul_r64_r64(hash_reg, RDX);
                    asm.mov_r64_r64(RAX, hash_reg);
                    asm.shr_r64_imm(RAX, 33);
                    asm.xor_r64_r64(hash_reg, RAX);
                    asm.label(&ih_hd);
                    asm.mov_r64_mem(R8, treg, 96);
                    asm.test_r64_r64(R8, R8);
                    asm.jcc_label(CC_E, &gt_nil);
                    asm.add_imm(R8, -1);
                    asm.and_r64_r64(hash_reg, R8);
                    asm.mov_r64_mem(RDI, treg, 88);
                    asm.label(&ih_probe);
                    asm.mov_r64_mem_idx(RAX, RDI, hash_reg, 0);
                    asm.cmp_r64_r64(RAX, R9);
                    asm.jcc_label(CC_E, &ih_found);
                    asm.cmp_imm(RAX, -1);
                    asm.jcc_label(CC_E, &gt_nil);
                    asm.add_imm(hash_reg, 1);
                    asm.and_r64_r64(hash_reg, R8);
                    asm.jmp_label(&ih_probe);
                    asm.label(&ih_found);
                    asm.mov_r64_mem(RDI, treg, 112);
                    asm.mov_r64_mem_idx(RAX, RDI, hash_reg, 0);
                    if !fuse_test { store_reg(&mut asm, a, RAX); }
                    asm.jmp_label(&done);
                    asm.label(&gt_nil);
                    asm.mov_r64_mem(R8, treg, 0);
                    asm.bt_r64_imm(R8, 62);
                    asm.jcc_label(CC_B, &slow);
                    asm.mov_r64_r64(RAX, R9);
                    asm.add_r64_r64(RAX, RAX);
                    asm.jcc_label(CC_E, &raw);
                    asm.mov_imm64(RAX, NIL);
                    if !fuse_test { store_reg(&mut asm, a, RAX); }
                    asm.jmp_label(&done);
                } else {
                if pin_key_deferred {
                    asm.mov_r64_r64(RDX, pin_gpr);
                }
                asm.movq_r64_xmm(R9, hash_key_xmm);
                asm.mov_r64_r64(R11, RDX);
                // Interpreter key_hash: |x| < 2^53 hashes the integer value,
                // otherwise the bit pattern. Pinned loop counters and small
                // integer constants are guaranteed exact i64, so they skip
                // the range select on the hot path.
                let exact_int_key = pin_key_x.is_some() || gpr_pin.is_some()
                    || rk_const_exact_int(proto, c);
                if !exact_int_key {
                    asm.movq_r64_xmm(RAX, hash_key_xmm);
                    asm.add_r64_r64(RAX, RAX);
                    asm.mov_imm64(RCX, 0x8680_0000_0000_0000u64);
                    asm.cmp_r64_r64(RAX, RCX);
                    let ih_bits = format!("ihgb{}", pc);
                    let ih_done = format!("ihgd{}", pc);
                    asm.jcc_label(CC_AE, &ih_bits);
                    asm.jmp_label(&ih_done);
                    asm.label(&ih_bits);
                    asm.mov_r64_r64(R11, R9);
                    asm.label(&ih_done);
                }
                asm.test_r64_r64(R11, R11);
                asm.jcc_label(CC_NE, &ih_nz);
                asm.mov_imm64(R11, 0x9e37_79b9_7f4a_7c15);
                asm.jmp_label(&ih_hd);
                asm.label(&ih_nz);
                asm.mov_r64_r64(RAX, R11);
                asm.shr_r64_imm(RAX, 33);
                asm.xor_r64_r64(R11, RAX);
                asm.mov_imm64(RDX, HASH_MUL); asm.imul_r64_r64(R11, RDX);
                asm.mov_r64_r64(RAX, R11);
                asm.shr_r64_imm(RAX, 33);
                asm.xor_r64_r64(R11, RAX);
                asm.label(&ih_hd);
                asm.mov_r64_mem(R8, treg, 96);
                asm.test_r64_r64(R8, R8);
                asm.jcc_label(CC_E, &gt_nil);
                asm.add_imm(R8, -1);
                asm.and_r64_r64(R11, R8);
                asm.mov_r64_mem(RDI, treg, 88);
                asm.label(&ih_probe);
                asm.mov_r64_mem_idx(RAX, RDI, R11, 0);
                asm.cmp_r64_r64(RAX, R9);
                asm.jcc_label(CC_E, &ih_found);
                asm.cmp_imm(RAX, -1);
                asm.jcc_label(CC_E, &gt_nil);
                asm.add_imm(R11, 1);
                asm.and_r64_r64(R11, R8);
                asm.jmp_label(&ih_probe);
                asm.label(&ih_found);
                asm.mov_r64_mem(RDI, treg, 112);
                asm.mov_r64_mem_idx(RAX, RDI, R11, 0);
                if !fuse_test { store_reg(&mut asm, a, RAX); }
                for &(pr, pg) in &active_int_pins {
                    if pg == R11 {
                        if let Some(Some(psl)) = active_phi.get(pr).copied() {
                            asm.cvttsd2si(R11, CACHE_XMM[psl]);
                        }
                    }
                }
                asm.jmp_label(&done);
                asm.label(&gt_nil);
                for &(pr, pg) in &active_int_pins {
                    if pg == R11 {
                        if let Some(Some(psl)) = active_phi.get(pr).copied() {
                            asm.cvttsd2si(R11, CACHE_XMM[psl]);
                        }
                    }
                }
                asm.mov_r64_mem(R8, treg, 0);
                asm.bt_r64_imm(R8, 62);
                asm.jcc_label(CC_B, &slow);
                // +/-0.0 missed in the probe: a stored opposite-sign zero is
                // value-equal. r9 is the key bit pattern; two's-complement
                // doubling maps both +0.0 and -0.0 to zero.
                asm.mov_r64_r64(RAX, R9);
                asm.add_r64_r64(RAX, RAX);
                asm.jcc_label(CC_E, &raw);
                asm.mov_imm64(RAX, NIL);
                if !fuse_test { store_reg(&mut asm, a, RAX); }
                asm.jmp_label(&done);
                }
                asm.label(&raw);
                // Peek at the metatable flag: only raw misses need __index.
                if let Some(&(slotoff, _, _)) = inv_hoist.as_ref() {
                    asm.mov_r64_mem(R10, R13, slotoff as i32);
                }
                if pin_key_deferred {
                    asm.mov_r64_r64(RDX, pin_gpr);
                }
                asm.mov_r64_mem(R8, treg, 0);
                asm.bt_r64_imm(R8, 62);
                asm.jcc_label(CC_B, &slow);
                if !gtk_snap.is_empty() {
                    emit_cache_flush_snapshot(&mut asm, &gtk_snap, &format!("gtkrf{}", pc));
                }
                emit_helper_call_pin(&mut asm, jit_get_table_raw as usize, &[a as u64, b as u64, c as u64], pin_mask_of(pin_rsi, &active_int_pins));
                emit_inv_arr_reload(&mut asm, &inv_arr_reloads);
                if !gtk_snap.is_empty() {
                    emit_cache_reload_snapshot(&mut asm, &gtk_snap);
                }
                for &(ir, ix) in &cache.inv_xmm {
                    reload_inv_one(&mut asm, ir, ix);
                }
                if r10_trusted {
                    asm.mov_r64_mem(R10, RBX, reg_disp(tr));
                    asm.and_r64_r64(R10, R15);
                } else {
                    asm.xor_r64_r64(R10, R10);
                }
                if pin_mask_of(pin_rsi, &active_int_pins) & 1 == 0 { asm.xor_r64_r64(RSI, RSI); }
                load_reg(&mut asm, RAX, a);
                asm.jmp_label(&done);
                asm.label(&slow);
                if r10_trusted {
                    if !gtk_snap.is_empty() {
                        emit_cache_flush_snapshot(&mut asm, &gtk_snap, &format!("gtksf{}", pc));
                    }
                    emit_deopt(&mut asm, pc);
                    has_deopt = true;
                } else {
                if !gtk_snap.is_empty() {
                    emit_cache_flush_snapshot(&mut asm, &gtk_snap, &format!("gtksf{}", pc));
                }
                emit_helper_checked_pin(&mut asm, jit_get_table as usize, &[a as u64, b as u64, c as u64], "jit_err", pin_mask_of(pin_rsi, &active_int_pins));
                emit_inv_arr_reload(&mut asm, &inv_arr_reloads);
                if !gtk_snap.is_empty() {
                    emit_cache_reload_snapshot(&mut asm, &gtk_snap);
                }
                for &(ir, ix) in &cache.inv_xmm {
                    reload_inv_one(&mut asm, ir, ix);
                }
                asm.xor_r64_r64(R10, R10);
                if pin_mask_of(pin_rsi, &active_int_pins) & 1 == 0 { asm.xor_r64_r64(RSI, RSI); }
                load_reg(&mut asm, RAX, a);
                asm.jmp_label(&done);
                }
                if cond {
                    asm.label(&full_l);
                    load_reg(&mut asm, RAX, tr);
                    asm.mov_r64_r64(RDX, RAX);
                    asm.shr_r64_imm(RDX, 48);
                    asm.cmp_imm(RDX, 0x7ffc);
                    asm.jcc_label(CC_NE, &slow);
                    asm.mov_r64_r64(treg, RAX);
                    asm.and_r64_r64(treg, R15);
                    asm.jmp_label(&field_l);
                }
                }
                if defer_cold {
                    deferred.push(Deferred::HoistGetCold {
                        pc, a, b, c, tr,
                        key_gpr: gpr_pin.unwrap_or(pin_gpr),
                        hash_key_xmm,
                        pin_mask: pin_mask_of(pin_rsi, &active_int_pins),
                        arr_hoist: arr_hoist || for_arr_here,
                        inv_slot: if defer_cold_inv { inv_slot } else { None },
                        snap: gtk_snap.clone(),
                        hoist: cache.inv_xmm.clone(),
                    });
                    has_deopt = true;
                }
                }
                if verify_next {
                    asm.label(&done);
                    asm.mov_r64_r64(RDX, RAX);
                    asm.shr_r64_imm(RDX, 48);
                    asm.cmp_imm(RDX, 0x7ffc);
                    let next_c = opcode::c(code[verify_npc]);
                    let next_is_str = next_c & 0x100 != 0 && proto.constants.get(next_c & 0xff)
                        .map(|&v| tag_of(v) == TAG_STRING).unwrap_or(false);
                    let next_slow = if next_is_str { format!("gfs_slow{}", verify_npc) } else { format!("gt_slow{}", verify_npc) };
                    asm.jcc_label(CC_NE, &next_slow);
                    asm.label(&done_verified);
                    rax_table_verified = true;
                } else {
                    asm.label(&done);
                }
                if tc_r10 == Some(a) { tc_r10 = None; }
                if tc_rsi == Some(a) { tc_rsi = None; }
                if a != tr && inv_hoist.is_none() {
                    if treg == R10 { tc_r10 = Some(tr); tc_r10_pc = pc; }
                    else { tc_rsi = Some(tr); tc_rsi_pc = pc; }
                }
                cse_last = None; field_verified = None;
                rk_cse = if c & 0x100 != 0 && a != tr && !c_is_str && inv_slot.is_none() {
                    Some((tr, c, a, pc))
                } else { None };
                r10_valid = false; fast_tbl_valid = false;
                if inv_num_fast {
                    rax_holds_reg = None;
                    rax_unstored_reg = None;
                } else {
                    rax_holds_reg = Some(a);
                    rax_unstored_reg = if skipped_store || fuse_test { Some(a) } else { None };
                }
                if let Some(dl) = rk_cse_done.take() { asm.label(&dl); }
            }
            Op::SetTableRK => {
                if cache_enabled {
                    let a_cached = cache.regs.get(a).copied().flatten().is_some();
                    if a_cached {
                        flush_cache_all(&mut asm, &mut cache);
                    }
                }
                let stk_snap = if cache_enabled { cache_snapshot(&cache) } else { Vec::new() };
                let set_val_known_num = if c & 0x100 != 0 {
                    proto_const_num(proto, c)
                } else {
                    cache.regs.get((c & 0xff) as usize).copied().flatten().is_some()
                        || ty_is_num(operand_ty(proto, tys, c))
                };
                let b_is_str = b & 0x100 != 0 && proto.constants.get(b & 0xff)
                    .map(|&v| tag_of(v) == TAG_STRING).unwrap_or(false);
                if b_is_str {
                    let bi = (b & 0xff) as i32;
                    let ar = a as usize;
                    let fs = field_site_ctr;
                    field_site_ctr += 1;
                    let cdisp_slot = -((((fs * 2 + 1) * 8) as i32));
                    let cdisp_shape = -((((fs * 2 + 2) * 8) as i32));
                    let slow = format!("sts_slow{}", pc);
                    let cms = format!("sts_cms{}", pc);
                    let full_l = format!("sts_full{}", pc);
                    let field_l = format!("sts_field{}", pc);
                    let cont = format!("sts_cont{}", pc);
                    let can_cond = tc_r10 == Some(ar);
                    let group_join = match active_group.as_ref() {
                        Some(gr) => can_cond && r10_valid && fast_tbl_valid && gr.base == ar && set_val_known_num,
                        None => false,
                    };
                    if !group_join {
                        if active_group.is_some() {
                            let compatible = can_cond && r10_valid && fast_tbl_valid
                                && active_group.as_ref().map(|g| g.base == ar).unwrap_or(false)
                                && set_val_known_num;
                            if !compatible {
                                close_active_group(&mut active_group, &mut deferred);
                            }
                        }
                    } else if let Some(gr) = active_group.as_mut() {
                        gr.sites.push(GroupSite { ci: bi as usize, slot_disp: cdisp_slot, patch_off: 0, patch_disp: false });
                    }

                    if can_cond {
                        if !r10_valid {
                            asm.test_r64_r64(R10, R10);
                            asm.jcc_label(CC_E, &full_l);
                        }
                    } else {
                        load_reg(&mut asm, RAX, a);
                        asm.mov_r64_r64(RDX, RAX);
                        asm.shr_r64_imm(RDX, 48);
                        asm.cmp_imm(RDX, 0x7ffc);
                        asm.jcc_label(CC_NE, &slow);
                        asm.mov_r64_r64(R10, RAX);
                        asm.and_r64_r64(R10, R15);
                    }
                    if !can_cond || !fast_tbl_valid {
                        asm.mov_r64_mem(R8, R10, 0);
                        asm.mov_r64_mem(R9, R10, 112);
                    }
                    asm.label(&field_l);
                    let verified_reuse = if can_cond && r10_valid && fast_tbl_valid && tc_r10 == Some(ar) {
                        field_verified.filter(|&(vt, vci, _, _)| vt == ar && vci == bi as usize)
                    } else { None };
                    let dirty_store = if c & 0x100 == 0 && set_val_known_num {
                        cache.regs.get((c & 0xff) as usize).copied().flatten()
                            .filter(|e| e.dirty).map(|e| CACHE_XMM[e.slot])
                    } else { None };
                    if group_join {
                        // Direct patched displacement store; no slot register load.
                    } else if let Some((_, _, vslot, _)) = verified_reuse {
                        asm.mov_r64_mem(RCX, RBP, vslot);
                    } else {
                        asm.cmp_r64_mem(R8, RBP, cdisp_shape);
                        asm.jcc_label(CC_NE, &cms);
                        asm.mov_r64_mem(RCX, RBP, cdisp_slot);
                    }
                    if let Some(x) = dirty_store {
                        if group_join {
                            let doff = asm.buf.len() + 5;
                            asm.movsd_mem_disp32_xmm(R9, 0, x);
                            if let Some(gr) = active_group.as_mut() {
                                if let Some(site) = gr.sites.last_mut() {
                                    site.patch_off = doff; site.patch_disp = true;
                                }
                            }
                        } else {
                            asm.movsd_mem_idx_xmm(R9, RCX, 0, x);
                        }
                        asm.label(&cont);
                    } else {
                        emit_load_rk_store(&mut asm, &cache.regs, c, RDX, &format!("stv{}_1", pc));
                        if !set_val_known_num {
                            asm.movq_xmm_r64(XMM0, RDX);
                            asm.ucomisd(XMM0, XMM0);
                            let noflag = format!("st_nf{}", pc);
                            asm.jcc_label(CC_NP, &noflag);
                            // Tagged non-number value while NaN-flagged: NIL
                            // must delete via the slow path, not store NIL.
                            asm.mov_r64_r64(RAX, RDX);
                            asm.shr_r64_imm(RAX, 48);
                            asm.cmp_imm(RAX, 0x7ff9);
                            asm.jcc_label(CC_E, &slow);
                            asm.mov_imm64(RAX, 0x8000_0000_0000_0000u64);
                            asm.or_r64_r64(R8, RAX);
                            asm.mov_mem_r64(R10, 0, R8);
                            asm.pad_bytes(14);
                            asm.label(&noflag);
                        }
                        if group_join {
                            let doff = asm.buf.len() + 3;
                            asm.mov_mem_disp32_r64(R9, 0, RDX);
                            if let Some(gr) = active_group.as_mut() {
                                if let Some(site) = gr.sites.last_mut() {
                                    site.patch_off = doff; site.patch_disp = true;
                                }
                            }
                        } else {
                            asm.mov_mem_idx_r64(R9, RCX, 0, RDX);
                        }
                        asm.label(&cont);
                    }
                    let restore = pin_mask_of(pin_rsi, &active_int_pins);
                    deferred.push(Deferred::SetStrCold {
                        pc, a, ar, b: b & 0xff, bi: bi as usize, c,
                        can_cond, val_known_num: set_val_known_num,
                        cd_slot: cdisp_slot, cd_shape: cdisp_shape,
                        snap: stk_snap.clone(),
                        regs: cache.regs.clone(),
                        hoist: cache.inv_xmm.clone(),
                        restore,
                    });
                    has_deopt = true;
                    tc_r10 = Some(ar);
                    tc_r10_pc = pc;
                    tc_rsi = None;
                    cse_last = None; field_verified = None;
                    rk_cse = None;
                    r10_valid = true;
                    fast_tbl_valid = true;
                    pc += 1;
                    continue;
                }
                let slow = format!("st_slow{}", pc);
                let raw = format!("st_raw{}", pc);
                let done = format!("st_done{}", pc);
                let ihash = format!("st_ihash{}", pc);
                let ih_nz = format!("st_ihnz{}", pc);
                let ih_hd = format!("st_ihhd{}", pc);
                let ih_probe = format!("st_ihprobe{}", pc);
                let ih_found = format!("st_ihfound{}", pc);
                let fused_val = fused_set_const.get(&pc).copied();
                let tr = a;
                let int_var_here = active_loop.map(|li| {
                    let info = &loop_infos[li];
                    info.int_for_var_step && info.tbl_regs.len() == 1 && info.tbl_regs[0] == tr
                        && pc > info.header && pc < info.backedge
                        && b & 0x100 == 0
                        && info.for_base.map(|fb| (b & 0xff) as usize == fb + 4).unwrap_or(false)
                }).unwrap_or(false);
                if int_var_here {
                    emit_set_value_load(&mut asm, &cache.regs, c, fused_val, RAX, &format!("stiv{}", pc));
                    asm.mov_mem_idx_r64(R9, RSI, -8, RAX);
                    tc_r10 = Some(tr);
                    tc_r10_pc = pc;
                    tc_rsi = None;
                    cse_last = None; field_verified = None;
                    rk_cse = None;
                    r10_valid = false; fast_tbl_valid = false;
                    pc += 1;
                    continue;
                }
                let for_arr_here = active_loop.map(|li| {
                    let info = &loop_infos[li];
                    info.for_arr && info.tbl_regs.contains(&tr)
                        && pc > info.header && pc <= info.backedge
                }).unwrap_or(false);
                let for_arr_regs = if for_arr_here {
                    active_loop.and_then(|li| loop_infos[li].tbl_regs.iter().position(|&r| r == tr))
                        .map(|i| if i == 0 { (R9, RDI) } else { (R11, R8) })
                } else { None };
                let treg: u8 = if tc_r10 == Some(tr) { R10 } else if pin_mask_of(pin_rsi, &active_int_pins) & 1 == 0 && tc_rsi == Some(tr) { RSI } else if tc_r10.is_none() { R10 } else if pin_mask_of(pin_rsi, &active_int_pins) & 1 == 0 && tc_rsi.is_none() { RSI } else { R10 };
                let cond = for_arr_here || (tc_r10 == Some(tr) || (pin_mask_of(pin_rsi, &active_int_pins) & 1 == 0 && tc_rsi == Some(tr)));
                let arr_hoist_loop = active_loop.map(|li| {
                    let info = &loop_infos[li];
                    info.hoist_arr && info.tbl_regs.len() == 1 && info.tbl_regs[0] == tr
                        && pc > info.header && pc <= info.backedge
                }).unwrap_or(false);
                let r10_trusted = active_loop.map(|li| {
                    let info = &loop_infos[li];
                    info.hoist_tbl && info.tbl_regs.len() == 1 && info.tbl_regs[0] == tr
                        && pc > info.header && pc <= info.backedge
                }).unwrap_or(false);
                let full_l = format!("st_full{}", pc);
                let field_l = format!("st_field{}", pc);
                if cond {
                    if !r10_trusted && !for_arr_here {
                        asm.test_r64_r64(treg, treg);
                        asm.jcc_label(CC_E, &full_l);
                    }
                    asm.label(&field_l);
                } else {
                    load_reg(&mut asm, RAX, a);
                    asm.mov_r64_r64(RDX, RAX);
                    asm.shr_r64_imm(RDX, 48);
                    asm.cmp_imm(RDX, 0x7ffc);
                    asm.jcc_label(CC_NE, &slow);
                    asm.mov_r64_r64(treg, RAX);
                    asm.and_r64_r64(treg, R15);
                    asm.mov_r64_mem(R8, treg, 48);
                    asm.mov_r64_r64(RCX, R8);
                    asm.shr_r64_imm(RCX, 48);
                    asm.cmp_imm(RCX, 0x7ff9);
                    asm.jcc_label(CC_NE, &slow);
                }
                if rk_const_zero(proto, b) {
                    let zmiss = format!("st_zm{}", pc);
                    asm.mov_r64_mem_disp32(RAX, treg, 56);
                    asm.mov_imm64(RCX, NIL);
                    asm.cmp_r64_r64(RAX, RCX);
                    asm.jcc_label(CC_E, &zmiss);
                    emit_zero_slot_store(&mut asm, &cache.regs, c, treg, set_val_known_num, &done, &format!("stzc{}", pc));
                    asm.label(&zmiss);
                }
                if let Some(ki) = rk_const_pos_int(proto, b) {
                    let ina = format!("st_cin{}", pc);
                    let app = format!("st_capp{}", pc);
                    asm.mov_r64_mem(R8, treg, 40);
                    asm.mov_imm64(RCX, (ki - 1) as u64);
                    asm.cmp_r64_r64(RCX, R8);
                    asm.jcc_label(CC_B, &ina);
                    asm.jcc_label(CC_E, &app);
                    asm.jmp_label(&raw);
                    asm.label(&ina);
                    asm.mov_r64_mem(R8, treg, 32);
                    emit_load_rk_store(&mut asm, &cache.regs, c, RAX, &format!("stv{}_3", pc));
                    asm.mov_mem_idx_r64(R8, RCX, 0, RAX);
                    asm.jmp_label(&done);
                    asm.label(&app);
                    asm.mov_r64_mem(R9, treg, 48);
                    asm.shr_r64_imm(R9, 48);
                    asm.cmp_imm(R9, 0x7ff9);
                    asm.jcc_label(CC_NE, &slow);
                    asm.mov_r64_mem(R9, treg, 64);
                    asm.cmp_r64_r64(R9, R8);
                    asm.jcc_label(CC_BE, &raw);
                    asm.mov_r64_mem(RDI, treg, 32);
                    emit_load_rk_store(&mut asm, &cache.regs, c, RAX, &format!("stv{}_4", pc));
                    asm.mov_mem_idx_r64(RDI, R8, 0, RAX);
                    asm.add_imm(R8, 1);
                    asm.mov_mem_r64(treg, 40, R8);
                    asm.jmp_label(&done);
                }
                let key_cached_x = if cache_enabled && b & 0x100 == 0 {
                    cache.regs.get(b & 0xff).copied().flatten().map(|e| CACHE_XMM[e.slot])
                } else { None };
                let key_is_int = operand_is_int(proto, tys, b)
                    || (b & 0x100 == 0 && active_loop.map(|li| loop_infos[li].int_phis.iter().any(|&pr| pr == (b & 0xff))).unwrap_or(false));
                let hash_key_xmm;
                let set_gpr_pin = if b & 0x100 == 0 {
                    active_int_pins.iter().find(|&&(r, _)| r == (b & 0xff) as usize).map(|&(_, g)| g)
                        .or(if for_arr_here && pin_rsi { Some(RSI) } else { None })
                } else { None };
                if let Some(gpr) = set_gpr_pin {
                    hash_key_xmm = key_cached_x.unwrap_or_else(|| {
                        let kr = (b & 0xff) as usize;
                        let sl = active_phi.get(kr).copied().flatten().unwrap_or(0);
                        CACHE_XMM[sl]
                    });
                    let _ = gpr;
                } else if key_is_int {
                    if let Some(kx) = key_cached_x {
                        asm.cvttsd2si(RDX, kx);
                        hash_key_xmm = kx;
                    } else {
                        load_rk(&mut asm, proto, b, RDX);
                        asm.movq_xmm_r64(XMM1, RDX);
                        asm.cvttsd2si(RDX, XMM1);
                        hash_key_xmm = XMM1;
                    }
                } else {
                    if let Some(kx) = key_cached_x {
                        asm.movsd_xmm_xmm(XMM0, kx);
                        hash_key_xmm = kx;
                    } else {
                        load_rk(&mut asm, proto, b, RDX);
                        asm.movq_xmm_r64(XMM0, RDX);
                        hash_key_xmm = XMM0;
                    }
                    asm.cvttsd2si(RDX, XMM0);
                    asm.cvtsi2sd(XMM1, RDX);
                    asm.ucomisd(XMM0, XMM1);
                    asm.jcc_label(CC_JP, &raw);
                    asm.jcc_label(CC_NE, &raw);
                }
                let in_array = format!("st_inarr{}", pc);
                let try_append = format!("st_app{}", pc);
                let zero_sl = format!("st_zero{}", pc);
                let num_zero_set = set_gpr_pin.is_none();
                let arr_hoist_num = arr_hoist_loop && set_gpr_pin.is_none() && key_is_int
                    && key_cached_x.is_some() && b & 0x100 == 0
                    && !rk_const_zero(proto, b) && rk_const_pos_int(proto, b).is_none()
                    && active_loop.map(|li| loop_infos[li].for_base.is_some()).unwrap_or(false);
                let defer_cold = (r10_trusted && cond && set_gpr_pin.is_some()
                    && !rk_const_zero(proto, b) && rk_const_pos_int(proto, b).is_none())
                    || (for_arr_here && set_gpr_pin.is_some())
                    || (arr_hoist_num && r10_trusted && cond);
                let arr_hoist = arr_hoist_loop && defer_cold;
                if for_arr_here {
                    let gpr = set_gpr_pin.unwrap();
                    let cold_disp = format!("st_cold{}", pc);
                    asm.test_r64_r64(gpr, gpr);
                    asm.jcc_label(CC_E, &zero_sl);
                    asm.lea_r64_disp8(RCX, gpr, -1);
                    let (ar, lr) = for_arr_regs.unwrap();
                    asm.cmp_r64_r64(RCX, lr);
                    asm.jcc_label(CC_AE, &cold_disp);
                    if fused_val.is_some() || incoming_rax != Some((c & 0xff) as usize) || c & 0x100 != 0 || branch_targets.contains(&pc) {
                        emit_set_value_load(&mut asm, &cache.regs, c, fused_val, RAX, &format!("stv{}_5", pc));
                    }
                    asm.mov_mem_idx_r64(ar, RCX, 0, RAX);
                } else if defer_cold {
                    let cold_disp = format!("st_cold{}", pc);
                    if let Some(gpr) = set_gpr_pin {
                        asm.test_r64_r64(gpr, gpr);
                        asm.jcc_label(CC_E, &zero_sl);
                        asm.lea_r64_disp8(RCX, gpr, -1);
                        if arr_hoist {
                            asm.cmp_r64_r64(RCX, RDI);
                            asm.jcc_label(CC_AE, &cold_disp);
                            emit_set_value_load(&mut asm, &cache.regs, c, fused_val, RAX, &format!("stv{}_5", pc));
                            asm.mov_mem_idx_r64(R9, RCX, 0, RAX);
                        } else {
                            asm.mov_r64_mem(R8, treg, 40);
                            asm.cmp_r64_r64(RCX, R8);
                            asm.jcc_label(CC_AE, &cold_disp);
                            asm.mov_r64_mem(R8, treg, 32);
                            emit_set_value_load(&mut asm, &cache.regs, c, fused_val, RAX, &format!("stv{}_5", pc));
                            asm.mov_mem_idx_r64(R8, RCX, 0, RAX);
                        }
                    } else {
                        // Numeric loop-variable key: RDX already holds the
                        // converted integer key from the key_is_int path.
                        asm.test_r64_r64(RDX, RDX);
                        asm.jcc_label(CC_E, &zero_sl);
                        asm.lea_r64_disp8(RCX, RDX, -1);
                        if arr_hoist {
                            asm.cmp_r64_r64(RCX, RDI);
                            asm.jcc_label(CC_AE, &cold_disp);
                            emit_set_value_load(&mut asm, &cache.regs, c, fused_val, RAX, &format!("stv{}_5", pc));
                            asm.mov_mem_idx_r64(R9, RCX, 0, RAX);
                        } else {
                            asm.mov_r64_mem(R8, treg, 40);
                            asm.cmp_r64_r64(RCX, R8);
                            asm.jcc_label(CC_AE, &cold_disp);
                            asm.mov_r64_mem(R8, treg, 32);
                            emit_set_value_load(&mut asm, &cache.regs, c, fused_val, RAX, &format!("stv{}_5", pc));
                            asm.mov_mem_idx_r64(R8, RCX, 0, RAX);
                        }
                    }
                } else {
                if let Some(gpr) = set_gpr_pin {
                    asm.test_r64_r64(gpr, gpr);
                    asm.jcc_label(CC_E, &zero_sl);
                    asm.mov_r64_mem(R8, treg, 40);
                    asm.lea_r64_disp8(RCX, gpr, -1);
                } else {
                    if num_zero_set {
                        asm.test_r64_r64(RDX, RDX);
                        asm.jcc_label(CC_E, &zero_sl);
                    }
                    asm.mov_r64_mem(R8, treg, 40);
                    asm.lea_r64_disp8(RCX, RDX, -1);
                }
                asm.cmp_r64_r64(RCX, R8);
                asm.jcc_label(CC_B, &in_array);
                asm.jcc_label(CC_E, &try_append);
                asm.jmp_label(&ihash);
                asm.label(&in_array);
                asm.mov_r64_mem(R8, treg, 32);
                emit_set_value_load(&mut asm, &cache.regs, c, fused_val, RAX, &format!("stv{}_5", pc));
                asm.mov_mem_idx_r64(R8, RCX, 0, RAX);
                asm.jmp_label(&done);
                }
                if !defer_cold {
                asm.label(&try_append);
                // New key: __newindex must run unless the table has no metatable.
                asm.mov_r64_mem(RCX, treg, 48);
                asm.shr_r64_imm(RCX, 48);
                asm.cmp_imm(RCX, 0x7ff9);
                asm.jcc_label(CC_NE, &slow);
                // idx == len+1: append in place if the array has spare capacity.
                asm.mov_r64_mem(R9, treg, 64);
                asm.cmp_r64_r64(R9, R8);
                asm.jcc_label(CC_BE, &ihash);
                asm.mov_r64_mem(RDI, treg, 32);
                emit_set_value_load(&mut asm, &cache.regs, c, fused_val, RAX, &format!("stv{}_6", pc));
                asm.mov_mem_idx_r64(RDI, R8, 0, RAX);
                asm.add_imm(R8, 1);
                asm.mov_mem_r64(treg, 40, R8);
                asm.jmp_label(&done);
                if set_gpr_pin.is_some() || num_zero_set {
                    let zmiss = format!("st_zmiss{}", pc);
                    asm.label(&zero_sl);
                    emit_set_value_materialize(&mut asm, c, fused_val);
                    asm.mov_r64_mem_disp32(RAX, treg, 56);
                    asm.mov_imm64(RCX, NIL);
                    asm.cmp_r64_r64(RAX, RCX);
                    asm.jcc_label(CC_E, &zmiss);
                    emit_zero_slot_store(&mut asm, &cache.regs, c, treg, set_val_known_num, &done, &format!("stz{}", pc));
                    asm.label(&zmiss);
                    asm.mov_r64_mem(RCX, treg, 48);
                    asm.shr_r64_imm(RCX, 48);
                    asm.cmp_imm(RCX, 0x7ff9);
                    asm.jcc_label(CC_NE, &slow);
                }
                if let Some(gpr) = set_gpr_pin {
                    let hash_reg = if active_int_pins.iter().any(|&(_, pg)| pg == R11) { RCX } else { R11 };
                    asm.label(&ihash);
                    asm.movq_r64_xmm(R9, hash_key_xmm);
                    asm.mov_r64_r64(hash_reg, gpr);
                    asm.test_r64_r64(hash_reg, hash_reg);
                    asm.jcc_label(CC_NE, &ih_nz);
                    asm.mov_imm64(hash_reg, 0x9e37_79b9_7f4a_7c15);
                    asm.jmp_label(&ih_hd);
                    asm.label(&ih_nz);
                    asm.mov_r64_r64(RAX, hash_reg);
                    asm.shr_r64_imm(RAX, 33);
                    asm.xor_r64_r64(hash_reg, RAX);
                    asm.mov_imm64(RDX, HASH_MUL); asm.imul_r64_r64(hash_reg, RDX);
                    asm.mov_r64_r64(RAX, hash_reg);
                    asm.shr_r64_imm(RAX, 33);
                    asm.xor_r64_r64(hash_reg, RAX);
                    asm.label(&ih_hd);
                    asm.mov_r64_mem(R8, treg, 96);
                    asm.test_r64_r64(R8, R8);
                    asm.jcc_label(CC_E, &raw);
                    asm.add_imm(R8, -1);
                    asm.and_r64_r64(hash_reg, R8);
                    asm.mov_r64_mem(RDI, treg, 88);
                    asm.label(&ih_probe);
                    asm.mov_r64_mem_idx(RAX, RDI, hash_reg, 0);
                    asm.cmp_r64_r64(RAX, R9);
                    asm.jcc_label(CC_E, &ih_found);
                    asm.cmp_imm(RAX, -1);
                    asm.jcc_label(CC_E, &raw);
                    asm.add_imm(hash_reg, 1);
                    asm.and_r64_r64(hash_reg, R8);
                    asm.jmp_label(&ih_probe);
                    asm.label(&ih_found);
                    emit_set_value_load(&mut asm, &cache.regs, c, fused_val, RDX, &format!("stv{}_7", pc));
                    if !set_val_known_num {
                        asm.movq_xmm_r64(XMM0, RDX);
                        asm.ucomisd(XMM0, XMM0);
                        let noflag = format!("st_hf{}", pc);
                        asm.jcc_label(CC_NP, &noflag);
                        asm.mov_r64_r64(RAX, RDX);
                        asm.shr_r64_imm(RAX, 48);
                        asm.cmp_imm(RAX, 0x7ff9);
                        asm.jcc_label(CC_E, &raw);
                        asm.mov_r64_mem(R8, treg, 0);
                        asm.mov_imm64(RAX, 0x8000_0000_0000_0000u64);
                        asm.or_r64_r64(R8, RAX);
                        asm.mov_mem_r64(treg, 0, R8);
                        asm.pad_bytes(14);
                        asm.label(&noflag);
                    }
                    asm.mov_r64_mem(RDI, treg, 112);
                    asm.mov_mem_idx_r64(RDI, hash_reg, 0, RDX);
                    asm.jmp_label(&done);
                } else {
                asm.label(&ihash);
                asm.movq_r64_xmm(R9, hash_key_xmm);
                asm.mov_r64_r64(R11, RDX);
                // Pinned counters and small integer constants are exact i64;
                // skip the bit-pattern range select for them.
                let exact_int_key = set_gpr_pin.is_some() || rk_const_exact_int(proto, b);
                if !exact_int_key {
                    asm.movq_r64_xmm(RAX, hash_key_xmm);
                    asm.add_r64_r64(RAX, RAX);
                    asm.mov_imm64(RCX, 0x8680_0000_0000_0000u64);
                    asm.cmp_r64_r64(RAX, RCX);
                    let ih_bits = format!("ihsb{}", pc);
                    let ih_done = format!("ihsd{}", pc);
                    asm.jcc_label(CC_AE, &ih_bits);
                    asm.jmp_label(&ih_done);
                    asm.label(&ih_bits);
                    asm.mov_r64_r64(R11, R9);
                    asm.label(&ih_done);
                }
                asm.test_r64_r64(R11, R11);
                asm.jcc_label(CC_NE, &ih_nz);
                asm.mov_imm64(R11, 0x9e37_79b9_7f4a_7c15);
                asm.jmp_label(&ih_hd);
                asm.label(&ih_nz);
                asm.mov_r64_r64(RAX, R11);
                asm.shr_r64_imm(RAX, 33);
                asm.xor_r64_r64(R11, RAX);
                asm.mov_imm64(RDX, HASH_MUL); asm.imul_r64_r64(R11, RDX);
                asm.mov_r64_r64(RAX, R11);
                asm.shr_r64_imm(RAX, 33);
                asm.xor_r64_r64(R11, RAX);
                asm.label(&ih_hd);
                asm.mov_r64_mem(R8, treg, 96);
                asm.test_r64_r64(R8, R8);
                asm.jcc_label(CC_E, &raw);
                asm.add_imm(R8, -1);
                asm.and_r64_r64(R11, R8);
                asm.mov_r64_mem(RDI, treg, 88);
                asm.label(&ih_probe);
                asm.mov_r64_mem_idx(RAX, RDI, R11, 0);
                asm.cmp_r64_r64(RAX, R9);
                asm.jcc_label(CC_E, &ih_found);
                asm.cmp_imm(RAX, -1);
                asm.jcc_label(CC_E, &raw);
                asm.add_imm(R11, 1);
                asm.and_r64_r64(R11, R8);
                asm.jmp_label(&ih_probe);
                asm.label(&ih_found);
                emit_set_value_load(&mut asm, &cache.regs, c, fused_val, RDX, &format!("stv{}_7", pc));
                if !set_val_known_num {
                    // NaN / tagged non-number value: set the table shape flags
                    // (fast path stays at just ucomisd+jp). NIL must delete the
                    // key via the raw helper instead of storing NIL in hash_vals.
                    asm.movq_xmm_r64(XMM0, RDX);
                    asm.ucomisd(XMM0, XMM0);
                    let noflag = format!("st_hf{}", pc);
                    asm.jcc_label(CC_NP, &noflag);
                    asm.mov_r64_r64(RCX, RDX);
                    asm.shr_r64_imm(RCX, 48);
                    asm.cmp_imm(RCX, 0x7ff9);
                    asm.jcc_label(CC_E, &raw);
                    asm.mov_r64_mem(R8, treg, 0);
                    asm.mov_imm64(RCX, 0x8000_0000_0000_0000u64);
                    asm.or_r64_r64(R8, RCX);
                    asm.mov_mem_r64(treg, 0, R8);
                    asm.pad_bytes(14);
                    asm.label(&noflag);
                }
                asm.mov_r64_mem(RDI, treg, 112);
                asm.mov_mem_idx_r64(RDI, R11, 0, RDX);
                for &(pr, pg) in &active_int_pins {
                    if pg == R11 {
                        if let Some(Some(psl)) = active_phi.get(pr).copied() {
                            asm.cvttsd2si(R11, CACHE_XMM[psl]);
                        }
                    }
                }
                asm.jmp_label(&done);
                }
                asm.label(&raw);
                emit_set_value_materialize(&mut asm, c, fused_val);
                asm.mov_r64_mem(RCX, treg, 48);
                asm.shr_r64_imm(RCX, 48);
                asm.cmp_imm(RCX, 0x7ff9);
                asm.jcc_label(CC_NE, &slow);
                for &(pr, pg) in &active_int_pins {
                    if pg == R11 {
                        if let Some(Some(psl)) = active_phi.get(pr).copied() {
                            asm.cvttsd2si(R11, CACHE_XMM[psl]);
                        }
                    }
                }
                if !stk_snap.is_empty() {
                    emit_cache_flush_snapshot(&mut asm, &stk_snap, &format!("stkfr{}", pc));
                }
                emit_helper_call_pin(&mut asm, jit_set_table_raw as usize, &[a as u64, b as u64, c as u64], pin_mask_of(pin_rsi, &active_int_pins));
                emit_inv_arr_reload(&mut asm, &inv_arr_reloads);
                if !stk_snap.is_empty() {
                    emit_cache_reload_snapshot(&mut asm, &stk_snap);
                }
                if r10_trusted {
                    asm.mov_r64_mem(R10, RBX, reg_disp(tr));
                    asm.and_r64_r64(R10, R15);
                } else {
                    asm.xor_r64_r64(R10, R10);
                }
                if pin_mask_of(pin_rsi, &active_int_pins) & 1 == 0 { asm.xor_r64_r64(RSI, RSI); }
                asm.jmp_label(&done);
                asm.label(&slow);
                emit_set_value_materialize(&mut asm, c, fused_val);
                if r10_trusted {
                    if !stk_snap.is_empty() {
                        emit_cache_flush_snapshot(&mut asm, &stk_snap, &format!("stkfsl{}", pc));
                    }
                    emit_deopt(&mut asm, pc);
                    has_deopt = true;
                } else {
                if !stk_snap.is_empty() {
                    emit_cache_flush_snapshot(&mut asm, &stk_snap, &format!("stkfsl{}", pc));
                }
                emit_helper_checked_pin(&mut asm, jit_set_table as usize, &[a as u64, b as u64, c as u64], "jit_err", pin_mask_of(pin_rsi, &active_int_pins));
                emit_inv_arr_reload(&mut asm, &inv_arr_reloads);
                if !stk_snap.is_empty() {
                    emit_cache_reload_snapshot(&mut asm, &stk_snap);
                }
                asm.xor_r64_r64(R10, R10);
                if pin_mask_of(pin_rsi, &active_int_pins) & 1 == 0 { asm.xor_r64_r64(RSI, RSI); }
                asm.jmp_label(&done);
                }
                if cond {
                    asm.label(&full_l);
                    load_reg(&mut asm, RAX, tr);
                    asm.mov_r64_r64(RDX, RAX);
                    asm.shr_r64_imm(RDX, 48);
                    asm.cmp_imm(RDX, 0x7ffc);
                    asm.jcc_label(CC_NE, &slow);
                    asm.mov_r64_r64(treg, RAX);
                    asm.and_r64_r64(treg, R15);
                    asm.mov_r64_mem(R8, treg, 48);
                    asm.mov_r64_r64(RCX, R8);
                    asm.shr_r64_imm(RCX, 48);
                    asm.cmp_imm(RCX, 0x7ff9);
                    asm.jcc_label(CC_NE, &slow);
                    asm.jmp_label(&field_l);
                }
                }
                if defer_cold {
                    deferred.push(Deferred::HoistSetCold {
                        pc, a, b, c, tr,
                        key_gpr: set_gpr_pin.unwrap_or(RDX),
                        hash_key_xmm,
                        pin_mask: pin_mask_of(pin_rsi, &active_int_pins),
                        arr_hoist: arr_hoist || for_arr_here,
                        set_val_known_num,
                        fused_val,
                        regs: cache.regs.clone(),
                        snap: stk_snap.clone(),
                        hoist: cache.inv_xmm.clone(),
                        arr_tables: if for_arr_here {
                            active_loop.map(|li| loop_infos[li].tbl_regs.iter().take(2).enumerate()
                                .map(|(i, &tr2)| (tr2, if i == 0 { R9 } else { R11 }, if i == 0 { RDI } else { R8 }))
                                .collect()).unwrap_or_default()
                        } else if arr_hoist {
                            vec![(tr, R9, RDI)]
                        } else { Vec::new() },
                    });
                    has_deopt = true;
                }
                // A SetTableRK may alias a hoisted invariant table; reload its
                // array pointer/length after every store. RCX/RDX are dead here
                // and this preserves for_arr/hoist_arr R8/R9/R11/RDI regs.
                if !inv_arr_reloads.is_empty() {
                    emit_inv_arr_reload_t(&mut asm, &inv_arr_reloads, RCX, RDX);
                }
                asm.label(&done);
                if treg == R10 { tc_r10 = Some(tr); tc_r10_pc = pc; }
                else { tc_rsi = Some(tr); tc_rsi_pc = pc; }
                if !set_val_known_num {
                    r10_valid = false; fast_tbl_valid = false;
                }
                cse_last = None; field_verified = None;
                rk_cse = None;
            }
            Op::Eq | Op::Lt | Op::Le => {
                if let Some((after_pc, target_pc, target_on_tru)) = branch_fusion_target(pc, code, &live_in, &fused_skip) {
                    if std::env::var_os("LUA514RS_FDBG").is_some() {
                        eprintln!("FUSE pc={} op={:?} after={} target={} on_tru={}", pc, op, after_pc, target_pc, target_on_tru);
                    }
                    fused_skip.push((pc, after_pc));
                    let slow = format!("cmp_slow{}", pc);
                    let nanl = format!("cmp_nan{}", pc);
                    let target_l = format!("pc{}", target_pc);
                    let after_l = format!("pc{}", after_pc);
                    let loop_phi_cmp = active_loop.map(|li| !loop_infos[li].phis.is_empty()).unwrap_or(false);
                    let mut cmp_snap = if loop_phi_cmp && cache_enabled { cache_snapshot(&cache) } else { Vec::new() };
                    for e in cmp_snap.iter_mut() { e.1 = true; }
                    let exit_l = format!("cmp_exit{}", pc);
                    let no_exit_flush = loop_phi_cmp
                        && active_loop.map(|li| {
                            let li = &loop_infos[li];
                            target_pc == li.backedge + 1 && phi_exit_targets.contains(&target_pc)
                        }).unwrap_or(false);
                    let route_l = if loop_phi_cmp && !no_exit_flush { exit_l.clone() } else { target_l.clone() };
                    let pin_gb = if b & 0x100 == 0 { active_int_pins.iter().find(|&&(r, _)| r == (b & 0xff) as usize).map(|&(_, g)| g) } else { None };
                    let pin_gc = if c & 0x100 == 0 { active_int_pins.iter().find(|&&(r, _)| r == (c & 0xff) as usize).map(|&(_, g)| g) } else { None };
                    let cmp_pin_mask = pin_mask_of(pin_rsi, &active_int_pins);
                    if let (Some(gb), Some(gc)) = (pin_gb, pin_gc) {
                        asm.cmp_r64_r64(gb, gc);
                        let cc = match (op, target_on_tru) {
                            (Op::Eq, true) => CC_E,
                            (Op::Eq, false) => CC_NE,
                            (Op::Lt, true) => CC_L,
                            (Op::Lt, false) => CC_GE,
                            (_, true) => CC_LE,
                            _ => CC_G,
                        };
                        asm.jcc_label(cc, &route_l);
                        // Fast path falls through to after_l (next emitted pc).
                    } else {
                    // Pick XMM operands directly when available; use typed
                    // numeric stack/const memory operands to skip tag guards
                    // and avoid clobbering XMM0/XMM1 scratch copies.
                    let b_xmm: Option<u8> = if cache_enabled && b & 0x100 == 0 {
                        let br = b & 0xff;
                        cache.regs.get(br).copied().flatten().map(|e| CACHE_XMM[e.slot])
                            .or_else(|| cache.inv_reg(br))
                    } else if cache_enabled && b & 0x100 != 0 {
                        cache.inv_reg(INV_CONST_FLAG | (b & 0xff))
                    } else { None };
                    let c_xmm: Option<u8> = if cache_enabled && c & 0x100 == 0 {
                        let cr = c & 0xff;
                        cache.regs.get(cr).copied().flatten().map(|e| CACHE_XMM[e.slot])
                            .or_else(|| cache.inv_reg(cr))
                    } else if cache_enabled && c & 0x100 != 0 {
                        cache.inv_reg(INV_CONST_FLAG | (c & 0xff))
                    } else { None };
                    enum CmpRhs { Xmm(u8), Mem(u8, i32), Guarded }
                    let mk_rhs = |field: usize, xmm: Option<u8>| -> CmpRhs {
                        if let Some(x) = xmm { return CmpRhs::Xmm(x); }
                        if field & 0x100 != 0 {
                            if proto_const_num(proto, field) {
                                CmpRhs::Mem(R12, reg_disp(field & 0xff))
                            } else { CmpRhs::Guarded }
                        } else if cache_enabled && ty_is_num(operand_ty(proto, tys, field)) {
                            CmpRhs::Mem(RBX, reg_disp(field & 0xff))
                        } else { CmpRhs::Guarded }
                    };
                    let mut clob0 = false;
                    let mut clob1 = false;
                    let swapped = !matches!(op, Op::Eq) && c_xmm.is_some();
                    if swapped {
                        let cx = c_xmm.unwrap();
                        let b_rhs = mk_rhs(b, b_xmm);
                        match b_rhs {
                            CmpRhs::Xmm(x) => asm.ucomisd(cx, x),
                            CmpRhs::Mem(base, disp) => asm.ucomisd_mem(cx, base, disp),
                            CmpRhs::Guarded => {
                                load_rk_maybe_guard(&mut asm, proto, b, RAX, &slow);
                                asm.movq_xmm_r64(XMM0, RAX);
                                clob0 = true;
                                asm.ucomisd(cx, XMM0);
                            }
                        }
                        if clob0 {
                            if let Some(inv_r) = cache.inv_reg_for_xmm(XMM0) {
                                reload_inv_one(&mut asm, inv_r, XMM0);
                            }
                        }
                        // Swapped compare folds the unordered/NaN case into the
                        // same jcc as the ordered false/true outcome.
                        match (op, target_on_tru) {
                            (Op::Lt, false) => asm.jcc_label(CC_BE, &route_l),
                            (Op::Le, false) => asm.jcc_label(CC_B, &route_l),
                            (Op::Lt, true) => asm.jcc_label(CC_A, &route_l),
                            _ => asm.jcc_label(CC_AE, &route_l),
                        }
                    } else {
                    let lhs_xmm = if let Some(x) = b_xmm {
                        x
                    } else if b & 0x100 != 0 {
                        if proto_const_num(proto, b) {
                            asm.movsd_xmm_mem(XMM0, R12, reg_disp(b & 0xff));
                            clob0 = true;
                            XMM0
                        } else {
                            load_rk_maybe_guard(&mut asm, proto, b, RAX, &slow);
                            asm.movq_xmm_r64(XMM0, RAX);
                            clob0 = true;
                            XMM0
                        }
                    } else if ty_is_num(operand_ty(proto, tys, b)) {
                        asm.movsd_xmm_mem(XMM0, RBX, reg_disp(b & 0xff));
                        clob0 = true;
                        XMM0
                    } else {
                        load_rk_maybe_guard(&mut asm, proto, b, RAX, &slow);
                        asm.movq_xmm_r64(XMM0, RAX);
                        clob0 = true;
                        XMM0
                    };
                    let c_rhs = mk_rhs(c, c_xmm);
                    match c_rhs {
                        CmpRhs::Xmm(x) => asm.ucomisd(lhs_xmm, x),
                        CmpRhs::Mem(base, disp) => asm.ucomisd_mem(lhs_xmm, base, disp),
                        CmpRhs::Guarded => {
                            load_rk_maybe_guard(&mut asm, proto, c, RDX, &slow);
                            asm.movq_xmm_r64(XMM1, RDX);
                            clob1 = true;
                            asm.ucomisd(lhs_xmm, XMM1);
                        }
                    }
                    if clob0 {
                        if let Some(inv_r) = cache.inv_reg_for_xmm(XMM0) {
                            reload_inv_one(&mut asm, inv_r, XMM0);
                        }
                    }
                    if clob1 {
                        if let Some(inv_r) = cache.inv_reg_for_xmm(XMM1) {
                            reload_inv_one(&mut asm, inv_r, XMM1);
                        }
                    }
                    asm.jcc_label(CC_JP, &nanl);
                    if target_on_tru {
                        match op {
                            Op::Eq => asm.jcc_label(CC_E, &route_l),
                            Op::Lt => asm.jcc_label(CC_B, &route_l),
                            _ => asm.jcc_label(CC_BE, &route_l),
                        }
                    } else {
                        match op {
                            Op::Eq => asm.jcc_label(CC_NE, &route_l),
                            Op::Lt => asm.jcc_label(CC_AE, &route_l),
                            _ => asm.jcc_label(CC_A, &route_l),
                        }
                    }
                    }
                    // Fast path falls through to after_l (next emitted pc).
                    }
                    if loop_phi_cmp { has_deopt = true; }
                    deferred.push(Deferred::CmpCold {
                        pc, op: op as usize, target_on_tru, target_l: target_l.clone(),
                        after_l: after_l.clone(), slow: slow.clone(), nanl: nanl.clone(),
                        exit_l: exit_l.clone(), route_l: route_l.clone(), b, c,
                        pin_mask: cmp_pin_mask, cmp_snap, loop_phi_cmp, no_exit_flush,
                    });
                    skip_until = after_pc;
                    pc += 1;
                    continue;
                }
                let slow = format!("cmp_slow{}", pc);
                let nanl = format!("cmp_nan{}", pc);
                let after = format!("cmp_after{}", pc);
                let expect = a != 0;
                load_rk_maybe_guard(&mut asm, proto, b, RAX, &slow);
                load_rk_maybe_guard(&mut asm, proto, c, RDX, &slow);
                asm.movq_xmm_r64(XMM0, RAX);
                asm.movq_xmm_r64(XMM1, RDX);
                asm.ucomisd(XMM0, XMM1);
                asm.jcc_label(CC_JP, &nanl);
                if expect {
                    // skip next when condition false
                    match op {
                        Op::Eq => asm.jcc_label(CC_NE, &format!("pc{}", pc + 2)),
                        Op::Lt => asm.jcc_label(CC_AE, &format!("pc{}", pc + 2)),
                        _ => asm.jcc_label(CC_A, &format!("pc{}", pc + 2)),
                    }
                    asm.jmp_label(&format!("pc{}", pc + 1));
                } else {
                    // skip next when condition true (unordered -> false, no skip)
                    match op {
                        Op::Eq => asm.jcc_label(CC_E, &format!("pc{}", pc + 2)),
                        Op::Lt => asm.jcc_label(CC_B, &format!("pc{}", pc + 2)),
                        _ => asm.jcc_label(CC_BE, &format!("pc{}", pc + 2)),
                    }
                    asm.jmp_label(&format!("pc{}", pc + 1));
                }
                asm.label(&nanl);
                if expect {
                    asm.jmp_label(&format!("pc{}", pc + 2));
                } else {
                    asm.jmp_label(&format!("pc{}", pc + 1));
                }
                asm.label(&slow);
                emit_helper_checked_pin(&mut asm, jit_cmp_slow as usize, &[op as u64, (if expect {1} else {0}), b as u64, c as u64], "jit_err", pin_mask_of(pin_rsi, &active_int_pins));
                asm.xor_r64_r64(R10, R10);
                if pin_mask_of(pin_rsi, &active_int_pins) & 1 == 0 { asm.xor_r64_r64(RSI, RSI); }
                asm.test_r64_r64(RAX, RAX);
                asm.jcc_label(CC_NE, &format!("pc{}", pc + 2));
                asm.jmp_label(&format!("pc{}", pc + 1));
                asm.label(&after);
            }
            Op::Test => {
                // skip next when as_bool(reg[a]) != (c != 0)
                if incoming_rax != Some(a) {
                    load_reg(&mut asm, RAX, a);
                }
                let next_jmp_t: Option<usize> = if pc + 1 < code.len()
                    && opcode::opcode(code[pc + 1]) == Op::Jmp
                {
                    let t = (pc as i32 + 2 + opcode::sbx(code[pc + 1])).max(0) as usize;
                    Some(t.min(code.len()))
                } else { None };
                let (false_pc, true_pc) = if c != 0 {
                    (pc + 2, next_jmp_t.unwrap_or(pc + 1))
                } else {
                    (next_jmp_t.unwrap_or(pc + 1), pc + 2)
                };
                let false_l = format!("pc{}", false_pc.min(code.len()));
                let true_l = format!("pc{}", true_pc.min(code.len()));
                if incoming_rax != Some(a)
                    && (cache.regs.get(a).map(|x| x.is_some()).unwrap_or(false)
                        || cache.pending.get(a).map(|x| x.is_some()).unwrap_or(false)
                        || cache.pending_arr.get(a).map(|x| x.is_some()).unwrap_or(false))
                {
                    // Cached values are always numbers -> truthy.
                    asm.jmp_label(&true_l);
                } else {
                    asm.mov_r64_r64(RCX, RAX);
                    asm.shr_r64_imm(RCX, 48);
                    asm.cmp_imm(RCX, 0x7ffa);
                    asm.jcc_label(CC_E, &false_l);
                    asm.cmp_imm(RCX, 0x7ff9);
                    asm.jcc_label(CC_E, &false_l);
                    asm.jmp_label(&true_l);
                }
            }
            Op::Jmp => {
                let target = (pc as i32 + 1 + opcode::sbx(ins)).max(0) as usize;
                if let Some(li) = active_loop {
                    if loop_infos[li].backedge == pc && loop_infos[li].header == target {
                        if let Some((bytes, fxs, body_start, _)) = rot_clones.get(&target) {
                            let new_start = asm.buf.len();
                            asm.buf.extend_from_slice(bytes);
                            let n = fxs.len();
                            for (i, (lbl, rel)) in fxs.iter().enumerate() {
                                if i + 1 == n {
                                    let cc = asm.buf[new_start + rel - 1] & 0x0f;
                                    asm.buf[new_start + rel - 1] = 0x80 | (cc ^ 1);
                                    asm.fixups.push((format!("pc{}", body_start), new_start + rel));
                                } else {
                                    asm.fixups.push((lbl.clone(), new_start + rel));
                                }
                            }
                        } else {
                            if loop_infos[li].phis.is_empty() && cache_enabled && cache.has_any() {
                                flush_cache_all(&mut asm, &mut cache);
                            }
                            asm.jmp_label(&format!("pc{}_body", target));
                        }
                    } else {
                        asm.jmp_label(&format!("pc{}", target.min(code.len())));
                    }
                } else {
                    asm.jmp_label(&format!("pc{}", target.min(code.len())));
                }
            }
            Op::ForPrep => {
                let slow = format!("fp_slow{}", pc);
                let le = format!("fp_le{}", pc);
                let skip = format!("pc{}", (pc + b).min(code.len()));
                let cont = format!("pc{}", (pc + 1).min(code.len()));
                let step_pos = preheader_const_num(proto, (a + 2) as usize, pc)
                    .map(|v| v > 0.0).unwrap_or(false);
                let tv = types.get(pc);
                let init_num = tv.and_then(|t| t.get(a as usize)).copied().map(ty_is_num).unwrap_or(false);
                let lim_num = tv.and_then(|t| t.get((a + 1) as usize)).copied().map(ty_is_num).unwrap_or(false);
                let step_num = tv.and_then(|t| t.get((a + 2) as usize)).copied().map(ty_is_num).unwrap_or(false);
                load_reg(&mut asm, RAX, a);
                asm.movq_xmm_r64(XMM0, RAX);
                if !init_num {
                    asm.ucomisd(XMM0, XMM0);
                    asm.jcc_label(CC_JP, &slow);
                }
                if lim_num {
                    asm.movsd_xmm_mem(XMM1, RBX, reg_disp(a + 1));
                } else {
                    load_reg(&mut asm, RDX, a + 1);
                    asm.movq_xmm_r64(XMM1, RDX);
                    asm.ucomisd(XMM1, XMM1);
                    asm.jcc_label(CC_JP, &slow);
                }
                if !step_pos {
                    if step_num {
                        asm.movsd_xmm_mem(XMM2, RBX, reg_disp(a + 2));
                    } else {
                        load_reg(&mut asm, RSI, a + 2);
                        asm.movq_xmm_r64(XMM2, RSI);
                        asm.ucomisd(XMM2, XMM2);
                        asm.jcc_label(CC_JP, &slow);
                    }
                }
                // store init into index/var
                store_reg(&mut asm, a + 3, RAX);
                store_reg(&mut asm, a + 4, RAX);
                if step_pos {
                    // Known positive constant step: only compare init <= limit.
                    asm.ucomisd(XMM0, XMM1);
                    asm.jcc_label(CC_A, &skip);
                    asm.jmp_label(&cont);
                } else {
                    // zero for comparison
                    asm.xor_r64_r64(RCX, RCX);
                    asm.movq_xmm_r64(XMM3, RCX);
                    asm.ucomisd(XMM2, XMM3); // step ? 0
                    asm.jcc_label(CC_BE, &le);
                    asm.ucomisd(XMM0, XMM1); // init ? limit
                    asm.jcc_label(CC_A, &skip);
                    asm.jmp_label(&cont);
                    asm.label(&le);
                    asm.ucomisd(XMM0, XMM1);
                    asm.jcc_label(CC_B, &skip);
                    asm.jmp_label(&cont);
                }
                asm.label(&slow);
                emit_helper_checked_pin(&mut asm, jit_forprep_slow as usize, &[a as u64], "jit_err", pin_mask_of(pin_rsi, &active_int_pins));
                emit_inv_arr_reload(&mut asm, &inv_arr_reloads);
                asm.test_r64_r64(RAX, RAX);
                asm.jcc_label(CC_NE, &skip);
                asm.jmp_label(&cont);
            }
            Op::ForLoop => {
                if let Some(nf) = nested_for_int {
                    if pc == nf.backedge - 1 {
                        asm.add_imm(R11, 1);
                        asm.cmp_r64_r64(R11, RDI);
                        asm.jcc_label(CC_LE, &format!("pc{}_body", nf.header));
                        asm.pxor(4u8, 4u8);
                        asm.cvtsi2sd(4u8, R11);
                        asm.movsd_mem_xmm(RBX, reg_disp(nf.for_base + 3), 4u8);
                        asm.movsd_mem_xmm(RBX, reg_disp(nf.for_base + 4), 4u8);
                        asm.jmp_label(&format!("pc{}", (pc + 2).min(code.len())));
                        pc += 1;
                        continue;
                    }
                }
                // ForPrep guarantees hidden slots a+1/a+2/a+3 hold raw doubles.
                // Ordered comparisons (CF=0 for JAE) automatically take the
                // exit branch when idx+step overflows to NaN.
                let neg = format!("fl_neg{}", pc);
                let cont = format!("pc{}", (pc + 1).min(code.len()));
                let stop = format!("pc{}", (pc + 2).min(code.len()));
                if cache_enabled {
                    if a + 3 < cache.regs.len() { cache.regs[a + 3] = None; }
                    if a + 4 < cache.regs.len() { cache.regs[a + 4] = None; }
                }
                let mut loop_exit_snap = if active_loop.is_some() { cache_snapshot(&cache) } else { Vec::new() };
                let stopflush = format!("fl_exit{}", pc);
                let cached_for = active_loop.is_some()
                    && cache_enabled
                    && active_phi.get(a + 3).and_then(|x| *x).is_some()
                    && active_phi.get(a + 4).and_then(|x| *x).is_some()
                    && cache.regs.get(a + 1).copied().flatten().is_some()
                    && cache.regs.get(a + 2).copied().flatten().is_some();
                if cached_for {
                    let isl = active_phi[a + 3].unwrap();
                    let vsl = active_phi[a + 4].unwrap();
                    let step_slot = cache.regs[a + 2].unwrap().slot;
                    let lim_slot = cache.regs[a + 1].unwrap().slot;
                    // Updated idx/var must be written with canonicalization on exit.
                    for e in loop_exit_snap.iter_mut() {
                        if e.2.iter().any(|&r| r == a + 3 || r == a + 4) { e.1 = true; }
                    }
                    let xstep = CACHE_XMM[step_slot];
                    let xlim = CACHE_XMM[lim_slot];
                    let xidx = CACHE_XMM[isl];
                    let int_var_loop = active_loop.map(|li| loop_infos[li].int_for_var_step).unwrap_or(false);
                    let inv_pin_loop = active_loop.map(|li| loop_infos[li].inv_pin.is_some()).unwrap_or(false) && pin_rsi;
                    let int_pure_loop = active_loop.map(|li| loop_infos[li].int_pure).unwrap_or(false) && pin_rsi;
                    if int_var_loop {
                        asm.add_r64_r64(RSI, RDX);
                        asm.cmp_r64_r64(RSI, R8);
                        asm.jcc_label(CC_LE, &{
                            if let Some(li) = active_loop {
                                if loop_infos[li].backedge == pc + 1 {
                                    format!("pc{}_body", loop_infos[li].header)
                                } else {
                                    cont.clone()
                                }
                            } else { cont.clone() }
                        });
                        asm.pxor(xidx, xidx);
                        asm.cvtsi2sd(xidx, RSI);
                        if vsl != isl { asm.movsd_xmm_xmm(CACHE_XMM[vsl], xidx); }
                    } else if inv_pin_loop || int_pure_loop {
                        asm.add_imm(RSI, 1);
                        asm.pxor(xidx, xidx);
                        asm.cvtsi2sd(xidx, RSI);
                    } else {
                        asm.addsd(xidx, xstep);
                        if pin_rsi { asm.add_imm(RSI, 1); }
                    }
                    if !int_var_loop && vsl != isl {
                        asm.movsd_xmm_xmm(CACHE_XMM[vsl], xidx);
                    }
                    if a + 3 < cache.regs.len() {
                        cache.regs[a + 3] = Some(CacheEntry { slot: isl, dirty: true });
                    }
                    if a + 4 < cache.regs.len() {
                        cache.regs[a + 4] = Some(CacheEntry { slot: vsl, dirty: true });
                    }
                    let cont_lbl = if let Some(li) = active_loop {
                        if loop_infos[li].backedge == pc + 1 {
                            format!("pc{}_body", loop_infos[li].header)
                        } else {
                            cont.clone()
                        }
                    } else { cont.clone() };
                    let pos_step = active_loop.map(|li| loop_infos[li].pos_step).unwrap_or(false);
                    let inv_pin_lim = active_loop.map(|li| loop_infos[li].inv_pin.is_some()).unwrap_or(false) && pin_rsi;
                    if int_var_loop {
                        // Already updated/compared RSI/RDX/R8 above.
                    } else if pos_step {
                        if inv_pin_lim {
                            // Header proved limit == len and step == +1; RSI and RDI
                            // track the exact integers, so compare on the integer ports.
                            asm.cmp_r64_r64(RSI, RDI);
                            asm.jcc_label(CC_BE, &cont_lbl);
                        } else {
                            asm.ucomisd(xlim, xidx);
                            asm.jcc_label(CC_AE, &cont_lbl);
                        }
                        asm.jmp_label(&stopflush);
                    } else {
                        asm.pxor(XMM3, XMM3);
                        asm.ucomisd(xstep, XMM3);
                        asm.jcc_label(CC_B, &neg);
                        asm.ucomisd(xlim, xidx);
                        asm.jcc_label(CC_AE, &cont_lbl);
                        asm.jmp_label(&stopflush);
                        asm.label(&neg);
                        asm.ucomisd(xidx, xlim);
                        asm.jcc_label(CC_AE, &cont_lbl);
                        asm.jmp_label(&stopflush);
                    }
                } else {
                    let mut step_pos = preheader_const_num(proto, (a + 2) as usize, pc)
                        .map(|v| v > 0.0).unwrap_or(false);
                    if !step_pos {
                        let end_pc = (pc + 2).min(code.len());
                        for q in (0..pc).rev() {
                            if opcode::opcode(code[q]) == Op::ForPrep
                                && opcode::a(code[q]) as usize == a
                                && (q + opcode::b(code[q])).min(code.len()) == end_pc
                            {
                                step_pos = preheader_const_num(proto, (a + 2) as usize, q)
                                    .map(|v| v > 0.0).unwrap_or(false);
                                break;
                            }
                        }
                    }
                    asm.movsd_xmm_mem(XMM0, RBX, reg_disp(a + 3));
                    asm.movsd_xmm_mem(XMM1, RBX, reg_disp(a + 2));
                    asm.movsd_xmm_mem(XMM2, RBX, reg_disp(a + 1));
                    asm.addsd(XMM0, XMM1);
                    asm.movsd_mem_xmm(RBX, reg_disp(a + 3), XMM0);
                    asm.movsd_mem_xmm(RBX, reg_disp(a + 4), XMM0);
                    if step_pos {
                        asm.ucomisd(XMM2, XMM0); // limit >= idx (ordered)
                        asm.jcc_label(CC_AE, &cont);
                        if active_loop.is_some() { asm.jmp_label(&stopflush); } else { asm.jmp_label(&stop); }
                    } else {
                        asm.pxor(XMM3, XMM3);
                        asm.ucomisd(XMM1, XMM3);
                        asm.jcc_label(CC_B, &neg);
                        asm.ucomisd(XMM2, XMM0); // limit >= idx (ordered)
                        asm.jcc_label(CC_AE, &cont);
                        if active_loop.is_some() { asm.jmp_label(&stopflush); } else { asm.jmp_label(&stop); }
                        asm.label(&neg);
                        asm.ucomisd(XMM0, XMM2); // idx >= limit (ordered)
                        asm.jcc_label(CC_AE, &cont);
                        if active_loop.is_some() { asm.jmp_label(&stopflush); } else { asm.jmp_label(&stop); }
                    }
                }
                if active_loop.is_some() {
                    asm.label(&stopflush);
                    emit_cache_flush_snapshot(&mut asm, &loop_exit_snap, &format!("flx{}", pc));
                    asm.jmp_label(&stop);
                }
            }
            Op::Call => {
                let call_r10_valid = r10_valid;
                let call_fast_valid = fast_tbl_valid;
                r10_valid = false; fast_tbl_valid = false;
                if b == 0 || c == 0 {
                    emit_deopt(&mut asm, pc);
                    has_deopt = true;
                } else {
                    let site = call_site_ctr;
                    call_site_ctr += 1;
                    let off = (site * 64) as i32;
                    let mut store_target = a;
                    let mut fuse = false;
                    if c == 2 && pc + 1 < code.len() && !branch_targets.contains(&(pc + 1)) {
                        let ni = code[pc + 1];
                        if opcode::opcode(ni) == Op::Move && (opcode::b(ni) & 0xff) == a {
                            let dst = opcode::a(ni);
                            let after = live_in.get((pc + 2).min(code.len()));
                            let a_dead = after.map(|lv| !live_has(lv, a)).unwrap_or(false);
                            if a_dead {
                                store_target = dst;
                                fuse = true;
                            }
                        }
                    }
                    if fuse { skip_until = pc + 2; }
                    let recheck = format!("call_re{}", pc);
                    let miss = format!("call_ms{}", pc);
                    let slow = format!("call_slow{}", pc);
                    let done = format!("call_done{}", pc);
                    let eok = format!("call_eok{}", pc);
                    let envok = format!("call_envok{}", pc);
                    let gen = format!("call_gen{}", pc);
                    let call_pred = call_kinds.get(pc).copied().flatten();
                    let inl_leaf = match call_pred {
                        Some(CallKind::Leaf(lp, fv)) => Some((lp, fv)),
                        _ => if c == 2 && b >= 2 && a < reg_leaf.len() {
                            reg_leaf[a]
                        } else { None },
                    };
                    if a < reg_leaf.len() { reg_leaf[a] = None; }
                    if let Some((lp, exp_fval)) = inl_leaf {
                        let leaf = unsafe { &*lp };
                        if b == leaf.param_count + 1 {
                            let dec = cache_enabled && cache.has_any();
                            let fb = format!("call_inlfb{}", pc);
                            let inl_snap = if dec { cache_snapshot(&cache) } else { Vec::new() };
                            let guard_id = exp_fval != 0 && !loop_infos.iter().any(|li| li.hoisted.iter().any(|hi| hi.call_pc == pc));
                            let pre_consts: Option<Vec<(u64, u8)>> = active_loop.and_then(|li| {
                                let info = &loop_infos[li];
                                if info.leaf_call_pc == Some(pc) && !info.leaf_pre_consts.is_empty() {
                                    let scratch = [XMM0, XMM1, XMM2, XMM3];
                                    let base = info.inv_regs.len();
                                    if base + info.leaf_pre_consts.len() <= scratch.len() {
                                        let mut v = Vec::new();
                                        for (i, &bits) in info.leaf_pre_consts.iter().enumerate() {
                                            v.push((bits, scratch[base + i]));
                                        }
                                        return Some(v);
                                    }
                                }
                                None
                            });
                            let arg_alias = call_arg_srcs.get(&pc).map(|v| v.as_slice());
                            let got = if !cache_enabled {
                                let dummy = XmmCache::new(proto.max_stack.max(1));
                                emit_inline_numeric_leaf(&mut asm, leaf, a, store_target, &fb, exp_fval, &dummy, false, guard_id, None, arg_alias)
                            } else {
                                emit_inline_numeric_leaf(&mut asm, leaf, a, store_target, &fb, exp_fval, &cache, true, guard_id, pre_consts.as_deref(), arg_alias)
                            };
                            if let Some(rslot) = got {
                                // Inline fast path succeeded; update caller cache state.
                                // The inline leaf uses XMM0..3 as scratch/const regs,
                                // which may hold hoisted loop-invariant values.
                                if pre_consts.is_none() {
                                    for &(ir, ix) in &cache.inv_xmm {
                                        reload_inv_one(&mut asm, ir, ix);
                                    }
                                }
                                let _next = if fuse { pc + 2 } else { pc + 1 };
                                deferred.push(Deferred::DeoptFlush { label: fb, flush: inl_snap, pc, copies: call_fn_src.get(&pc).map(|&s| vec![(a, s)]).unwrap_or_default() });
                                has_deopt = true;
                                if cache_enabled {
                                    if a < cache.regs.len() { cache.regs[a] = None; }
                                    if store_target < cache.regs.len() {
                                        cache.regs[store_target] = Some(CacheEntry { slot: rslot, dirty: true });
                                    }
                                }
                                if fuse { skip_until = pc + 2; }
                                pc += 1;
                                continue;
                            } else if matches!(call_pred, Some(CallKind::Leaf(_, _))) {
                                // Static type assumes a numeric result; exit JIT on any failure.
                                if cache_enabled && cache.has_any() { flush_cache_all(&mut asm, &mut cache); }
                                if let Some(&s) = call_fn_src.get(&pc) {
                                    load_reg(&mut asm, RAX, s);
                                    store_reg(&mut asm, a, RAX);
                                }
                                emit_deopt(&mut asm, pc);
                                has_deopt = true;
                                if fuse { skip_until = pc + 2; }
                                pc += 1;
                                continue;
                            }
                        }
                    }
                    if let Some(CallKind::Sqrt(exp_fval)) = call_pred {
                        if c == 2 && b == 2 {
                            let fb = format!("call_sqrtfb{}", pc);
                            let next = if fuse { pc + 2 } else { pc + 1 };
                            if cache_enabled {
                                if let Some(slot) = cache.alloc_slot() {
                                    let dx = CACHE_XMM[slot];
                                    let sq_snap = cache_snapshot(&cache);
                                    let hoisted_call = loop_infos.iter().any(|li| li.hoisted.iter().any(|hi| hi.call_pc == pc));
                                    if !hoisted_call {
                                        load_reg(&mut asm, RAX, a);
                                        asm.mov_imm64(RDX, exp_fval);
                                        asm.cmp_r64_r64(RAX, RDX);
                                        asm.jcc_label(CC_NE, &fb);
                                    }
                                    let ar = a + 1;
                                    let mut clobbers_r8 = false;
                                    let mut sqrt_src = dx;
                                    if let Some(Some(e)) = cache.regs.get(ar).copied() {
                                        sqrt_src = CACHE_XMM[e.slot];
                                    } else if tys.get(ar).copied().map(ty_is_num).unwrap_or(false) {
                                        asm.movsd_xmm_mem(dx, RBX, reg_disp(ar));
                                    } else {
                                        load_reg(&mut asm, RAX, ar);
                                        emit_untagged_guard(&mut asm, RAX, &fb);
                                        asm.movq_xmm_r64(dx, RAX);
                                        clobbers_r8 = true;
                                    }
                                    if clobbers_r8 {
                                        close_active_group(&mut active_group, &mut deferred);
                                    }
                                    asm.sqrtsd(dx, sqrt_src);
                                    if a < cache.regs.len() { cache.regs[a] = None; }
                                    if store_target < cache.regs.len() {
                                        cache.regs[store_target] = Some(CacheEntry { slot, dirty: true });
                                    }
                                    let _ = next;
                                    deferred.push(Deferred::DeoptFlush { label: fb, flush: sq_snap, pc, copies: Vec::new() });
                                    has_deopt = true;
                                    if fuse { skip_until = pc + 2; }
                                    r10_valid = call_r10_valid; fast_tbl_valid = call_fast_valid;
                                    pc += 1;
                                    continue;
                                } else {
                                    if cache.has_any() { flush_cache_all(&mut asm, &mut cache); }
                                    emit_deopt(&mut asm, pc);
                                    has_deopt = true;
                                    if fuse { skip_until = pc + 2; }
                                    pc += 1;
                                    continue;
                                }
                            } else {
                                load_reg(&mut asm, RAX, a);
                                asm.mov_imm64(RDX, exp_fval);
                                asm.cmp_r64_r64(RAX, RDX);
                                asm.jcc_label(CC_NE, &fb);
                                let ar = a + 1;
                                load_reg(&mut asm, RAX, ar);
                                emit_untagged_guard(&mut asm, RAX, &fb);
                                asm.movq_xmm_r64(XMM0, RAX);
                                asm.sqrtsd(XMM0, XMM0);
                                asm.movq_r64_xmm(RAX, XMM0);
                                store_reg(&mut asm, store_target, RAX);
                                asm.jmp_label(&format!("pc{}", next.min(code.len())));
                                asm.label(&fb);
                                emit_deopt(&mut asm, pc);
                                has_deopt = true;
                                if fuse { skip_until = pc + 2; }
                                r10_valid = call_r10_valid; fast_tbl_valid = call_fast_valid;
                                pc += 1;
                                continue;
                            }
                        }
                    }
                    if cache_enabled && cache.has_any() {
                        flush_cache_all(&mut asm, &mut cache);
                    }
                    asm.label(&gen);
                    asm.label(&recheck);
                    load_reg(&mut asm, RAX, a);
                    asm.mov_r64_mem(R10, R13, 112);
                    asm.cmp_r64_mem(RAX, R10, off);
                    asm.jcc_label(CC_NE, &miss);
                    asm.mov_r64_r64(R9, RAX);
                    asm.and_r64_r64(R9, R15);
                    asm.movzx_r64_mem8(R8, R9, 12); // GcHeader.kind offset
                    if b == 2 && c == 2 {
                        let lhit = format!("call_lhit{}", pc);
                        let csnan = format!("call_csnan{}", pc);
                        asm.cmp_imm(R8, 2);
                        asm.jcc_label(CC_E, &lhit);
                        asm.cmp_imm(R8, 3);
                        asm.jcc_label(CC_NE, &miss);
                        asm.mov_r64_mem(RAX, R9, 16);
                        asm.mov_r64_mem(RDX, R10, off + 40);
                        asm.test_r64_r64(RDX, RDX);
                        asm.jcc_label(CC_E, &slow);
                        asm.cmp_r64_r64(RAX, RDX);
                        asm.jcc_label(CC_NE, &miss);
                        load_reg(&mut asm, RAX, a + 1);
                        asm.mov_r64_r64(R8, RAX);
                        asm.and_r64_r64(R8, R14);
                        asm.cmp_r64_r64(R8, R14);
                        asm.jcc_label(CC_E, &slow);
                        asm.movq_xmm_r64(XMM0, RAX);
                        asm.sqrtsd(XMM0, XMM0);
                        asm.movq_r64_xmm(RAX, XMM0);
                        store_reg(&mut asm, store_target, RAX);
                        if fuse { skip_until = pc + 2; }
                        asm.jmp_label(&done);
                        asm.label(&lhit);
                    } else {
                        asm.cmp_imm(R8, 2);
                        asm.jcc_label(CC_NE, &miss);
                    }
                    asm.mov_r64_mem(R11, R9, 16);
                    asm.mov_r64_mem(RCX, R11, 232);
                    asm.cmp_r64_mem(RCX, R10, off + 16);
                    asm.jcc_label(CC_NE, &miss);
                    let fast_env = format!("call_fenv{}", pc);
                    let setup = format!("call_setup{}", pc);
                    if c == 2 {
                        let nfail = format!("call_nfail{}", pc);
                        let args_num = (1..b).all(|k| tys.get(a + k).copied().map(ty_is_num).unwrap_or(false));
                        let _nfield = if args_num { 256 } else { 248 };
                        asm.mov_r64_mem(RAX, R10, off + 24);
                        asm.test_r64_r64(RAX, RAX);
                        asm.jcc_label(CC_E, &fast_env);
                        asm.mov_r64_r64(RSI, RBX);
                        asm.add_imm(RSI, ((a + 1) * 8) as i32);
                        asm.mov_r64_mem(R12, R10, off + 32);
                        asm.call_r64(RAX);
                        asm.mov_r64_mem(R12, R13, 80);
                        asm.test_r64_r64(RAX, RAX);
                        asm.jcc_label(CC_E, &nfail);
                        asm.movsd_mem_xmm(RBX, reg_disp(store_target), XMM0);
                        if fuse { skip_until = pc + 2; }
                        asm.jmp_label(&done);
                        asm.label(&nfail);
                        load_reg(&mut asm, RAX, a);
                        asm.mov_r64_r64(R9, RAX);
                        asm.and_r64_r64(R9, R15);
                        asm.mov_r64_mem(R11, R9, 16);
                        asm.mov_r64_mem(R10, R13, 112);
                    }
                    asm.label(&fast_env);
                    asm.mov_r64_mem(RSI, R9, 48);
                    asm.cmp_r64_mem(RSI, R10, off + 8);
                    asm.jcc_label(CC_NE, &miss);
                    asm.mov_r64_mem(RDX, R11, 48);
                    asm.mov_r64_mem(R8, R11, 152);
                    asm.label(&setup);
                    asm.mov_r64_mem(RCX, R11, 232);
                    asm.mov_r64_mem(RDI, R13, 72);
                    asm.add_imm(RDI, (a + 1) as i32);
                    asm.mov_r64_mem(R11, R13, 56);
                    asm.mov_r64_mem(R11, R11, 32);
                    asm.add_r64_r64(R8, RDI);
                    asm.cmp_r64_r64(R11, R8);
                    asm.jcc_label(CC_B, &slow);
                    asm.mov_imm64(R11, NIL);
                    asm.cmp_r64_r64(RSI, R11);
                    asm.jcc_label(CC_NE, &envok);
                    asm.mov_r64_mem(RSI, R13, 88);
                    asm.label(&envok);
                    asm.sub_rsp_imm(224);
                    asm.mov_r64_r64(RAX, RBX);
                    asm.add_imm(RAX, ((a + 1) * 8) as i32);
                    asm.mov_mem_r64(4, 40, RAX);
                    asm.mov_r64_mem(RAX, R13, 48);
                    asm.mov_mem_r64(4, 48, RAX);
                    asm.mov_r64_mem(RAX, R13, 56);
                    asm.mov_mem_r64(4, 56, RAX);
                    asm.mov_mem_r64(4, 64, R9);
                    asm.mov_mem_r64(4, 72, RDI);
                    asm.mov_mem_r64(4, 80, RDX);
                    asm.mov_mem_r64(4, 88, RSI);
                    asm.mov_r64_mem(R11, R9, 16);
                    asm.mov_r64_mem(RAX, R11, 240);
                    asm.mov_mem_r64(4, 112, RAX);
                    asm.mov_r64_r64(RDI, 4);
                    asm.call_r64(RCX);
                    asm.mov_r64_r64(R11, RAX);
                    asm.mov_r64_mem(R8, 4, 8);
                    asm.mov_r64_mem(RDX, 4, 16);
                    asm.mov_r64_mem(R10, 4, 32);
                    asm.mov_r64_mem(RDI, 4, 96);
                    asm.mov_r64_mem(R9, R13, 56);
                    asm.mov_r64_mem(R9, R9, 24);
                    asm.mov_r64_mem(RCX, R13, 72);
                    asm.shl_r64_imm(RCX, 3);
                    asm.add_r64_r64(R9, RCX);
                    asm.mov_r64_r64(RBX, R9);
                    asm.mov_mem_r64(R13, 40, RBX);
                    asm.add_rsp_imm(224);
                    asm.cmp_imm(R11, 1);
                    asm.jcc_label(CC_NE, &format!("call_err{}", pc));
                    let want = c - 1;
                    if want == 1 {
                        store_reg(&mut asm, store_target, RDI);
                        if fuse { skip_until = pc + 2; }
                    } else if want > 1 {
                        asm.mov_r64_r64(R9, R8);
                        asm.add_imm(R9, (a + 1) as i32);
                        asm.shl_r64_imm(R9, 3);
                        asm.add_r64_r64(R9, RBX);
                        for i in 0..want {
                            let nil_l = format!("call_nil{}_{}", pc, i);
                            let st_l = format!("call_st{}_{}", pc, i);
                            asm.cmp_imm(RDX, (i + 1) as i32);
                            asm.jcc_label(CC_B, &nil_l);
                            asm.mov_r64_mem(RAX, R9, (i * 8) as i32);
                            asm.jmp_label(&st_l);
                            asm.label(&nil_l);
                            asm.mov_imm64(RAX, NIL);
                            asm.label(&st_l);
                            store_reg(&mut asm, a + i, RAX);
                        }
                    }
                    asm.jmp_label(&done);
                    asm.label(&format!("call_err{}", pc));
                    asm.cmp_imm(R11, 2);
                    asm.jcc_label(CC_NE, &format!("call_err0{}", pc));
                    asm.mov_imm64(RAX, 1);
                    asm.mov_mem_r64(R13, 24, RAX);
                    asm.mov_mem_r64(R13, 32, R10);
                    asm.jmp_label("jit_err");
                    asm.label(&format!("call_err0{}", pc));
                    asm.test_r64_r64(R11, R11);
                    asm.jcc_label(CC_NE, &slow);
                    // rc == 0: child deoptimized; resume its interpreter frame
                    // using the closure still in R[a] and deopt_pc from the
                    // child JitCtx (at [rsp-224] after the stack pop).
                    asm.mov_r64_mem(R8, 4, -224);
                    asm.mov_r64_r64(RDI, R13);
                    asm.mov_imm64(RSI, a as u64);
                    asm.mov_imm64(RDX, b as u64);
                    asm.mov_imm64(RCX, c as u64);
                    asm.mov_imm64(R9, store_target as u64);
                    asm.mov_imm64(RAX, jit_call_resume_deopt as usize as u64);
                    asm.call_r64(RAX);
                    asm.mov_r64_mem(RBX, R13, 40);
                    asm.mov_r64_mem(R12, R13, 80);
                    asm.test_r64_r64(RAX, RAX);
                    asm.jcc_label(CC_S, "jit_err");
                    asm.jmp_label(&done);
                    asm.label(&slow);
                    emit_helper_checked_pin(&mut asm, jit_call as usize, &[a as u64, b as u64, c as u64], "jit_err", pin_mask_of(pin_rsi, &active_int_pins));
                    if fuse {
                        load_reg(&mut asm, RAX, a);
                        store_reg(&mut asm, store_target, RAX);
                    }
                    asm.jmp_label(&done);
                    // Deferred miss path: full validation, populate cache, retry fast path.
                    asm.label(&miss);
                    load_reg(&mut asm, RAX, a);
                    asm.mov_r64_r64(R8, RAX);
                    asm.shr_r64_imm(R8, 48);
                    asm.cmp_imm(R8, 0x7ffe as i32);
                    asm.jcc_label(CC_NE, &slow);
                    asm.mov_r64_r64(R9, RAX);
                    asm.and_r64_r64(R9, R15);
                    asm.movzx_r64_mem8(R8, R9, 12); // GcHeader.kind offset
                    if b == 2 && c == 2 {
                        let lms = format!("call_lms{}", pc);
                        asm.cmp_imm(R8, 2);
                        asm.jcc_label(CC_E, &lms);
                        asm.cmp_imm(R8, 3);
                        asm.jcc_label(CC_NE, &slow);
                        asm.mov_r64_mem(RCX, R9, 16);
                        asm.mov_imm64(RDX, crate::stdlib::math_sqrt as usize as u64);
                        asm.cmp_r64_r64(RCX, RDX);
                        asm.jcc_label(CC_NE, &slow);
                        asm.mov_r64_mem(R10, R13, 112);
                        asm.mov_mem_r64(R10, off, RAX);
                        asm.mov_mem_r64(R10, off + 40, RCX);
                        asm.jmp_label(&recheck);
                        asm.label(&lms);
                    } else {
                        asm.cmp_imm(R8, 2);
                        asm.jcc_label(CC_NE, &slow);
                    }
                    asm.mov_r64_mem(R11, R9, 16);
                    asm.test_r64_r64(R11, R11);
                    asm.jcc_label(CC_E, &slow);
                    asm.movzx_r64_mem8(R8, R11, 225);
                    asm.test_r64_r64(R8, R8);
                    asm.jcc_label(CC_NE, &slow);
                    asm.mov_r64_mem(RCX, R11, 232);
                    asm.test_r64_r64(RCX, RCX);
                    asm.jcc_label(CC_E, &slow);
                    asm.mov_r64_mem(R8, R11, 136);
                    asm.cmp_imm(R8, (b - 1) as i32);
                    asm.jcc_label(CC_A, &slow);
                    asm.mov_r64_mem(RSI, R9, 48);
                    asm.mov_imm64(RDX, NIL);
                    asm.cmp_r64_r64(RSI, RDX);
                    asm.jcc_label(CC_E, &format!("call_menv{}", pc));
                    asm.mov_r64_r64(R8, RSI);
                    asm.shr_r64_imm(R8, 48);
                    asm.cmp_imm(R8, 0x7ffc as i32);
                    asm.jcc_label(CC_NE, &slow);
                    asm.label(&format!("call_menv{}", pc));
                    asm.mov_r64_mem(R10, R13, 112);
                    asm.mov_mem_r64(R10, off, RAX);
                    asm.mov_mem_r64(R10, off + 8, RSI);
                    asm.mov_r64_mem(RCX, R11, 232);
                    asm.mov_mem_r64(R10, off + 16, RCX);
                    if c == 2 {
                        let args_num = (1..b).all(|k| tys.get(a + k).copied().map(ty_is_num).unwrap_or(false));
                        let nfield = if args_num { 256 } else { 248 };
                        asm.mov_r64_mem(RAX, R11, nfield);
                        asm.mov_mem_r64(R10, off + 24, RAX);
                        asm.mov_r64_mem(RAX, R11, 48);
                        asm.mov_mem_r64(R10, off + 32, RAX);
                    }
                    asm.jmp_label(&recheck);
                    asm.label(&done);
                }
            }
            Op::Return => {
                if b == 0 {
                    if cache.has_any() { flush_cache_all(&mut asm, &mut cache); }
                    emit_deopt(&mut asm, pc);
                    has_deopt = true;
                } else {
                    if cache.has_any() {
                        if has_closure_op {
                            flush_cache_all(&mut asm, &mut cache);
                        } else {
                            let want: Vec<usize> = (a..a + (b - 1)).collect();
                            flush_cache_regs(&mut asm, &mut cache, &want);
                        }
                        cache.clear();
                    }
                    if b >= 2 {
                        load_reg(&mut asm, RAX, a);
                    } else {
                        asm.mov_imm64(RAX, NIL);
                    }
                    asm.mov_mem_r64(R13, 96, RAX);
                    asm.mov_imm64(RAX, a as u64);
                    asm.mov_mem_r64(R13, 8, RAX);
                    asm.mov_imm64(RAX, (b - 1) as u64);
                    asm.mov_mem_r64(R13, 16, RAX);
                    asm.mov_imm64(RAX, 1);
                    emit_epilogue(&mut asm);
                }
            }
            _ => {
                emit_deopt(&mut asm, pc);
                has_deopt = true;
            }
        }
        if !matches!(op, Op::Move | Op::LoadK | Op::GetUpVal | Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod | Op::GetTableRK | Op::SetTableRK) {
            close_active_group(&mut active_group, &mut deferred);
        }
        if let Some(li) = active_loop {
            if loop_infos[li].backedge == pc {
                active_loop = None;
                pin_rsi = false;
                active_int_pins.clear();
                cache.pinned.clear();
                cache.inv_xmm.clear();
                active_phi.clear();
                tc_r10 = None;
                tc_rsi = None;
                cse_last = None; field_verified = None;
                rk_cse = None;
            }
        }
        pc += 1;
    }
    close_active_group(&mut active_group, &mut deferred);
    cache.clear();
    asm.label(&format!("pc{}", code.len()));
    emit_deopt(&mut asm, code.len());
    for d in deferred {
        match d {
            Deferred::Nan { label, a, dst, next } => {
                asm.label(&label);
                asm.mov_imm64(RAX, NAN_NUM);
                store_reg(&mut asm, if dst != a && dst < proto.max_stack { dst } else { a }, RAX);
                asm.jmp_label(&format!("pc{}", next));
            }
            Deferred::SlowArith { label, op, a, b, c, dst, next, hoist, restore, inv_pin } => {
                asm.label(&label);
                emit_helper_checked_pin(&mut asm, jit_arith_slow as usize, &[op as u64, a as u64, b as u64, c as u64], "jit_err", restore);
                emit_inv_arr_reload(&mut asm, &inv_arr_reloads);
                if let Some((arr, len)) = inv_pin {
                    asm.mov_r64_mem(R9, R13, arr as i32);
                    asm.add_imm(R9, -8);
                    asm.mov_r64_mem(RDI, R13, len as i32);
                }
                for &(ir, ix) in &hoist {
                    reload_inv_one(&mut asm, ir, ix);
                }
                if dst != a && dst < proto.max_stack {
                    load_reg(&mut asm, RAX, a);
                    store_reg(&mut asm, dst, RAX);
                }
                asm.xor_r64_r64(R10, R10);
                if restore & 1 == 0 { asm.xor_r64_r64(RSI, RSI); }
                asm.jmp_label(&format!("pc{}", next));
            }
            Deferred::SlowArithCached { label, op, a, b, c, dst, next, tag, flush, reload, hoist, restore, inv_pin } => {
                asm.label(&label);
                emit_cache_flush_snapshot(&mut asm, &flush, &tag);
                emit_helper_checked_pin(&mut asm, jit_arith_slow as usize, &[op as u64, a as u64, b as u64, c as u64], "jit_err", restore);
                emit_inv_arr_reload(&mut asm, &inv_arr_reloads);
                if let Some((arr, len)) = inv_pin {
                    asm.mov_r64_mem(R9, R13, arr as i32);
                    asm.add_imm(R9, -8);
                    asm.mov_r64_mem(RDI, R13, len as i32);
                }
                if dst != a && dst < proto.max_stack {
                    load_reg(&mut asm, RAX, a);
                    store_reg(&mut asm, dst, RAX);
                }
                // If the generic helper returned a non-numeric value (string
                // coercion / metamethod), the cached numeric fast path cannot
                // resume; deopt to the interpreter at pc+1 instead.
                let isnum = format!("{}_num", tag);
                let nonnum = format!("{}_non", tag);
                load_reg(&mut asm, RAX, a);
                asm.mov_r64_r64(R8, RAX);
                asm.and_r64_r64(R8, R14);
                asm.cmp_r64_r64(R8, R14);
                asm.jcc_label(CC_NE, &isnum);
                asm.mov_imm64(RCX, NAN_NUM);
                asm.cmp_r64_r64(RAX, RCX);
                asm.jcc_label(CC_NE, &nonnum);
                asm.label(&isnum);
                for (r, slot) in reload {
                    asm.movsd_xmm_mem(CACHE_XMM[slot], RBX, reg_disp(r));
                }
                for &(ir, ix) in &hoist {
                    reload_inv_one(&mut asm, ir, ix);
                }
                asm.xor_r64_r64(R10, R10);
                if restore & 1 == 0 { asm.xor_r64_r64(RSI, RSI); }
                asm.jmp_label(&format!("pc{}", next));
                asm.label(&nonnum);
                emit_deopt(&mut asm, next);
            }
            Deferred::DeoptFlush { label, flush, pc, copies } => {
                asm.label(&label);
                for &(dst, srcr) in &copies {
                    load_reg(&mut asm, RAX, srcr);
                    store_reg(&mut asm, dst, RAX);
                }
                if !flush.is_empty() {
                    emit_cache_flush_snapshot(&mut asm, &flush, &format!("df{}", pc));
                }
                emit_deopt(&mut asm, pc);
            }
            Deferred::HeaderFail { label, pc } => {
                asm.label(&label);
                emit_deopt(&mut asm, pc);
            }
            Deferred::DeoptFlushPins { label, flush, pc, pins } => {
                asm.label(&label);
                if !flush.is_empty() {
                    emit_cache_flush_snapshot(&mut asm, &flush, &format!("df{}", pc));
                }
                for &(pr, pg) in pins.iter() {
                    asm.pxor(XMM0, XMM0);
                    asm.cvtsi2sd(XMM0, pg);
                    asm.movsd_mem_xmm(RBX, reg_disp(pr), XMM0);
                }
                emit_deopt(&mut asm, pc);
            }
            Deferred::GetStrCold { pc, a, b, ci, tr, opt, res_slot, can_cond, cold_field, cd_slot, cd_shape, snap, hoist, restore } => {
                let full_l = format!("gfs_full{}", pc);
                let cms = format!("gfs_cms{}", pc);
                let found = format!("gfs_found{}", pc);
                let probe = format!("gfs_probe{}", pc);
                let nil_l = format!("gfs_nil{}", pc);
                let slow = format!("gfs_slow{}", pc);
                let field_l = format!("gfs_field{}", pc);
                let cres = format!("gfs_cres{}", pc);
                let nfail = format!("gfs_nfail{}", pc);
                let cont = format!("gfs_cont{}", pc);
                if can_cond {
                    asm.label(&full_l);
                    load_reg(&mut asm, RAX, tr);
                    asm.mov_r64_r64(RDX, RAX);
                    asm.shr_r64_imm(RDX, 48);
                    asm.cmp_imm(RDX, 0x7ffc);
                    asm.jcc_label(CC_NE, &slow);
                    asm.mov_r64_r64(R10, RAX);
                    asm.and_r64_r64(R10, R15);
                    asm.mov_r64_mem(R8, R10, 0);
                    asm.mov_r64_mem(R9, R10, 112);
                    asm.jmp_label(&field_l);
                }
                if cold_field {
                    asm.label(&field_l);
                    asm.cmp_r64_mem(R8, RBP, cd_shape);
                    asm.jcc_label(CC_NE, &cms);
                    asm.mov_r64_mem(RDX, RBP, cd_slot);
                    asm.mov_r64_mem_idx(RAX, R9, RDX, 0);
                    asm.jmp_label(&cres);
                }
                asm.label(&cms);
                asm.mov_r64_mem(RAX, R10, 48);
                asm.mov_r64_r64(RCX, RAX);
                asm.shr_r64_imm(RCX, 48);
                asm.cmp_imm(RCX, 0x7ff9);
                asm.jcc_label(CC_NE, &slow);
                asm.mov_r64_mem(R9, R12, reg_disp(ci as usize));
                // splitmix64
                asm.mov_r64_r64(R11, R9);
                asm.mov_r64_r64(RAX, R11);
                asm.shr_r64_imm(RAX, 33);
                asm.xor_r64_r64(R11, RAX);
                asm.mov_imm64(RDX, HASH_MUL); asm.imul_r64_r64(R11, RDX);
                asm.mov_r64_r64(RAX, R11);
                asm.shr_r64_imm(RAX, 33);
                asm.xor_r64_r64(R11, RAX);
                asm.mov_r64_mem(R8, R10, 96);
                asm.test_r64_r64(R8, R8);
                asm.jcc_label(CC_E, &nil_l);
                asm.add_imm(R8, -1);
                asm.and_r64_r64(R11, R8);
                asm.mov_r64_mem(RDI, R10, 88);
                asm.label(&probe);
                asm.mov_r64_mem_idx(RAX, RDI, R11, 0);
                asm.cmp_r64_r64(RAX, R9);
                asm.jcc_label(CC_E, &found);
                asm.cmp_imm(RAX, -1);
                asm.jcc_label(CC_E, &nil_l);
                asm.add_imm(R11, 1);
                asm.and_r64_r64(R11, R8);
                asm.jmp_label(&probe);
                asm.label(&found);
                asm.mov_r64_mem(RDI, R10, 112);
                asm.mov_r64_mem_idx(RAX, RDI, R11, 0);
                if opt {
                    let xmm = CACHE_XMM[res_slot];
                    asm.movq_xmm_r64(xmm, RAX);
                    asm.ucomisd(xmm, xmm);
                    asm.jcc_label(CC_JP, &nfail);
                    asm.mov_r64_mem(RDX, R10, 0);
                    asm.test_r64_r64(RDX, RDX);
                    asm.jcc_label(CC_S, &nfail);
                    asm.mov_mem_r64(RBP, cd_shape, RDX);
                    asm.mov_mem_r64(RBP, cd_slot, R11);
                    if a != tr {
                        asm.mov_r64_mem(R8, R10, 0);
                        asm.mov_r64_mem(R9, R10, 112);
                    }
                    asm.jmp_label(&cont);
                } else {
                    asm.mov_r64_mem(RDX, R10, 0);
                    asm.mov_mem_r64(RBP, cd_shape, RDX);
                    asm.mov_mem_r64(RBP, cd_slot, R11);
                    asm.jmp_label(&cres);
                }
                asm.label(&nil_l);
                asm.mov_imm64(RAX, NIL);
                asm.label(&cres);
                if a != tr {
                    asm.mov_r64_mem(R8, R10, 0);
                    asm.mov_r64_mem(R9, R10, 112);
                }
                if opt {
                    let xmm = CACHE_XMM[res_slot];
                    asm.movq_xmm_r64(xmm, RAX);
                    asm.ucomisd(xmm, xmm);
                    asm.jcc_label(CC_JP, &nfail);
                    asm.jmp_label(&cont);
                } else {
                    store_reg(&mut asm, a, RAX);
                    asm.jmp_label(&cont);
                }
                if opt {
                    asm.label(&nfail);
                    store_reg(&mut asm, a, RAX);
                    if !snap.is_empty() {
                        emit_cache_flush_snapshot(&mut asm, &snap, &format!("gtknf{}", pc));
                    }
                    emit_deopt(&mut asm, pc + 1);
                }
                asm.label(&slow);
                if !snap.is_empty() {
                    emit_cache_flush_snapshot(&mut asm, &snap, &format!("gtkf{}", pc));
                }
                emit_helper_checked_pin(&mut asm, jit_get_field_str as usize, &[a as u64, b as u64, ci as u64], "jit_err", restore);
                if opt {
                    emit_deopt(&mut asm, pc + 1);
                } else {
                emit_inv_arr_reload(&mut asm, &inv_arr_reloads);
                if !snap.is_empty() {
                    emit_cache_reload_snapshot(&mut asm, &snap);
                }
                for &(ir, ix) in &hoist {
                    reload_inv_one(&mut asm, ir, ix);
                }
                if a != tr {
                    let sfail = format!("gfs_sfail{}", pc);
                    load_reg(&mut asm, RAX, tr);
                    asm.mov_r64_r64(RDX, RAX);
                    asm.shr_r64_imm(RDX, 48);
                    asm.cmp_imm(RDX, 0x7ffc);
                    asm.jcc_label(CC_NE, &sfail);
                    asm.mov_r64_r64(R10, RAX);
                    asm.and_r64_r64(R10, R15);
                    asm.mov_r64_mem(R8, R10, 48);
                    asm.mov_r64_r64(RCX, R8);
                    asm.shr_r64_imm(RCX, 48);
                    asm.cmp_imm(RCX, 0x7ff9);
                    asm.jcc_label(CC_NE, &sfail);
                    asm.mov_r64_mem(R8, R10, 0);
                    asm.mov_r64_mem(R9, R10, 112);
                    if opt {
                        load_reg(&mut asm, RAX, a);
                        asm.jmp_label(&cres);
                    } else {
                        asm.jmp_label(&cont);
                    }
                    asm.label(&sfail);
                    emit_deopt(&mut asm, pc + 1);
                } else {
                    if opt {
                        load_reg(&mut asm, RAX, a);
                        asm.jmp_label(&cres);
                    } else {
                        asm.jmp_label(&cont);
                    }
                }
                }
            }
            Deferred::CmpCold { pc, op, target_on_tru, target_l, after_l, slow, nanl, exit_l, route_l, b, c, pin_mask, cmp_snap, loop_phi_cmp, no_exit_flush } => {
                asm.label(&nanl);
                if target_on_tru { asm.jmp_label(&after_l); } else { asm.jmp_label(&route_l); }
                asm.label(&slow);
                if loop_phi_cmp {
                    if !cmp_snap.is_empty() {
                        emit_cache_flush_snapshot(&mut asm, &cmp_snap, &format!("cmpf{}", pc));
                    }
                    emit_deopt(&mut asm, pc);
                    if !no_exit_flush {
                        asm.label(&exit_l);
                        if !cmp_snap.is_empty() {
                            emit_cache_flush_snapshot(&mut asm, &cmp_snap, &format!("cmpx{}", pc));
                        }
                        asm.jmp_label(&target_l);
                    }
                } else {
                    emit_helper_checked_pin(&mut asm, jit_cmp_slow as usize, &[op as u64, (if target_on_tru {0} else {1}), b as u64, c as u64], "jit_err", pin_mask);
                    asm.xor_r64_r64(R10, R10);
                    if pin_mask & 1 == 0 { asm.xor_r64_r64(RSI, RSI); }
                    asm.test_r64_r64(RAX, RAX);
                    asm.jcc_label(CC_NE, &target_l);
                    asm.jmp_label(&after_l);
                }
            }
            Deferred::HoistGetCold { pc, a, b, c, tr, key_gpr, hash_key_xmm, pin_mask, arr_hoist, inv_slot, snap, hoist } => {
                let done = format!("gt_done{}", pc);
                let ihash = format!("gt_ihash{}", pc);
                let ih_nz = format!("gt_ihnz{}", pc);
                let ih_hd = format!("gt_ihhd{}", pc);
                let ih_probe = format!("gt_ihprobe{}", pc);
                let ih_found = format!("gt_ihfound{}", pc);
                let gt_nil = format!("gt_nil{}", pc);
                let zero_gl = format!("gt_zero{}", pc);
                let raw = format!("gt_raw{}", pc);
                let slow = format!("gt_slow{}", pc);
                if arr_hoist {
                    asm.label(&ihash);
                    if !snap.is_empty() {
                        emit_cache_flush_snapshot(&mut asm, &snap, &format!("hgtksf{}", pc));
                    }
                    emit_deopt(&mut asm, pc);
                    asm.label(&zero_gl);
                    asm.mov_r64_mem(R10, RBX, reg_disp(tr));
                    asm.and_r64_r64(R10, R15);
                    asm.mov_r64_mem_disp32(RAX, R10, 56);
                    asm.mov_imm64(RCX, NIL);
                    asm.cmp_r64_r64(RAX, RCX);
                    asm.jcc_label(CC_E, &ihash);
                    store_reg(&mut asm, a, RAX);
                    asm.jmp_label(&done);
                } else {
                asm.label(&ihash);
                if let Some(slotoff) = inv_slot {
                    asm.mov_r64_mem(R10, R13, slotoff as i32);
                }
                asm.movq_r64_xmm(R9, hash_key_xmm);
                asm.mov_r64_r64(RCX, key_gpr);
                asm.test_r64_r64(RCX, RCX);
                asm.jcc_label(CC_NE, &ih_nz);
                asm.mov_imm64(RCX, 0x9e37_79b9_7f4a_7c15);
                asm.jmp_label(&ih_hd);
                asm.label(&ih_nz);
                asm.mov_r64_r64(RAX, RCX);
                asm.shr_r64_imm(RAX, 33);
                asm.xor_r64_r64(RCX, RAX);
                asm.mov_imm64(RDX, HASH_MUL); asm.imul_r64_r64(RCX, RDX);
                asm.mov_r64_r64(RAX, RCX);
                asm.shr_r64_imm(RAX, 33);
                asm.xor_r64_r64(RCX, RAX);
                asm.label(&ih_hd);
                asm.mov_r64_mem(R8, R10, 96);
                asm.test_r64_r64(R8, R8);
                asm.jcc_label(CC_E, &gt_nil);
                asm.add_imm(R8, -1);
                asm.and_r64_r64(RCX, R8);
                asm.mov_r64_mem(RDI, R10, 88);
                asm.label(&ih_probe);
                asm.mov_r64_mem_idx(RAX, RDI, RCX, 0);
                asm.cmp_r64_r64(RAX, R9);
                asm.jcc_label(CC_E, &ih_found);
                asm.cmp_imm(RAX, -1);
                asm.jcc_label(CC_E, &gt_nil);
                asm.add_imm(RCX, 1);
                asm.and_r64_r64(RCX, R8);
                asm.jmp_label(&ih_probe);
                asm.label(&ih_found);
                asm.mov_r64_mem(RDI, R10, 112);
                asm.mov_r64_mem_idx(RAX, RDI, RCX, 0);
                store_reg(&mut asm, a, RAX);
                asm.jmp_label(&done);
                asm.label(&gt_nil);
                asm.mov_r64_mem(R8, R10, 0);
                asm.bt_r64_imm(R8, 62);
                asm.jcc_label(CC_B, &slow);
                asm.mov_r64_r64(RAX, R9);
                asm.add_r64_r64(RAX, RAX);
                asm.jcc_label(CC_E, &raw);
                asm.mov_imm64(RAX, NIL);
                store_reg(&mut asm, a, RAX);
                asm.jmp_label(&done);
                asm.label(&zero_gl);
                if let Some(slotoff) = inv_slot {
                    asm.mov_r64_mem(R10, R13, slotoff as i32);
                }
                asm.mov_r64_mem_disp32(RAX, R10, 56);
                asm.mov_imm64(RCX, NIL);
                asm.cmp_r64_r64(RAX, RCX);
                asm.jcc_label(CC_E, &ihash);
                store_reg(&mut asm, a, RAX);
                asm.jmp_label(&done);
                asm.label(&raw);
                asm.mov_r64_mem(R8, R10, 0);
                asm.bt_r64_imm(R8, 62);
                asm.jcc_label(CC_B, &slow);
                if !snap.is_empty() {
                    emit_cache_flush_snapshot(&mut asm, &snap, &format!("hgtkf{}", pc));
                }
                emit_helper_call_pin(&mut asm, jit_get_table_raw as usize, &[a as u64, b as u64, c as u64], pin_mask);
                emit_inv_arr_reload(&mut asm, &inv_arr_reloads);
                if !snap.is_empty() {
                    emit_cache_reload_snapshot(&mut asm, &snap);
                }
                for &(ir, ix) in &hoist {
                    reload_inv_one(&mut asm, ir, ix);
                }
                asm.mov_r64_mem(R10, RBX, reg_disp(tr));
                asm.and_r64_r64(R10, R15);
                load_reg(&mut asm, RAX, a);
                asm.jmp_label(&done);
                asm.label(&slow);
                if !snap.is_empty() {
                    emit_cache_flush_snapshot(&mut asm, &snap, &format!("hgtksf{}", pc));
                }
                emit_deopt(&mut asm, pc);
                }
            }
            Deferred::CopyCold { label, cont, pc, va, tr_src, tr_dst, keyreg, tbl_regs, snap } => {
                asm.label(&label);
                if !snap.is_empty() {
                    emit_cache_flush_snapshot(&mut asm, &snap, &format!("cgfl{}", pc));
                }
                emit_helper_checked_pin(&mut asm, jit_get_table_raw as usize, &[va as u64, tr_src as u64, keyreg as u64], "jit_err", 1);
                emit_helper_checked_pin(&mut asm, jit_set_table_raw as usize, &[tr_dst as u64, keyreg as u64, va as u64], "jit_err", 1);
                for (i, &tr) in tbl_regs.iter().enumerate() {
                    let (ar, lr) = if i == 0 { (R9, RDI) } else { (R11, R8) };
                    asm.mov_r64_mem(R10, RBX, reg_disp(tr));
                    asm.and_r64_r64(R10, R15);
                    asm.mov_r64_mem(ar, R10, 32);
                    asm.mov_r64_mem(lr, R10, 40);
                }
                if !snap.is_empty() {
                    emit_cache_reload_snapshot(&mut asm, &snap);
                }
                asm.jmp_label(&cont);
            }
            Deferred::ShiftCold { label, cont, pc, va, tr, key_get, key_set, snap } => {
                asm.label(&label);
                if !snap.is_empty() {
                    emit_cache_flush_snapshot(&mut asm, &snap, &format!("sgfl{}", pc));
                }
                emit_helper_checked_pin(&mut asm, jit_get_table_raw as usize, &[va as u64, tr as u64, key_get as u64], "jit_err", 1);
                emit_helper_checked_pin(&mut asm, jit_set_table_raw as usize, &[tr as u64, key_set as u64, va as u64], "jit_err", 1);
                asm.mov_r64_mem(R10, RBX, reg_disp(tr));
                asm.and_r64_r64(R10, R15);
                asm.mov_r64_mem(R9, R10, 32);
                asm.mov_r64_mem(RDI, R10, 40);
                if !snap.is_empty() {
                    emit_cache_reload_snapshot(&mut asm, &snap);
                }
                asm.jmp_label(&cont);
            }
            Deferred::ZeroEqCold { label, fall, target, target_on_tru, pc, a, b, c, const_disp, snap } => {
                asm.label(&label);
                if !snap.is_empty() {
                    emit_cache_flush_snapshot(&mut asm, &snap, &format!("zefl{}", pc));
                }
                emit_helper_checked(&mut asm, jit_get_table as usize, &[a as u64, b as u64, c as u64], "jit_err");
                if !snap.is_empty() {
                    emit_cache_reload_snapshot(&mut asm, &snap);
                }
                asm.xor_r64_r64(R10, R10);
                load_reg(&mut asm, RAX, a);
                asm.movq_xmm_r64(XMM0, RAX);
                asm.ucomisd_mem(XMM0, R12, const_disp);
                if target_on_tru {
                    asm.jcc_label(CC_JP, &fall);
                    asm.jcc_label(CC_E, &target);
                } else {
                    asm.jcc_label(CC_JP, &target);
                    asm.jcc_label(CC_NE, &target);
                }
                asm.jmp_label(&fall);
            }
            Deferred::HoistSetCold { pc, a, b, c, tr, key_gpr, hash_key_xmm, pin_mask, arr_hoist, set_val_known_num, fused_val, regs, snap, hoist, arr_tables } => {
                let done = format!("st_done{}", pc);
                let ihash = format!("st_ihash{}", pc);
                let ih_nz = format!("st_ihnz{}", pc);
                let ih_hd = format!("st_ihhd{}", pc);
                let ih_probe = format!("st_ihprobe{}", pc);
                let ih_found = format!("st_ihfound{}", pc);
                let raw = format!("st_raw{}", pc);
                let slow = format!("st_slow{}", pc);
                let try_append = format!("st_app{}", pc);
                let zero_sl = format!("st_zero{}", pc);
                let zmiss = format!("st_zmiss{}", pc);
                let cold_disp = format!("st_cold{}", pc);
                if arr_hoist {
                    asm.label(&cold_disp);
                    emit_set_value_materialize(&mut asm, c, fused_val);
                    if !snap.is_empty() {
                        emit_cache_flush_snapshot(&mut asm, &snap, &format!("hstkfsl{}", pc));
                    }
                    emit_helper_call_pin(&mut asm, jit_set_table_raw as usize, &[a as u64, b as u64, c as u64], pin_mask);
                    if !snap.is_empty() {
                        emit_cache_reload_snapshot(&mut asm, &snap);
                    }
                    for &(tr2, ar, lr) in arr_tables.iter() {
                        asm.mov_r64_mem(R10, RBX, reg_disp(tr2));
                        asm.and_r64_r64(R10, R15);
                        asm.mov_r64_mem(ar, R10, 32);
                        asm.mov_r64_mem(lr, R10, 40);
                    }
                    asm.jmp_label(&done);
                    asm.label(&zero_sl);
                    emit_set_value_materialize(&mut asm, c, fused_val);
                    asm.mov_r64_mem(R10, RBX, reg_disp(tr));
                    asm.and_r64_r64(R10, R15);
                    emit_zero_slot_store(&mut asm, &regs, c, R10, set_val_known_num, &done, &format!("stzd{}", pc));
                } else {
                asm.label(&cold_disp);
                emit_set_value_materialize(&mut asm, c, fused_val);
                asm.jcc_label(CC_E, &try_append);
                asm.jmp_label(&ihash);
                asm.label(&try_append);
                asm.mov_r64_mem(RCX, R10, 48);
                asm.shr_r64_imm(RCX, 48);
                asm.cmp_imm(RCX, 0x7ff9);
                asm.jcc_label(CC_NE, &slow);
                asm.mov_r64_mem(R8, R10, 40);
                asm.mov_r64_mem(R9, R10, 64);
                asm.cmp_r64_r64(R9, R8);
                asm.jcc_label(CC_BE, &ihash);
                asm.mov_r64_mem(RDI, R10, 32);
                emit_set_value_load(&mut asm, &regs, c, fused_val, RAX, &format!("stvd{}_6", pc));
                asm.mov_mem_idx_r64(RDI, R8, 0, RAX);
                asm.add_imm(R8, 1);
                asm.mov_mem_r64(R10, 40, R8);
                asm.jmp_label(&done);
                asm.label(&ihash);
                asm.movq_r64_xmm(R9, hash_key_xmm);
                asm.mov_r64_r64(RCX, key_gpr);
                asm.test_r64_r64(RCX, RCX);
                asm.jcc_label(CC_NE, &ih_nz);
                asm.mov_imm64(RCX, 0x9e37_79b9_7f4a_7c15);
                asm.jmp_label(&ih_hd);
                asm.label(&ih_nz);
                asm.mov_r64_r64(RAX, RCX);
                asm.shr_r64_imm(RAX, 33);
                asm.xor_r64_r64(RCX, RAX);
                asm.mov_imm64(RDX, HASH_MUL); asm.imul_r64_r64(RCX, RDX);
                asm.mov_r64_r64(RAX, RCX);
                asm.shr_r64_imm(RAX, 33);
                asm.xor_r64_r64(RCX, RAX);
                asm.label(&ih_hd);
                asm.mov_r64_mem(R8, R10, 96);
                asm.test_r64_r64(R8, R8);
                asm.jcc_label(CC_E, &raw);
                asm.add_imm(R8, -1);
                asm.and_r64_r64(RCX, R8);
                asm.mov_r64_mem(RDI, R10, 88);
                asm.label(&ih_probe);
                asm.mov_r64_mem_idx(RAX, RDI, RCX, 0);
                asm.cmp_r64_r64(RAX, R9);
                asm.jcc_label(CC_E, &ih_found);
                asm.cmp_imm(RAX, -1);
                asm.jcc_label(CC_E, &raw);
                asm.add_imm(RCX, 1);
                asm.and_r64_r64(RCX, R8);
                asm.jmp_label(&ih_probe);
                asm.label(&ih_found);
                emit_set_value_load(&mut asm, &regs, c, fused_val, RDX, &format!("stvd{}_7", pc));
                if !set_val_known_num {
                    asm.movq_xmm_r64(XMM0, RDX);
                    asm.ucomisd(XMM0, XMM0);
                    let noflag = format!("st_hfd{}", pc);
                    asm.jcc_label(CC_NP, &noflag);
                    asm.mov_r64_r64(RAX, RDX);
                    asm.shr_r64_imm(RAX, 48);
                    asm.cmp_imm(RAX, 0x7ff9);
                    asm.jcc_label(CC_E, &raw);
                    asm.mov_r64_mem(R8, R10, 0);
                    asm.mov_imm64(RAX, 0x8000_0000_0000_0000u64);
                    asm.or_r64_r64(R8, RAX);
                    asm.mov_mem_r64(R10, 0, R8);
                    asm.label(&noflag);
                }
                asm.mov_r64_mem(RDI, R10, 112);
                asm.mov_mem_idx_r64(RDI, RCX, 0, RDX);
                asm.jmp_label(&done);
                asm.label(&zero_sl);
                emit_set_value_materialize(&mut asm, c, fused_val);
                asm.mov_r64_mem_disp32(RAX, R10, 56);
                asm.mov_imm64(RCX, NIL);
                asm.cmp_r64_r64(RAX, RCX);
                asm.jcc_label(CC_E, &zmiss);
                emit_zero_slot_store(&mut asm, &regs, c, R10, set_val_known_num, &done, &format!("stzd{}", pc));
                asm.label(&zmiss);
                asm.mov_r64_mem(RCX, R10, 48);
                asm.shr_r64_imm(RCX, 48);
                asm.cmp_imm(RCX, 0x7ff9);
                asm.jcc_label(CC_NE, &slow);
                asm.jmp_label(&ihash);
                asm.label(&raw);
                emit_set_value_materialize(&mut asm, c, fused_val);
                asm.mov_r64_mem(RCX, R10, 48);
                asm.shr_r64_imm(RCX, 48);
                asm.cmp_imm(RCX, 0x7ff9);
                asm.jcc_label(CC_NE, &slow);
                if !snap.is_empty() {
                    emit_cache_flush_snapshot(&mut asm, &snap, &format!("hstkfr{}", pc));
                }
                emit_helper_call_pin(&mut asm, jit_set_table_raw as usize, &[a as u64, b as u64, c as u64], pin_mask);
                emit_inv_arr_reload(&mut asm, &inv_arr_reloads);
                if !snap.is_empty() {
                    emit_cache_reload_snapshot(&mut asm, &snap);
                }
                for &(ir, ix) in &hoist {
                    reload_inv_one(&mut asm, ir, ix);
                }
                asm.mov_r64_mem(R10, RBX, reg_disp(tr));
                asm.and_r64_r64(R10, R15);
                if pin_mask & 1 == 0 { asm.xor_r64_r64(RSI, RSI); }
                asm.jmp_label(&done);
                asm.label(&slow);
                emit_set_value_materialize(&mut asm, c, fused_val);
                if !snap.is_empty() {
                    emit_cache_flush_snapshot(&mut asm, &snap, &format!("hstkfsl{}", pc));
                }
                emit_deopt(&mut asm, pc);
                }
            }
            Deferred::GroupFill { cold_label, hot_label, first_pc, shape_disp, sites, snap, store_from_rax } => {
                let fail = format!("grpfail{}", first_pc);
                asm.label(&cold_label);
                if let Some(sr) = store_from_rax {
                    store_reg(&mut asm, sr, RAX);
                }
                asm.test_r64_r64(R8, R8);
                asm.jcc_label(CC_S, &fail);
                asm.mov_r64_mem(RAX, R10, 48);
                asm.mov_r64_r64(RCX, RAX);
                asm.shr_r64_imm(RCX, 48);
                asm.cmp_imm(RCX, 0x7ff9);
                asm.jcc_label(CC_NE, &fail);
                for (si, (ci, slot_disp, patch_off, patch_disp)) in sites.iter().enumerate() {
                    let probe = format!("grp_probe{}_{}", first_pc, si);
                    let found = format!("grp_found{}_{}", first_pc, si);
                    asm.mov_r64_mem(RDX, R12, reg_disp(*ci));
                    asm.mov_r64_r64(R11, RDX);
                    asm.mov_r64_r64(RAX, R11);
                    asm.shr_r64_imm(RAX, 33);
                    asm.xor_r64_r64(R11, RAX);
                    asm.mov_imm64(RAX, HASH_MUL);
                    asm.imul_r64_r64(R11, RAX);
                    asm.mov_r64_r64(RAX, R11);
                    asm.shr_r64_imm(RAX, 33);
                    asm.xor_r64_r64(R11, RAX);
                    asm.mov_r64_mem(RDI, R10, 96);
                    asm.test_r64_r64(RDI, RDI);
                    asm.jcc_label(CC_E, &fail);
                    asm.add_imm(RDI, -1);
                    asm.and_r64_r64(R11, RDI);
                    asm.mov_r64_mem(RCX, R10, 88);
                    asm.label(&probe);
                    asm.mov_r64_mem_idx(RAX, RCX, R11, 0);
                    asm.cmp_r64_r64(RAX, RDX);
                    asm.jcc_label(CC_E, &found);
                    asm.cmp_imm(RAX, -1);
                    asm.jcc_label(CC_E, &fail);
                    asm.add_imm(R11, 1);
                    asm.and_r64_r64(R11, RDI);
                    asm.jmp_label(&probe);
                    asm.label(&found);
                    asm.mov_mem_r64(RBP, *slot_disp, R11);
                    // Patch the hot site's imm32/displacement field in place.
                    if *patch_disp { asm.shl_r64_imm(R11, 3); }
                    let cur = asm.buf.len();
                    let disp = (*patch_off as i64 - (cur as i64 + 7)) as i32;
                    asm.lea_rip_disp(RAX, disp);
                    asm.mov_mem_r32_r32(RAX, 0, R11);
                }
                asm.mov_mem_r64(RBP, shape_disp, R8);
                // Serialize instruction pipeline after self-modifying code.
                asm.push(RBX);
                asm.xor_r64_r64(RAX, RAX);
                asm.cpuid();
                asm.pop(RBX);
                asm.jmp_label(&hot_label);
                asm.label(&fail);
                // Invalidate the cached shape so a partially patched group can
                // never be entered without a fresh fill.
                asm.xor_r64_r64(RAX, RAX);
                asm.mov_mem_r64(RBP, shape_disp, RAX);
                if !snap.is_empty() {
                    emit_cache_flush_snapshot(&mut asm, &snap, &format!("grpfl{}", first_pc));
                }
                emit_deopt(&mut asm, first_pc);
            }
            Deferred::DirtyStoreNan { label, cont, slot_disp } => {
                asm.label(&label);
                asm.mov_r64_mem(RCX, RBP, slot_disp);
                asm.mov_mem_idx_r64(R9, RCX, 0, R14);
                asm.jmp_label(&cont);
            }
            Deferred::SetStrCold { pc, a, ar, b, bi, c, can_cond, val_known_num, cd_slot, cd_shape, snap, regs, hoist, restore } => {
                let full_l = format!("sts_full{}", pc);
                let cms = format!("sts_cms{}", pc);
                let found = format!("sts_found{}", pc);
                let probe = format!("sts_probe{}", pc);
                let slow = format!("sts_slow{}", pc);
                let field_l = format!("sts_field{}", pc);
                let cont = format!("sts_cont{}", pc);
                if can_cond {
                    asm.label(&full_l);
                    load_reg(&mut asm, RAX, ar);
                    asm.mov_r64_r64(RDX, RAX);
                    asm.shr_r64_imm(RDX, 48);
                    asm.cmp_imm(RDX, 0x7ffc);
                    asm.jcc_label(CC_NE, &slow);
                    asm.mov_r64_r64(R10, RAX);
                    asm.and_r64_r64(R10, R15);
                    asm.mov_r64_mem(R8, R10, 0);
                    asm.mov_r64_mem(R9, R10, 112);
                    asm.jmp_label(&field_l);
                }
                asm.label(&cms);
                asm.mov_r64_mem(RAX, R10, 48);
                asm.mov_r64_r64(RCX, RAX);
                asm.shr_r64_imm(RCX, 48);
                asm.cmp_imm(RCX, 0x7ff9);
                asm.jcc_label(CC_NE, &slow);
                asm.mov_r64_mem(R9, R12, reg_disp(bi));
                asm.mov_r64_r64(R11, R9);
                asm.mov_r64_r64(RAX, R11);
                asm.shr_r64_imm(RAX, 33);
                asm.xor_r64_r64(R11, RAX);
                asm.mov_imm64(RDX, HASH_MUL); asm.imul_r64_r64(R11, RDX);
                asm.mov_r64_r64(RAX, R11);
                asm.shr_r64_imm(RAX, 33);
                asm.xor_r64_r64(R11, RAX);
                asm.mov_r64_mem(R8, R10, 96);
                asm.test_r64_r64(R8, R8);
                asm.jcc_label(CC_E, &slow);
                asm.add_imm(R8, -1);
                asm.and_r64_r64(R11, R8);
                asm.mov_r64_mem(RDI, R10, 88);
                asm.label(&probe);
                asm.mov_r64_mem_idx(RAX, RDI, R11, 0);
                asm.cmp_r64_r64(RAX, R9);
                asm.jcc_label(CC_E, &found);
                asm.cmp_imm(RAX, -1);
                asm.jcc_label(CC_E, &slow);
                asm.add_imm(R11, 1);
                asm.and_r64_r64(R11, R8);
                asm.jmp_label(&probe);
                asm.label(&found);
                emit_load_rk_store(&mut asm, &regs, c, RDX, &format!("stv{}_2", pc));
                if !val_known_num {
                    asm.movq_xmm_r64(XMM0, RDX);
                    asm.ucomisd(XMM0, XMM0);
                    let noflag = format!("sts_nf{}", pc);
                    asm.jcc_label(CC_NP, &noflag);
                    asm.mov_r64_r64(RCX, RDX);
                    asm.shr_r64_imm(RCX, 48);
                    asm.cmp_imm(RCX, 0x7ff9);
                    asm.jcc_label(CC_E, &slow);
                    asm.mov_r64_mem(R8, R10, 0);
                    asm.mov_imm64(RCX, 0x8000_0000_0000_0000u64);
                    asm.or_r64_r64(R8, RCX);
                    asm.mov_mem_r64(R10, 0, R8);
                    asm.pad_bytes(14);
                    asm.label(&noflag);
                }
                asm.mov_r64_mem(RDI, R10, 112);
                asm.mov_mem_idx_r64(RDI, R11, 0, RDX);
                asm.mov_r64_mem(RDX, R10, 0);
                asm.mov_mem_r64(RBP, cd_shape, RDX);
                asm.mov_mem_r64(RBP, cd_slot, R11);
                asm.mov_r64_mem(R8, R10, 0);
                asm.mov_r64_mem(R9, R10, 112);
                asm.jmp_label(&cont);
                asm.label(&slow);
                if !snap.is_empty() {
                    emit_cache_flush_snapshot(&mut asm, &snap, &format!("stkfs{}", pc));
                }
                emit_helper_checked_pin(&mut asm, jit_set_field_str as usize, &[a as u64, b as u64, c as u64], "jit_err", restore);
                emit_inv_arr_reload(&mut asm, &inv_arr_reloads);
                if !snap.is_empty() {
                    emit_cache_reload_snapshot(&mut asm, &snap);
                }
                for &(ir, ix) in &hoist {
                    reload_inv_one(&mut asm, ir, ix);
                }
                let sfail = format!("sts_sfail{}", pc);
                load_reg(&mut asm, RAX, ar);
                asm.mov_r64_r64(RDX, RAX);
                asm.shr_r64_imm(RDX, 48);
                asm.cmp_imm(RDX, 0x7ffc);
                asm.jcc_label(CC_NE, &sfail);
                asm.mov_r64_r64(R10, RAX);
                asm.and_r64_r64(R10, R15);
                asm.mov_r64_mem(R8, R10, 48);
                asm.mov_r64_r64(RCX, R8);
                asm.shr_r64_imm(RCX, 48);
                asm.cmp_imm(RCX, 0x7ff9);
                asm.jcc_label(CC_NE, &sfail);
                asm.mov_r64_mem(R8, R10, 0);
                asm.mov_r64_mem(R9, R10, 112);
                asm.jmp_label(&cont);
                asm.label(&sfail);
                emit_deopt(&mut asm, pc + 1);
            }
        }
    }
    if sig_guard_used {
        asm.label("sig_fail");
        asm.mov_imm64(RAX, 3);
        emit_epilogue(&mut asm);
    }
    // shared error return
    asm.label("jit_err");
    asm.mov_imm64(RAX, 2);
    emit_epilogue(&mut asm);
    let _ = err_patch;
    let _ = err_label_count;
    if !asm.resolve() {
        return None;
    }
    if std::env::var_os("LUA514RS_LMAP").is_some() {
        let mut names: Vec<(String, usize)> = asm.labels.iter().filter(|(k, _)| k.starts_with("pc")).map(|(k, &v)| (k.clone(), v)).collect();
        names.sort_by_key(|&(_, v)| v);
        for (k, v) in names { eprintln!("LMAP {} {}", k, v + 0x46); }
    }
    let body = asm.buf;
    let mut wrap = Asm::new();
    wrap.push(RBX);
    wrap.push(R12);
    wrap.push(R13);
    wrap.push(R14);
    wrap.push(R15);
    wrap.push(RBP);
    wrap.sub_rsp_imm(8);
    wrap.mov_imm64(R14, QNAN_MASK);
    wrap.mov_imm64(R15, PTR_MASK);
    wrap.call_label("fast_entry");
    wrap.add_rsp_imm(8);
    wrap.pop(RBP);
    wrap.pop(R15);
    wrap.pop(R14);
    wrap.pop(R13);
    wrap.pop(R12);
    wrap.pop(RBX);
    wrap.ret();
    wrap.label("fast_entry");
    let fast_off = wrap.labels["fast_entry"];
    wrap.buf.extend_from_slice(&body);
    if !wrap.resolve() {
        return None;
    }
    Some((wrap.buf, !has_deopt, fast_off))
}

// helper that emits a call and patches to shared error label via fixups
fn emit_helper_call_interm(asm: &mut Asm, func: usize, args: &[u64], _p: &mut Vec<usize>, _n: &mut usize, mask: u8) -> usize {
    emit_helper_call_pin(asm, func, args, mask);
    asm.test_r64_r64(RAX, RAX);
    asm.jcc_label(CC_S, "jit_err");
    0
}

// ---------------- public entry ----------------

use std::sync::atomic::{AtomicUsize, Ordering};
static NEXT_JIT_ID: AtomicUsize = AtomicUsize::new(1);

fn perf_map_register(start: usize, size: usize, proto: &Proto, leaf: bool) {
    if std::env::var_os("LUA514RS_PERFMAP").is_none() { return; }
    use std::io::Write;
    let pid = std::process::id();
    let path = format!("/tmp/perf-{}.map", pid);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let name = format!(
            "lua514rs_{}_L{}_p{}_c{}_id{}",
            if leaf { "leaf" } else { "jit" },
            proto.linedefined,
            proto.param_count,
            proto.code.len(),
            NEXT_JIT_ID.fetch_add(1, Ordering::Relaxed)
        );
        let _ = writeln!(f, "{:x} {:x} {}", start, size, name);
        let _ = f.flush();
    }
}

fn alloc_region(bytes: &[u8]) -> *mut u8 {
    let page = 4096usize;
    let len = ((bytes.len() + page - 1) / page) * page;
    unsafe {
        extern "C" {
            fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
            fn mprotect(addr: *mut u8, len: usize, prot: i32) -> i32;
        }
        let p = mmap(std::ptr::null_mut(), len, 1 | 2 | 4, 0x02 | 0x20, -1, 0);
        if p as isize == -1 { return std::ptr::null_mut(); }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        p
    }
}

pub fn get_or_compile(proto: *mut Proto, observed: &[Value], closure: *mut LuaClosure) -> Option<(JitFn, bool)> {
    unsafe {
        let p = &mut *proto;
        if p.jit_fn != 0 {
            let f: JitFn = std::mem::transmute(p.jit_fn);
            return Some((f, p.jit_clean));
        }
        if p.jit_state == JitState::Blacklisted {
            return None;
        }
        let (bytes, clean, fast_off) = match compile_proto(p, observed, closure) {
            Some(x) => x,
            None => {
                p.jit_state = JitState::Blacklisted;
                return None;
            }
        };
        if std::env::var_os("LUA514RS_JITDUMP").is_some() {
            let mut h = String::new();
            for b in &bytes { h.push_str(&format!("{:02x}", b)); }
            eprintln!("JITDUMP {} {}", bytes.len(), h);
        }
        let ptr = alloc_region(&bytes);
        if ptr.is_null() {
            p.jit_state = JitState::Blacklisted;
            return None;
        }
        perf_map_register(ptr as usize, bytes.len(), p, false);
        let mut hc = false;
        for &ins in &p.code {
            if opcode::opcode(ins) == Op::Closure { hc = true; break; }
        }
        p.has_closure = hc;
        p.jit_fn = ptr as usize;
        p.jit_fn_fast = ptr as usize + fast_off;
        p.jit_clean = clean;
        let ccnt = p.code.iter().filter(|&&ins| {
            opcode::opcode(ins) == Op::Call && opcode::b(ins) != 0 && opcode::c(ins) != 0
        }).count();
        let prefix_words = 1024 + p.code.len() * 2 + 16;
        let cache_vec: Vec<u64> = vec![0u64; ccnt.max(1) * 8 + prefix_words];
        let cache_raw = Box::leak(cache_vec.into_boxed_slice()).as_mut_ptr();
        let cache_ptr = unsafe { cache_raw.add(prefix_words) };
        p.jit_cache = cache_ptr as usize;
        p.jit_numeric = 0;
        p.jit_numeric_raw = 0;
        if let Some((nb, raw_off)) = compile_numeric_leaf(p) {
            let np = alloc_region(&nb);
            if !np.is_null() {
                perf_map_register(np as usize, nb.len(), p, true);
                p.jit_numeric = np as usize;
                p.jit_numeric_raw = np as usize + raw_off;
            }
        }
        p.jit_state = JitState::Hot;
        let f: JitFn = std::mem::transmute(ptr);
        Some((f, clean))
    }
}

pub fn try_run_frame(st: &mut State, th: *mut Thread, fr: &mut CallFrame) -> JitRunResult {
    {
        static NOJIT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *NOJIT.get_or_init(|| std::env::var_os("LUA514RS_NOJIT").is_some()) {
            return JitRunResult::Deopt(fr.pc);
        }
    }
    let proto = fr.proto;
    let pcnt = unsafe { (*proto).param_count };
    let mut obs: Vec<Value> = Vec::with_capacity(pcnt);
    for i in 0..pcnt {
        let v = unsafe {
            let stk = &(*th).stack;
            stk.get(fr.base + i).copied().unwrap_or(NIL)
        };
        obs.push(v);
    }
    let closure = fr.closure as *mut LuaClosure;
    let (f, _clean) = match get_or_compile(proto, &obs, closure) {
        Some(x) => x,
        None => return JitRunResult::Deopt(fr.pc),
    };
    let regs = unsafe { (*th).stack.as_mut_ptr().add(fr.base) };
    let env = crate::vm::env_of_pub(st, th, fr);
    let consts = unsafe { (*proto).constants.as_ptr() };
    let mut ctx = JitCtx {
        deopt_pc: 0, ret_base: 0, ret_count: 0, error: 0, err_val: NIL,
        regs, st: st as *mut State, th, closure, frame_base: fr.base as u64,
        consts, env, dbg1: 0, dbg2: 0, cache_base: unsafe { (*proto).jit_cache as *mut u64 },
        inv_arrays: [0; 4], inv_consts: [0; 8],
    };
    let rc = unsafe { f(&mut ctx) };
    match rc {
        0 => {
            let pc = (ctx.deopt_pc as usize).min(fr.code_len);
            if std::env::var_os("LUA514RS_FDBG").is_some() {
                unsafe {
                    let stk = &(*th).stack;
                    let end = (fr.base + (*proto).max_stack.min(64)).min(stk.len());
                    let regs_dbg: Vec<u64> = if fr.base < end { stk[fr.base..end].to_vec() } else { Vec::new() };
                    eprintln!("JITDEOPT pc={} regs={:?}", pc, regs_dbg);
                }
            }
            fr.pc = pc;
            JitRunResult::Deopt(pc)
        }
        1 => {
            let rbase = ctx.ret_base as usize;
            let rcount = ctx.ret_count as usize;
            let stk = unsafe { &(*th).stack };
            let mut vals: Vec<Value> = Vec::with_capacity(rcount);
            for i in 0..rcount {
                vals.push(stk.get(fr.base + rbase + i).copied().unwrap_or(NIL));
            }
            JitRunResult::Returned(vals)
        }
        2 => {
            if std::env::var_os("LUA514RS_FDBG").is_some() {
                eprintln!("JITERR pc={} err={:?}", fr.pc, ctx.err_val);
            }
            let e = if ctx.err_val != NIL { ctx.err_val } else { st.new_string(b"error") };
            JitRunResult::Error(e)
        }
        3 => {
            fr.pc = fr.pc.min(fr.code_len);
            JitRunResult::Deopt(fr.pc)
        }
        _ => JitRunResult::Error(st.new_string(b"jit failure")),
    }
}
