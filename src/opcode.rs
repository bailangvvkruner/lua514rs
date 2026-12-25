//! Register bytecode instruction set (Lua 5.1-style, extended for speed).
//!
//! Every instruction is a 32-bit word:
//!   opcode : 6 bits  (bits 0..6)
//!   A      : 8 bits  (bits 6..14)   target register (or operand-count slot)
//!   B      : 9 bits  (bits 14..23)  operand / index
//!   C      : 9 bits  (bits 23..32)  operand / index
//!
//! Extra opcodes beyond PUC 5.1 are marked in comments; the JIT only needs
//! to support the subset it can compile well.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Op {
    // --- data movement ---
    Move = 0,       // A := B
    LoadK = 1,      // A := K[B]
    LoadBool = 2,   // A := (B!=0) ; if C then pc++
    LoadNil = 3,    // A..A+B := nil
    GetUpVal = 4,   // A := UpValue[B]
    GetGlobal = 5,  // A := _G[B]  (B = const string index; kept out of hot path)
    GetTable = 6,   // A := R[B][RK[C]]
    SetGlobal = 7,  // _G[B] := A
    GetUpValName = 8, // (unused placeholder)
    SetUpVal = 9,   // UpValue[B] := A
    GetTableUp = 10,// A := UpValue[B][RK[C]]
    SetTableUp = 11,// UpValue[A][RK[B]] := RK[C] (A = upvalue index of table)

    // --- table/array special fast forms (JIT-friendly) ---
    GetTableRK = 12, // A := R[B][RK[C]]
    SetTableRK = 13, // R[A][RK[B]] := RK[C]
    SetTable = 14,   // R[A][RK[B]] := R[C]
    SetList = 15,    // R[A][B..] := stack values (table constructor list part)

    // --- arithmetic (RK operands) ---
    Add = 16,
    Sub = 17,
    Mul = 18,
    Div = 19,
    Mod = 20,
    Pow = 21,
    Unm = 22,       // A := -R[B]
    Not = 23,       // A := not R[B]

    // --- logic / comparison ---
    Len = 24,       // A := #R[B]
    Concat = 25,    // A := R[B]..R[C]
    Jmp = 26,       // pc += sBx
    Eq = 27,        // if (RK[A] == RK[B]) != C then pc++
    Lt = 28,        // if (RK[A] <  RK[B]) != C then pc++
    Le = 29,        // if (RK[A] <= RK[B]) != C then pc++

    // --- calls / returns ---
    Test = 30,      // if R[A] != C then pc++
    TestSet = 31,   // if R[B] != C then pc++ else A := R[B]
    Call = 32,      // R[A](R[A+1]..R[A+B-1]) -> R[A]..R[A+C-1]
    TailCall = 33,  // return R[A](...)
    Return = 34,    // return R[A]..R[A+B-1]
    ForLoop = 35,   // numeric for step (A = base reg)
    ForPrep = 36,   // numeric for init check
    TForLoop = 37,  // generic for
    TForCall = 38,  // generic for call helper (internal)
    TFPrepUnused = 39,

    // --- closures / constructors ---
    Closure = 40,   // A := closure(K[B]) ; B = proto const index
    Close = 41,     // close upvalues >= R[A]
    NewTable = 42,  // A := {} (B=hash hint, C=array hint encoded as sizes)
    SetListEnd = 43,

    // --- vararg ---
    Vararg = 44,    // A..A+B-1 := varargs

    // --- numeric for with 1.0 step (fast path, JIT-heavy) ---
    ForLoopStep1 = 45, // like ForLoop but +1.0 hardcoded step

    // --- extended (5.2+ compat shims used by stdlib files only) ---
    BitAnd = 46,
    BitOr = 47,
    BitXor = 48,
    BitNot = 49,
    Shl = 50,
    Shr = 51,
    Spread = 52, // R[B..] := R[A..] (count = top - base - A); top = base + B + count
}

impl Op {
    pub fn from_u8(x: u8) -> Op {
        use Op::*;
        match x {
            0 => Move, 1 => LoadK, 2 => LoadBool, 3 => LoadNil, 4 => GetUpVal,
            5 => GetGlobal, 6 => GetTable, 7 => SetGlobal, 8 => GetUpValName,
            9 => SetUpVal, 10 => GetTableUp, 11 => SetTableUp, 12 => GetTableRK,
            13 => SetTableRK, 14 => SetTable, 15 => SetList, 16 => Add, 17 => Sub,
            18 => Mul, 19 => Div, 20 => Mod, 21 => Pow, 22 => Unm, 23 => Not,
            24 => Len, 25 => Concat, 26 => Jmp, 27 => Eq, 28 => Lt, 29 => Le,
            30 => Test, 31 => TestSet, 32 => Call, 33 => TailCall, 34 => Return,
            35 => ForLoop, 36 => ForPrep, 37 => TForLoop, 38 => TForCall,
            39 => TFPrepUnused, 40 => Closure, 41 => Close, 42 => NewTable,
            43 => SetListEnd, 44 => Vararg, 45 => ForLoopStep1,
            46 => BitAnd, 47 => BitOr, 48 => BitXor, 49 => BitNot, 50 => Shl, 51 => Shr,
            52 => Spread,
            _ => Move,
        }
    }
}

/// One instruction word.
pub type Instr = u32;

pub const RK_FLAG: u32 = 1 << 8; // bit 8 of a 9-bit RK operand
pub const MAX_INT: u32 = 255; // RK immediates 0..=255 are small ints (encoded as consts in practice)

#[inline(always)]
pub fn opcode(i: Instr) -> Op {
    Op::from_u8((i & 0x3f) as u8)
}

#[inline(always)]
pub fn a(i: Instr) -> usize {
    ((i >> 6) & 0xff) as usize
}

#[inline(always)]
pub fn b(i: Instr) -> usize {
    ((i >> 14) & 0x1ff) as usize
}

#[inline(always)]
pub fn c(i: Instr) -> usize {
    ((i >> 23) & 0x1ff) as usize
}

#[inline(always)]
pub fn ax(i: Instr) -> usize {
    ((i >> 6) & 0x3ff_ffff) as usize
}

#[inline(always)]
pub fn sbx(i: Instr) -> i32 {
    ((i >> 14) & 0x3ffff) as i32 - 0x1ffff
}

#[inline(always)]
pub fn rk_val(i: Instr, which: u32) -> usize {
    if which == 0 { b(i) } else { c(i) }
}

pub fn encode(op: Op, a: usize, b: usize, c: usize) -> Instr {
    (op as u32) | ((a as u32) << 6) | ((b as u32) << 14) | ((c as u32) << 23)
}

pub fn encode_ax(op: Op, ax: usize) -> Instr {
    (op as u32) | ((ax as u32) << 6)
}

pub fn encode_sbx(op: Op, a: usize, sbx: i32) -> Instr {
    // sbx is biased by 0x1ffff (18-bit signed range -131071..=131071)
    (op as u32) | ((a as u32) << 6) | (((sbx + 0x1ffff) as u32) << 14)
}

pub fn k_index(v: usize) -> usize {
    v | (RK_FLAG as usize)
}
