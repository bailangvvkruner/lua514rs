//! Interpreter core: register-based dispatch loop with explicit call frames.
//!
//! Stack discipline (critical invariants):
//! - One contiguous `Vec<Value>` per thread. Frame `base` = index of reg 0.
//! - `Call` A/B/C semantics are PUC-exact: func at R[A], args R[A+1..A+B]
//!   (B=0 → to top), results written back at R[A..A+C-1] (C=0 → multret).
//!   The dispatch stashes (A, C) into a thread-local BEFORE any nested call
//!   so `call_value_dispatch` can release the callee frame correctly.
//! - `finish_frame` pops the callee and writes results into the *caller's*
//!   slots recorded in the callee frame (`old_top` = func slot index,
//!   `nresults` = wanted count, negative = multret).
//! - Stack growth: `ensure_stack` resizes before writes that may exceed
//!   len; register reads always go through the base pointer captured at
//!   loop head and re-fetched after any call that may grow the Vec.
//! - Upvalues: open upvalues point at stack slots; every stack resize
//!   (ensure_stack / push in calls) closes or relocates them via `close_upvalues`
//!   semantics: we *close* upvalues at/above the new base on resize so the
//!   old pointers never dangle. This is slightly conservative (may close
//!   earlier than PUC) but always correct.
//! - Errors: `Result<_, Value>` unwinding to the nearest protected call.
//!   Coroutine death with error transfers the error object through CoSync.
//! - threading: exactly one Lua thread executes at a time (token handoff),
//!   so the raw-pointer heap needs no locks.

use crate::object::*;
use crate::opcode::*;
use crate::state::State;
use crate::value::*;
use std::cell::Cell;

pub struct CallFrame {
    pub closure: *mut u8, // LuaClosure ptr (null for chunk main)
    pub proto: *mut Proto,
    pub code: *const Instr,
    pub code_len: usize,
    pub consts: *const Value,
    pub consts_len: usize,
    pub upvals: *const *mut UpVal,
    pub upvals_len: usize,
    pub base: usize,
    pub pc: usize,
    pub nresults: i32, // wanted results in caller; -1 = multret
    pub is_c: bool,
    pub is_main_chunk: bool,
    pub old_top: usize, // caller func-slot index (for finish_frame writeback)
    pub func_slot: usize,
    pub line: i32,
    /// nargs actually pushed by the caller (for Vararg); set at call setup.
    pub nargs: usize,
    /// logical top (absolute stack index) for multret producers/consumers
    pub top: usize,
    pub max_stack: usize,
    pub jit_done: bool,
}

thread_local! {
    static LAST_CALL: Cell<(usize, usize)> = Cell::new((0, 0));
    static API_WIN: Cell<(usize, usize)> = Cell::new((0, 0));
}

pub fn stash_call(a: usize, c: usize) { LAST_CALL.with(|v| v.set((a, c))); }
pub fn take_call() -> (usize, usize) { LAST_CALL.with(|v| v.get()) }
pub fn set_api_win(b: usize, n: usize) { API_WIN.with(|v| v.set((b, n))); }
pub fn api_win() -> (usize, usize) { API_WIN.with(|v| v.get()) }

pub type VmResult<T> = Result<T, Value>;

// ---------------- frame setup ----------------

fn make_frame(_st: &State, closure_val: Value, fp: *mut LuaClosure, base: usize, nresults: i32, nargs: usize, func_slot: usize) -> CallFrame {
    let proto = unsafe { (*fp).proto };
    let _ = _st;
    let _ = closure_val;
    CallFrame {
        closure: fp as *mut u8,
        proto,
        code: unsafe { (*proto).code.as_ptr() },
        code_len: unsafe { (*proto).code.len() },
        consts: unsafe { (*proto).constants.as_ptr() },
        consts_len: unsafe { (*proto).constants.len() },
        upvals: unsafe { (*fp).upvals.as_ptr() },
        upvals_len: unsafe { (*fp).upvals.len() },
        base,
        pc: 0,
        nresults,
        is_c: false,
        is_main_chunk: false,
        old_top: func_slot,
        func_slot,
        line: 0,
        nargs,
        top: base + unsafe { (*proto).max_stack },
        max_stack: unsafe { (*proto).max_stack },
        jit_done: false,
    }
}

/// Relocate open upvalues that point into a thread stack buffer after it
/// was reallocated (old_ptr -> new_ptr). Closed upvalues point at their own
/// closed_value slot and are left untouched.
fn relocate_upvals(th: *mut Thread, old_ptr: usize, old_len: usize, new_ptr: usize) {
    if old_ptr == new_ptr {
        return;
    }
    let old_end = old_ptr + old_len * 8;
    unsafe {
        let mut uv = (*th).open_head;
        while !uv.is_null() {
            let vp = (*uv).value_ptr as usize;
            if vp >= old_ptr && vp < old_end {
                let off = vp - old_ptr;
                (*uv).value_ptr = (new_ptr + off) as *mut Value;
            }
            uv = (*uv).next_open;
        }
    }
}

/// Ensure backing capacity without changing stack.len().
pub fn reserve_stack(th: *mut Thread, need_cap: usize) {
    unsafe {
        let stk = &mut (*th).stack;
        if stk.capacity() < need_cap {
            let old_ptr = stk.as_ptr() as usize;
            let old_len = stk.len();
            stk.reserve(need_cap.saturating_sub(stk.len()));
            let new_ptr = stk.as_ptr() as usize;
            relocate_upvals(th, old_ptr, old_len, new_ptr);
        }
    }
}

/// Ensure stack.len() >= need (resize fills with NIL), preserving upvalues.
pub fn grow_stack(th: *mut Thread, need: usize) {
    unsafe {
        let stk = &mut (*th).stack;
        if stk.capacity() < need {
            let old_ptr = stk.as_ptr() as usize;
            let old_len = stk.len();
            stk.reserve(need.saturating_sub(stk.len()));
            let new_ptr = stk.as_ptr() as usize;
            relocate_upvals(th, old_ptr, old_len, new_ptr);
        }
        if stk.len() < need {
            stk.resize(need, NIL);
        }
    }
}

#[inline]
fn ensure_stack(_st: &mut State, th: *mut Thread, need: usize) {
    grow_stack(th, need);
}

// ---------------- value helpers ----------------

#[inline]
pub fn get_global_value(_st: &State, g: *mut Table, key: Value) -> Value {
    let t = unsafe { &*g };
    if is_zero_number(key) { return t.zero_val; }
    if let Some(i) = is_integer_number(key) {
        if let Some(v) = t.array_get(i) {
            if v != NIL {
                return v;
            }
        }
    }
    t.hash_get(key).unwrap_or(NIL)
}

pub fn set_global_for(_st: &mut State, gv: Value, key: Value, val: Value) {
    let t = obj_ptr::<Table>(gv);
    unsafe {
        if is_zero_number(key) { (*t).set_zero(val); return; }
        if let Some(i) = is_integer_number(key) {
            if (*t).array_set(i, val) {
                return;
            }
        }
        (*t).hash_set(key, val);
        (*t).check_hash_load();
    }
}

pub fn find_metamethod(st: &State, a: Value, name: &str) -> Option<Value> {
    let mt = get_metatable(st, a);
    if mt == NIL {
        return None;
    }
    let v = table_raw_get_named(st, mt, name.as_bytes());
    if v == NIL { None } else { Some(v) }
}

pub fn get_metatable(st: &State, a: Value) -> Value {
    match tag_of(a) {
        TAG_TABLE => unsafe { (*(obj_ptr::<Table>(a))).metatable },
        TAG_USERDATA => {
            let mt = unsafe { (*(obj_ptr::<UserData>(a))).env };
            if mt != NIL { return mt; }
            st.mt_userdata
        }
        TAG_THREAD => {
            let mt = unsafe { (*(obj_ptr::<Thread>(a))).env };
            if mt != NIL { return mt; }
            st.mt_thread
        }
        TAG_STRING => {
            // registry["__string_mt"]
            let reg = make_table(st.registry as *mut u8);
            // key: interned "__string_mt" — avoid alloc by looking up the
            // interned pointer directly.
            if let Some(&s) = st.interned.get(b"__string_mt".as_slice()) {
                return table_raw_get_val(reg, make_string(s as *mut u8));
            }
            NIL
        }
        _ => NIL,
    }
}

pub fn table_raw_get_named(st: &State, tbl: Value, name: &[u8]) -> Value {

    if tag_of(tbl) != TAG_TABLE {
        return NIL;
    }
    if let Some(&s) = st.interned.get(name) {
        let kv = make_string(s as *mut u8);
        return table_raw_get_val(tbl, kv);
    }
    NIL
}

#[inline]
pub fn table_raw_get_val(tbl: Value, key: Value) -> Value {
    if tag_of(tbl) != TAG_TABLE {
        return NIL;
    }
    let t = obj_ptr::<Table>(tbl);
    unsafe {
        if is_zero_number(key) { return (*t).zero_val; }
        let x = if !is_tagged(key) { f64::from_bits(key) } else { as_number(key).unwrap_or(f64::NAN) };
        let ti = x as i64;
        if ti as f64 == x && ti >= 1 && (ti as usize) <= (*t).array_len() {
            let v = *(*t).array_ptr().add((ti - 1) as usize);
            if v != NIL {
                return v;
            }
        } else if is_integer_number(key).is_some() {
            if let Some(v) = (*t).array_get(x as i64) {
                if v != NIL {
                    return v;
                }
            }
        }
        (*t).hash_get(key).unwrap_or(NIL)
    }
}

#[inline]
pub fn table_raw_set(st: &mut State, tbl: Value, key: Value, val: Value) {
    let t = obj_ptr::<Table>(tbl);
    unsafe {
        if is_zero_number(key) { (*t).set_zero(val); return; }
        let x = if !is_tagged(key) { f64::from_bits(key) } else { as_number(key).unwrap_or(f64::NAN) };
        let ti = x as i64;
        if ti as f64 == x && ti >= 1 && (ti as usize) <= (*t).array_len() {
            *(*t).array_mut_ptr().add((ti - 1) as usize) = val;
            return;
        }
        if let Some(i) = is_integer_number(key) {
            if (*t).array_set(i, val) {
                return;
            }
        }
        (*t).hash_set(key, val);
        (*t).check_hash_load();
    }
    st.alloc_counter += 1;
}

pub fn table_raw_set_named(st: &mut State, tbl: Value, name: &[u8], val: Value) {
    let key = st.new_string(name);
    st.roots.push(key);
    table_raw_set(st, tbl, key, val);
    st.roots.pop();
}

pub fn table_raw_get_named_pub(st: &State, tbl: Value, name: &[u8]) -> Value {
    table_raw_get_named(st, tbl, name)
}

pub fn table_raw_get_str(st: &State, tbl: Value, name: &[u8]) -> Value {
    table_raw_get_named(st, tbl, name)
}


pub fn table_index(st: &mut State, tbl: Value, key: Value, protect: &mut Vec<Value>) -> VmResult<Value> {
    let mut cur = tbl;
    for _ in 0..100 {
        if tag_of(cur) == TAG_TABLE {
            let v = table_raw_get_val(cur, key);
            if v != NIL {
                return Ok(v);
            }
        }
        let idx = find_metamethod_named(st, cur, b"__index");
        match idx {
            None => return Ok(NIL),
            Some(f) => {
                if tag_of(f) == TAG_TABLE {
                    let v = table_raw_get_val(f, key);
                    if v != NIL {
                        return Ok(v);
                    }
                    cur = f;
                    continue;
                }
                protect.push(cur);
                protect.push(key);
                protect.push(f);
                let r = call_value_inner(st, f, vec![cur, key]);
                protect.pop(); protect.pop(); protect.pop();
                return r.map(|v| v.into_iter().next().unwrap_or(NIL));
            }
        }
    }
    Err(err_string(st, "'__index' chain too long; possible loop"))
}

fn find_metamethod_named(st: &State, a: Value, name: &[u8]) -> Option<Value> {
    let mt = get_metatable(st, a);
    if mt == NIL {
        return None;
    }
    let v = table_raw_get_named(st, mt, name);
    if v == NIL { None } else { Some(v) }
}

pub fn table_newindex(st: &mut State, tbl: Value, key: Value, val: Value, protect: &mut Vec<Value>) -> VmResult<()> {
    let mut cur = tbl;
    for _ in 0..100 {
        if tag_of(cur) == TAG_TABLE && table_raw_get_val(cur, key) != NIL {
            table_raw_set(st, cur, key, val);
            return Ok(());
        }
        let ni = find_metamethod_named(st, cur, b"__newindex");
        match ni {
            None => {
                if tag_of(cur) == TAG_TABLE {
                    table_raw_set(st, cur, key, val);
                    return Ok(());
                }
                return Err(err_string(st, "attempt to index a non-table value"));
            }
            Some(f) => {
                if tag_of(f) == TAG_TABLE {
                    cur = f;
                    continue;
                }
                protect.push(cur);
                protect.push(key);
                protect.push(val);
                protect.push(f);
                let r = call_value_inner(st, f, vec![cur, key, val]);
                protect.pop(); protect.pop(); protect.pop(); protect.pop();
                return match r {
                    Ok(_) => Ok(()),
                    Err(e) => Err(e),
                };
            }
        }
    }
    Err(err_string(st, "'__newindex' chain too long; possible loop"))
}

pub fn err_string(st: &mut State, msg: &str) -> Value {
    st.new_string(msg.as_bytes())
}

pub fn type_error(st: &mut State, op: &str, v: Value) -> Value {
    let msg = format!("attempt to {} a {} value", op, type_name(v));
    st.new_string(msg.as_bytes())
}

pub fn arith_error(st: &mut State, v: Value) -> Value {
    let msg = format!("attempt to perform arithmetic on a {} value", type_name(v));
    st.new_string(msg.as_bytes())
}

pub fn parse_number_bytes(b: &[u8]) -> Option<f64> {
    let s = std::str::from_utf8(b).ok()?;
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (sign, rest) = if let Some(r) = s.strip_prefix('-') {
        (-1.0, r)
    } else if let Some(r) = s.strip_prefix('+') {
        (1.0, r)
    } else {
        (1.0, s)
    };
    if let Some(hex) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X")) {
        if let Ok(i) = i64::from_str_radix(hex, 16) {
            return Some(sign * i as f64);
        }
        // hex float not in 5.1.4
        return None;
    }
    s.parse::<f64>().ok()
}

pub fn to_number_coerce(st: &State, v: Value) -> Option<f64> {
    if let Some(x) = as_number(v) {
        return Some(x);
    }
    if tag_of(v) == TAG_STRING {
        return parse_number_bytes(st.str_bytes(v));
    }
    None
}

pub fn tostring_value(st: &State, v: Value) -> String {
    crate::tostring_display(st, v)
}

pub fn format_number_short(x: f64) -> String {
    if x.is_nan() {
        return "nan".to_string();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf".to_string() } else { "-inf".to_string() };
    }
    if x == 0.0 {
        return if x.is_sign_negative() { "-0".to_string() } else { "0".to_string() };
    }
    // PUC Lua 5.1 prints numbers through "%.14g" (glibc semantics).
    let sci = format!("{:.13e}", x);
    // sci looks like "[-]d.ddddddddddddddeX"
    let (mant, exp_s) = sci.split_once('e').unwrap();
    let exp: i32 = exp_s.parse().unwrap_or(0);
    let neg = mant.starts_with('-');
    let digits: String = mant.chars().filter(|c| c.is_ascii_digit()).collect();
    let trimmed = digits.trim_end_matches('0');
    let digits = if trimmed.is_empty() { "0" } else { trimmed };
    if exp >= -4 && exp < 14 {
        let mut out = String::new();
        if neg { out.push('-'); }
        if exp < 0 {
            out.push_str("0.");
            for _ in 0..(-exp - 1) { out.push('0'); }
            out.push_str(digits);
        } else {
            let ip = (exp + 1) as usize;
            if digits.len() <= ip {
                out.push_str(digits);
                for _ in 0..(ip - digits.len()) { out.push('0'); }
            } else {
                out.push_str(&digits[..ip]);
                out.push('.');
                out.push_str(&digits[ip..]);
            }
        }
        out
    } else {
        let mut out = String::new();
        if neg { out.push('-'); }
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        if exp < 0 {
            out.push('-');
        } else {
            out.push('+');
        }
        let ae = exp.abs();
        if ae < 10 {
            out.push('0');
            out.push_str(&ae.to_string());
        } else {
            out.push_str(&ae.to_string());
        }
        out
    }
}

// ---------------- calls ----------------

pub fn call_value(st: &mut State, f: Value, args: Vec<Value>) -> VmResult<Vec<Value>> {
    let before = st.roots.len();
    st.roots.push(f);
    for &a in &args {
        st.roots.push(a);
    }
    let r = call_value_inner(st, f, args);
    st.roots.truncate(before);
    r
}

/// Internal call that assumes f/args are already rooted by the caller.
/// This is the ONLY entry that must be used with pre-rooted values.
pub fn call_value_inner(st: &mut State, f: Value, args: Vec<Value>) -> VmResult<Vec<Value>> {
    match tag_of(f) {
        TAG_FUNCTION => {
            let p = payload(f) as *mut u8;
            let kind = unsafe { (*(p as *mut GcHeader)).kind };
            if kind == GcKind::CClosure {
                run_c_function(st, f, args)
            } else {
                run_lua_function(st, f, args)
            }
        }
        _ => {
            if let Some(call) = find_metamethod_named(st, f, b"__call") {
                let mut a2 = vec![f];
                a2.extend(args);
                st.roots.push(call);
                let r = call_value_inner(st, call, a2);
                st.roots.pop();
                return r;
            }
            Err(type_error(st, "call", f))
        }
    }
}

fn run_c_function(st: &mut State, f: Value, args: Vec<Value>) -> VmResult<Vec<Value>> {
    let th = st.current;
    let cc = payload(f) as *mut CClosure;
    let fname = unsafe { (*cc).f };
    let base_old = unsafe { (*th).stack.len() };
    reserve_stack(th, base_old + args.len() + 1);
    for &a in &args {
        unsafe { (*th).stack.push(a); }
    }
    let (ob, on) = crate::api::api_window();
    crate::api::set_api_window(base_old, args.len());
    st.reserved[0] = f;
    let nret = unsafe { fname(st as *mut State) };
    st.reserved[0] = NIL;
    crate::api::set_api_window(ob, on);
    if nret < 0 {
        // error: last_error holds the object
        let e = st.last_error;
        if e == NIL {
            let e2 = st.new_string(b"error");
            unsafe { (*th).stack.truncate(base_old); }
            return Err(e2);
        }
        st.last_error = NIL;
        unsafe { (*th).stack.truncate(base_old); }
        return Err(e);
    }
    let stk = unsafe { &mut (*th).stack };
    let mut out = Vec::new();
    if nret > 0 {
        let start = stk.len() - (nret as usize);
        out.extend_from_slice(&stk[start..]);
        stk.truncate(start);
    }
    stk.truncate(base_old);
    Ok(out)
}

pub fn call_value_inner_pub(st: &mut State, f: Value, args: Vec<Value>) -> VmResult<Vec<Value>> {
    call_value_inner(st, f, args)
}

fn run_lua_function(st: &mut State, f: Value, args: Vec<Value>) -> VmResult<Vec<Value>> {
    let th = st.current;
    let fp = payload(f) as *mut LuaClosure;
    let proto = unsafe { (*fp).proto };
    let fb = unsafe { (*th).stack.len() };
    reserve_stack(th, fb + 1 + args.len() + unsafe { (*proto).max_stack });
    unsafe {
        (*th).stack.push(f);
        for &a in &args {
            (*th).stack.push(a);
        }
    }
    let frame = make_frame(st, f, fp, fb + 1, -1, args.len(), fb);
    ensure_stack(st, th, fb + 1 + unsafe { (*proto).max_stack });
    let mut frames = vec![frame];
    let r = run_loop(st, &mut frames);
    unsafe {
        (*th).stack.truncate(fb);
    }
    r
}

/// Resume a deoptimized Lua callee frame at `pc` on the existing thread stack.
/// Used when JIT-compiled callee returns rc=0 (deopt) to a JIT caller.
pub fn resume_lua_frame(
    st: &mut State,
    th: *mut Thread,
    clp: *mut LuaClosure,
    base: usize,
    pc: usize,
) -> VmResult<Vec<Value>> {
    let proto = unsafe { (*clp).proto };
    ensure_stack(st, th, base + unsafe { (*proto).max_stack });
    let func_slot = base.saturating_sub(1);
    let mut fr = make_frame(st, NIL, clp, base, -1, unsafe { (*proto).param_count }, func_slot);
    fr.pc = pc.min(fr.code_len);
    fr.jit_done = true;
    let mut frames = vec![fr];
    let r = run_loop(st, &mut frames);
    if r.is_err() {
        close_upvalues(st, th, base);
    }
    r
}

pub fn protected_call(st: &mut State, f: Value, args: Vec<Value>) -> Result<Vec<Value>, Value> {
    st.roots.push(f);
    for &a in &args {
        st.roots.push(a);
    }
    let saved = st.roots.len();
    let r = call_value_inner(st, f, args);
    st.roots.truncate(saved);
    match r {
        Ok(v) => Ok(v),
        Err(e) => {
            st.last_error = e;
            Err(e)
        }
    }
}

// ---------------- the loop ----------------

enum LoopFlow {
    Returned(Vec<Value>),
    Continue,
}

fn finish_frame(st: &mut State, th: *mut Thread, frames: &mut Vec<CallFrame>, results: Vec<Value>) -> VmResult<LoopFlow> {
    let fr = frames.pop().unwrap();
    if frames.is_empty() {
        close_upvalues(st, th, fr.base);
        return Ok(LoopFlow::Returned(results));
    }
    // close callee upvalues above its base (slots being discarded)
    close_upvalues(st, th, fr.base);
    let stk = unsafe { &mut (*th).stack };
    let func_slot = fr.func_slot;
    let want = fr.nresults;
    let n = if want < 0 { results.len() } else { want as usize };
    for i in 0..n {
        let v = results.get(i).copied().unwrap_or(NIL);
        let idx = func_slot + i;
        if idx >= stk.len() {
            stk.push(v);
        } else {
            stk[idx] = v;
        }
    }
    // truncate stack to func_slot + n (multret keeps exactly n)
    let end = func_slot + n;
    if stk.len() > end {
        // preserve frames' registers below func_slot (caller frame) — only
        // truncate slots at/above end; caller regs are below func_slot.
        stk.truncate(end);
    }
    if want < 0 {
        if let Some(caller) = frames.last_mut() {
            caller.top = func_slot + n;
        }
    }
    Ok(LoopFlow::Continue)
}

pub fn run_loop(st: &mut State, frames: &mut Vec<CallFrame>) -> VmResult<Vec<Value>> {
    let th = st.current;
    let mut protect: Vec<Value> = Vec::new();
    'outer: loop {
        if frames.is_empty() {
            return Ok(Vec::new());
        }
        let fi = frames.len() - 1;
        // ensure stack for this frame
        {
            let need = frames[fi].base + unsafe { (*frames[fi].proto).max_stack };
            ensure_stack(st, th, need);
            // refresh possibly reallocated stack ptr below via stk_ptr each iteration
        }
        if !frames[fi].is_c && frames[fi].pc == 0 && !frames[fi].jit_done {
            frames[fi].jit_done = true;
            let jres = crate::jit::try_run_frame(st, th, &mut frames[fi]);
            match jres {
                crate::jit::JitRunResult::Returned(vals) => {
                    let flow = finish_frame(st, th, frames, vals)?;
                    match flow {
                        LoopFlow::Returned(rs) => return Ok(rs),
                        LoopFlow::Continue => continue 'outer,
                    }
                }
                crate::jit::JitRunResult::Deopt(_) => {}
                crate::jit::JitRunResult::Error(e) => return Err(e),
            }
        }
        'inner: loop {
            unsafe {
            let fr: *mut CallFrame = &mut frames[fi] as *mut CallFrame;
            if (*fr).pc >= (*fr).code_len {
                let flow = finish_frame(st, th, frames, Vec::new())?;
                match flow {
                    LoopFlow::Returned(rs) => return Ok(rs),
                    LoopFlow::Continue => break 'inner,
                }
            }
            if frames.len() != fi + 1 {
                break 'inner;
            }
            let ins = unsafe { *(*fr).code.add((*fr).pc) };
            (*fr).pc += 1;
            let op = opcode(ins);
            let a = a_(ins);
            let b = b_(ins);
            let c = c_(ins);
            let base = (*fr).base;
            // note: stk may realloc on nested calls; never cache across a call
            macro_rules! getreg {
                ($r:expr) => {{
                    unsafe { *((*th).stack.as_ptr().add(base + $r)) }
                }};
            }
            macro_rules! setreg {
                ($r:expr, $v:expr) => {{
                    unsafe { *((*th).stack.as_mut_ptr().add(base + $r)) = $v; }
                }};
            }
            macro_rules! rk {
                ($x:expr) => {{
                    let xv = $x as usize;
                    if xv & 0x100 != 0 {
                        unsafe { *(*fr).consts.add(xv & 0xff) }
                    } else {
                        getreg!(xv)
                    }
                }};
            }

            match op {
                Op::Move => setreg!(a, getreg!(b)),
                Op::LoadK => {
                    let v = unsafe { *(*fr).consts.add(bx_(ins)) };
                    setreg!(a, v);
                }
                Op::LoadBool => {
                    setreg!(a, if b != 0 { TRUE } else { FALSE });
                    if c != 0 {
                        (*fr).pc += 1;
                    }
                }
                Op::LoadNil => {
                    for i in 0..=b {
                        setreg!(a + i, NIL);
                    }
                }
                Op::GetUpVal => {
                    let uv = unsafe { *(*fr).upvals.add(b) };
                    setreg!(a, unsafe { *(*uv).value_ptr });
                }
                Op::SetUpVal => {
                    let uv = unsafe { *(*fr).upvals.add(b) };
                    unsafe { *(*uv).value_ptr = getreg!(a); }
                }
                Op::GetGlobal => {
                    let key = unsafe { *(*fr).consts.add(bx_(ins)) };
                    let gv = env_of(st, th, unsafe { &*fr });
                    let v = get_global_value(st, obj_ptr::<Table>(gv), key);
                    if v == NIL {
                        let r = table_index(st, gv, key, &mut protect);
                        setreg!(a, r?);
                    } else {
                        setreg!(a, v);
                    }
                }
                Op::SetGlobal => {
                    let key = unsafe { *(*fr).consts.add(bx_(ins)) };
                    let v = getreg!(a);
                    let gv = env_of(st, th, unsafe { &*fr });
                    protect.push(key);
                    protect.push(v);
                    protect.push(gv);
                    let ex = table_raw_get_val(gv, key);
                    if ex == NIL && find_metamethod_named(st, gv, b"__newindex").is_some() {
                        table_newindex(st, gv, key, v, &mut protect)?;
                    } else {
                        set_global_for(st, gv, key, v);
                    }
                    protect.pop(); protect.pop(); protect.pop();
                }
                Op::GetTable => {
                    let tbl = getreg!(b);
                    let key = rk!(c);
                    let v = table_index(st, tbl, key, &mut protect)?;
                    setreg!(a, v);
                }
                Op::GetTableRK => {
                    let tbl = getreg!(b);
                    let key = rk!(c);
                    if tag_of(tbl) == TAG_TABLE && unsafe { (*obj_ptr::<Table>(tbl)).metatable == NIL } {
                        let v = table_raw_get_val(tbl, key);
                        setreg!(a, v);
                    } else {
                        let v = get_raw_or_index(st, tbl, key, &mut protect)?;
                        setreg!(a, v);
                    }
                }
                Op::SetTableRK | Op::SetTable => {
                    let tbl = getreg!(a);
                    let key = rk!(b);
                    let val = rk!(c);
                    if tag_of(tbl) == TAG_TABLE && unsafe { (*obj_ptr::<Table>(tbl)).metatable == NIL } {
                        table_raw_set(st, tbl, key, val);
                    } else {
                        protect.push(tbl); protect.push(key); protect.push(val);
                        set_table_maybe_meta(st, tbl, key, val, &mut protect)?;
                        protect.pop(); protect.pop(); protect.pop();
                    }
                }
                Op::GetTableUp => {
                    let uv = unsafe { *(*fr).upvals.add(b) };
                    let tbl = unsafe { *(*uv).value_ptr };
                    let key = rk!(c);
                    let v = table_index(st, tbl, key, &mut protect)?;
                    setreg!(a, v);
                }
                Op::SetTableUp => {
                    let uv = unsafe { *(*fr).upvals.add(a) };
                    let tbl = unsafe { *(*uv).value_ptr };
                    let key = rk!(b);
                    let val = rk!(c);
                    protect.push(tbl); protect.push(key); protect.push(val);
                    let r = set_table_maybe_meta(st, tbl, key, val, &mut protect);
                    protect.pop(); protect.pop(); protect.pop();
                    r?;
                }
                Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod | Op::Pow => {
                    let x = rk!(b);
                    let y = rk!(c);
                    let r = if !is_tagged(x) && !is_tagged(y) {
                        let a0 = f64::from_bits(x);
                        let b0 = f64::from_bits(y);
                        let z = match op {
                            Op::Add => a0 + b0,
                            Op::Sub => a0 - b0,
                            Op::Mul => a0 * b0,
                            Op::Div => a0 / b0,
                            Op::Mod => if b0 == 0.0 { f64::NAN } else { a0 - (a0 / b0).floor() * b0 },
                            _ => a0.powf(b0),
                        };
                        make_number(z)
                    } else {
                        arith_op(st, op, x, y, &mut protect)?
                    };
                    setreg!(a, r);
                }
                Op::Unm => {
                    let x = getreg!(b);
                    let r = if !is_tagged(x) {
                        make_number(-f64::from_bits(x))
                    } else {
                        arith_op(st, Op::Unm, x, make_number(0.0), &mut protect)?
                    };
                    setreg!(a, r);
                }
                Op::Not => {
                    let x = getreg!(b);
                    setreg!(a, if as_bool(x) { FALSE } else { TRUE });
                }
                Op::Len => {
                    let x = getreg!(b);
                    let r = len_op(st, x, &mut protect)?;
                    setreg!(a, r);
                }
                Op::Concat => {
                    let parts: Vec<Value> = vec![getreg!(b), getreg!(c)];
                    let r = concat_op(st, &parts, &mut protect)?;
                    setreg!(a, r);
                }
                Op::Jmp => {
                    (*fr).pc = ((*fr).pc as i32 + sbx_(ins)) as usize;
                }
                Op::Eq => {
                    let x = rk!(b);
                    let y = rk!(c);
                    let tru = if !is_tagged(x) && !is_tagged(y) {
                        f64::from_bits(x) == f64::from_bits(y)
                    } else if x == y {
                        !is_number(x)
                    } else {
                        values_equal(st, x, y, &mut protect)?
                    };
                    if tru != (a != 0) {
                        (*fr).pc += 1;
                    }
                }
                Op::Lt => {
                    let x = rk!(b);
                    let y = rk!(c);
                    let tru = if !is_tagged(x) && !is_tagged(y) {
                        f64::from_bits(x) < f64::from_bits(y)
                    } else {
                        less_than(st, x, y, &mut protect)?
                    };
                    if tru != (a != 0) {
                        (*fr).pc += 1;
                    }
                }
                Op::Le => {
                    let x = rk!(b);
                    let y = rk!(c);
                    let tru = if !is_tagged(x) && !is_tagged(y) {
                        f64::from_bits(x) <= f64::from_bits(y)
                    } else {
                        less_eq(st, x, y, &mut protect)?
                    };
                    if tru != (a != 0) {
                        (*fr).pc += 1;
                    }
                }
                Op::Test => {
                    let x = getreg!(a);
                    if as_bool(x) != (c != 0) {
                        (*fr).pc += 1;
                    }
                }
                Op::TestSet => {
                    let x = getreg!(b);
                    if as_bool(x) != (c != 0) {
                        (*fr).pc += 1;
                    } else {
                        setreg!(a, x);
                    }
                }
                Op::Call => {
                    stash_call(a, c);
                    let nargs_real = if b == 0 {
                        (*fr).top.saturating_sub(base + a + 1)
                    } else {
                        b - 1
                    };
                    let fval = getreg!(a);
                    protect.push(fval);
                    for i in 0..nargs_real {
                        protect.push(getreg!(a + 1 + i));
                    }
                    let saved_pc = (*fr).pc;
                    // tail-call check handled in dispatch (not here)
                    let outcome = call_dispatch(st, th, frames, fi, fval, nargs_real, false);
                    for _ in 0..(nargs_real + 1) {
                        protect.pop();
                    }
                    match outcome {
                        CallOutcome::Results(vals) => {
                            let want = if c == 0 { vals.len() } else { c - 1 };
                            for i in 0..want {
                                let v = vals.get(i).copied().unwrap_or(NIL);
                                setreg!(a + i, v);
                            }
                            if c == 0 {
                                (*fr).top = base + a + want;
                            }
                            (*fr).pc = saved_pc;
                        }
                        CallOutcome::Pushed => {
                            break 'inner;
                        }
                        CallOutcome::Error(e) => return Err(e),
                    }
                }
                Op::TailCall => {
                    stash_call(a, c);
                    let nargs_real = if b == 0 {
                        (*fr).top.saturating_sub(base + a + 1)
                    } else {
                        b - 1
                    };
                    let fval = getreg!(a);
                    let mut args: Vec<Value> = Vec::with_capacity(nargs_real);
                    for i in 0..nargs_real {
                        args.push(getreg!(a + 1 + i));
                    }
                    protect.push(fval);
                    for &x in &args {
                        protect.push(x);
                    }
                    // close upvalues of current frame before replacing it
                    close_upvalues(st, th, base);
                    let outcome = call_dispatch_tail(st, th, frames, fi, fval, args);
                    for _ in 0..(nargs_real + 1) {
                        protect.pop();
                    }
                    match outcome {
                        CallOutcome::Results(vals) => {
                            let flow = finish_frame(st, th, frames, vals)?;
                            match flow {
                                LoopFlow::Returned(rs) => return Ok(rs),
                                LoopFlow::Continue => break 'inner,
                            }
                        }
                        CallOutcome::Pushed => {
                            break 'inner;
                        }
                        CallOutcome::Error(e) => return Err(e),
                    }
                }
                Op::Return => {
                    let n = if b == 0 {
                        (*fr).top.saturating_sub(base + a)
                    } else {
                        b - 1
                    };
                    let mut vals: Vec<Value> = Vec::with_capacity(n);
                    for i in 0..n {
                        vals.push(getreg!(a + i));
                    }
                    close_upvalues(st, th, base);
                    let flow = finish_frame(st, th, frames, vals)?;
                    match flow {
                        LoopFlow::Returned(rs) => return Ok(rs),
                        LoopFlow::Continue => break 'inner,
                    }
                }
                Op::ForPrep => {
                    // Layout [init, limit, step, index, var]. B = signed jump
                    // (relative to this instruction) to just past ForLoop.
                    let init = getreg!(a);
                    let limit = getreg!(a + 1);
                    let step = getreg!(a + 2);
                    let initn = to_number_coerce(st, init).unwrap_or(f64::NAN);
                    let limitn = to_number_coerce(st, limit).unwrap_or(f64::NAN);
                    let stepn = to_number_coerce(st, step).unwrap_or(f64::NAN);
                    if initn.is_nan() || limitn.is_nan() || stepn.is_nan() {
                        return Err(err_string(st, "'for' initial value must be a number"));
                    }
                    let skip = if 0.0 < stepn { initn > limitn } else { initn < limitn };
                    setreg!(a + 3, init);
                    setreg!(a + 4, init);
                    if skip {
                        (*fr).pc = ((*fr).pc as i32 - 1 + b as i32) as usize;
                    }
                }
                Op::ForLoop => {
                    let step = getreg!(a + 2);
                    let idx_old = getreg!(a + 3);
                    if !is_tagged(step) && !is_tagged(idx_old) {
                        let sn = f64::from_bits(step);
                        let in0 = f64::from_bits(idx_old);
                        let idxn = in0 + sn;
                        let idx = make_number(idxn);
                        setreg!(a + 3, idx);
                        setreg!(a + 4, idx);
                        let limit = getreg!(a + 1);
                        let limitn = if !is_tagged(limit) { Some(f64::from_bits(limit)) } else { to_number_coerce(st, limit) }.unwrap_or(f64::NAN);
                        let cont = if sn >= 0.0 { idxn <= limitn } else { idxn >= limitn };
                        if !cont {
                            (*fr).pc += 1;
                        }
                    } else {
                        let idx = arith_op(st, Op::Add, idx_old, step, &mut protect)?;
                        setreg!(a + 3, idx);
                        setreg!(a + 4, idx);
                        let limit = getreg!(a + 1);
                        let stepn = to_number_coerce(st, step).unwrap_or(0.0);
                        let idxn = to_number_coerce(st, idx).unwrap_or(f64::NAN);
                        let limitn = to_number_coerce(st, limit).unwrap_or(f64::NAN);
                        let cont = if stepn >= 0.0 { idxn <= limitn } else { idxn >= limitn };
                        if !cont {
                            (*fr).pc += 1;
                        }
                    }
                }
                Op::ForLoopStep1 => {
                    let idx_old = getreg!(a + 3);
                    let idxn = to_number_coerce(st, idx_old).unwrap_or(f64::NAN) + 1.0;
                    let idx = make_number(idxn);
                    setreg!(a + 3, idx);
                    setreg!(a + 4, idx);
                    let limitn = to_number_coerce(st, getreg!(a + 1)).unwrap_or(f64::NAN);
                    if !(idxn <= limitn) {
                        (*fr).pc += 1;
                    }
                }
                Op::TForCall => {
                    let iter = getreg!(a);
                    let state = getreg!(a + 1);
                    let ctl = getreg!(a + 2);
                    protect.push(iter); protect.push(state); protect.push(ctl);
                    let results = call_value_inner(st, iter, vec![state, ctl])?;
                    protect.pop(); protect.pop(); protect.pop();
                    for i in 0..c {
                        let v = results.get(i).copied().unwrap_or(NIL);
                        setreg!(b + i, v);
                    }
                    let ctlv = results.first().copied().unwrap_or(NIL);
                    setreg!(a + 2, ctlv);
                }
                Op::TForLoop => {}
                Op::Closure => {
                    // Compiler encodes Bx = (proto_index<<18)|A? No: ABx encoding
                    // is opcode|Ax<<6 where Ax=(proto_index). But A must be
                    // the target register. We use a dedicated layout: the
                    // compiler emits Closure with A=target reg and B-field
                    // (9 bits at 14) = low bits, C-field = high bits of the
                    // proto index. Reconstruct: idx = (c<<9)|b_lower9 where
                    // b_lower9 is B as stored. Since proto counts are small,
                    // idx = ((c_)<<9)|b_ of bits 14..23, i.e. bx_ without A.
                    // Simpler contract: compiler emits encode(op, A, lo9,
                    // hi9) with idx=lo9|(hi9<<9). Decode accordingly:
                    let proto_idx: usize = ((c as usize) << 9) | (b & 0x1ff);
                    let proto = unsafe {
                        let proto_ref = unsafe { &*(*fr).proto };
                        let pp = *proto_ref.protos.get(proto_idx).unwrap_or(&std::ptr::null_mut());
                        pp
                    };
                    let envv = {
                        let cl = (*fr).closure as *const LuaClosure;
                        if cl.is_null() { NIL } else { unsafe { (*cl).env } }
                    };
                    // root proto across allocation
                    st.roots.push(make_function(proto as *mut u8));
                    let cl = st.new_lua_closure_env(proto, envv);
                    st.roots.pop();
                    setreg!(a, cl);
                    let nup = unsafe { (*proto).upvals_info.len() };
                    let clp = payload(cl) as *mut LuaClosure;
                    for i in 0..nup {
                        let dins = unsafe { *(*fr).code.add((*fr).pc) };
                        (*fr).pc += 1;
                        let db = b_(dins);
                        let dc = c_(dins);
                        let uv = if db != 0 {
                            let slot_ptr = unsafe { (*th).stack.as_mut_ptr().add(base + dc) };
                            find_or_create_upval(st, th, slot_ptr)
                        } else {
                            unsafe { *(*fr).upvals.add(dc) }
                        };
                        unsafe { let ups = &mut (*clp).upvals; ups[i] = uv; }
                    }
                }
                Op::Close => {
                    close_upvalues(st, th, base + a);
                }
                Op::NewTable => {
                    let hsize = b;
                    let asize = c;
                    let t = st.new_table();
                    if asize > 0 || hsize > 0 {
                        let tp = obj_ptr::<Table>(t);
                        unsafe {
                            if asize > 0 {
                                (*tp).array_replace_vec(vec![NIL; asize]);
                            }
                            if hsize > 0 {
                                (*tp).hash_resize(hsize.next_power_of_two().max(8));
                            }
                        }
                    }
                    setreg!(a, t);
                }
                Op::SetList => {
                    let tbl = getreg!(a);
                    let count = if c == 0 {
                        (*fr).top.saturating_sub(base + a + 1)
                    } else {
                        c
                    };
                    let tp = obj_ptr::<Table>(tbl);
                    unsafe {
                        for i in 0..count {
                            let idx = (b + i) as i64;
                            let v = getreg!(a + 1 + i);
                            if !(*tp).array_set(idx, v) {
                                (*tp).hash_set(make_number(idx as f64), v);
                            }
                        }
                    }
                }
                Op::SetListEnd => {}
                Op::Vararg => {
                    let param_count = unsafe { (*(*fr).proto).param_count };
                    let cnt = if b == 0 {
                        (*fr).nargs.saturating_sub(param_count)
                    } else {
                        b
                    };
                    ensure_stack(st, th, base + a + cnt);
                    let mut tmp: Vec<Value> = Vec::with_capacity(cnt);
                    for i in 0..cnt {
                        tmp.push(getreg!(param_count + i));
                    }
                    for (i, v) in tmp.into_iter().enumerate() {
                        setreg!(a + i, v);
                    }
                    if b == 0 {
                        (*fr).top = base + a + cnt;
                    }
                }
                Op::Spread => {
                    let src = base + a;
                    let cnt = (*fr).top.saturating_sub(src);
                    ensure_stack(st, th, base + b + cnt);
                    let mut tmp: Vec<Value> = Vec::with_capacity(cnt);
                    for i in 0..cnt {
                        tmp.push(getreg!(a + i));
                    }
                    for (i, v) in tmp.into_iter().enumerate() {
                        setreg!(b + i, v);
                    }
                    (*fr).top = base + b + cnt;
                }
                Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr => {
                    let x = rk!(b);
                    let y = rk!(c);
                    let xi = to_number_coerce(st, x).unwrap_or(0.0) as i64;
                    let yi = to_number_coerce(st, y).unwrap_or(0.0) as i64;
                    let r = match op {
                        Op::BitAnd => xi & yi,
                        Op::BitOr => xi | yi,
                        Op::BitXor => xi ^ yi,
                        Op::Shl => xi << (yi & 63),
                        _ => xi >> (yi & 63),
                    };
                    setreg!(a, make_number(r as f64));
                }
                Op::BitNot => {
                    let x = getreg!(b);
                    let xi = to_number_coerce(st, x).unwrap_or(0.0) as i64;
                    setreg!(a, make_number((!xi) as f64));
                }
                Op::GetUpValName | Op::TFPrepUnused => {}
            }
            if st.gc_pending && st.gc_enabled && !st.in_gc {
                st.collect_garbage();
            }
            if st.hook_mask != 0 && st.hook_countdown > 0 {
                st.hook_countdown -= 1;
                if st.hook_countdown == 0 {
                    let hk = st.hook_fn;
                    if hk != NIL {
                        st.roots.push(hk);
                        let _ = call_value_inner(st, hk, vec![]);
                        st.roots.pop();
                    }
                    st.hook_countdown = st.hook_count;
                }
            }
        }
        }
    }
}

#[inline(always)]
fn a_(i: Instr) -> usize { ((i >> 6) & 0xff) as usize }
#[inline(always)]
fn b_(i: Instr) -> usize { ((i >> 14) & 0x1ff) as usize }
#[inline(always)]
fn c_(i: Instr) -> usize { ((i >> 23) & 0x1ff) as usize }
#[inline(always)]
fn bx_(i: Instr) -> usize { ((i >> 14) & 0x3ffff) as usize }
#[inline(always)]
fn sbx_(i: Instr) -> i32 { ((i >> 14) & 0x3ffff) as i32 - 0x1ffff }

#[inline]
fn stack_len(_st: &State, th: *mut Thread) -> usize {
    unsafe { (*th).stack.len() }
}

pub fn env_of_pub(st: &State, th: *mut Thread, fr: &CallFrame) -> Value {
    env_of(st, th, fr)
}
pub fn close_upvalues_pub(st: &mut State, th: *mut Thread, level: usize) {
    close_upvalues(st, th, level);
}
fn env_of(st: &State, _th: *mut Thread, fr: &CallFrame) -> Value {
    let cl = fr.closure as *const LuaClosure;
    unsafe {
        if cl.is_null() {
            return make_table(st.globals as *mut u8);
        }
        let e = (*cl).env;
        if e != NIL && tag_of(e) == TAG_TABLE {
            return e;
        }
    }
    make_table(st.globals as *mut u8)
}

fn get_raw_or_index(st: &mut State, tbl: Value, key: Value, protect: &mut Vec<Value>) -> VmResult<Value> {
    if tag_of(tbl) == TAG_TABLE {
        let v = table_raw_get_val(tbl, key);
        if v != NIL {
            return Ok(v);
        }
        if find_metamethod_named(st, tbl, b"__index").is_some() {
            return table_index(st, tbl, key, protect);
        }
        return Ok(NIL);
    }
    table_index(st, tbl, key, protect)
}

fn set_table_maybe_meta(st: &mut State, tbl: Value, key: Value, val: Value, protect: &mut Vec<Value>) -> VmResult<()> {
    if tag_of(tbl) == TAG_TABLE {
        if table_raw_get_val(tbl, key) != NIL || find_metamethod_named(st, tbl, b"__newindex").is_none() {
            table_raw_set(st, tbl, key, val);
            return Ok(());
        }
    }
    table_newindex(st, tbl, key, val, protect)
}

pub fn values_equal(st: &mut State, x: Value, y: Value, protect: &mut Vec<Value>) -> VmResult<bool> {
    if is_number(x) && is_number(y) {
        return Ok(as_number(x).unwrap() == as_number(y).unwrap());
    }
    if x == y {
        return Ok(true);
    }
    if tag_of(x) == tag_of(y) && (tag_of(x) == TAG_TABLE || tag_of(x) == TAG_USERDATA) {
        let mx = get_metatable(st, x);
        let my = get_metatable(st, y);
        if mx != NIL && mx == my {
            if let Some(eq) = find_metamethod_named(st, x, b"__eq") {
                protect.push(x); protect.push(y); protect.push(eq);
                let r = call_value_inner(st, eq, vec![x, y])?;
                protect.pop(); protect.pop(); protect.pop();
                return Ok(r.first().copied().map(as_bool).unwrap_or(false));
            }
        }
    }
    Ok(false)
}

pub fn less_than(st: &mut State, x: Value, y: Value, protect: &mut Vec<Value>) -> VmResult<bool> {
    if is_number(x) && is_number(y) {
        let a = as_number(x).unwrap();
        let b = as_number(y).unwrap();
        if a.is_nan() || b.is_nan() {
            return Ok(false);
        }
        return Ok(a < b);
    }
    if tag_of(x) == TAG_STRING && tag_of(y) == TAG_STRING {
        return Ok(st.str_bytes(x) < st.str_bytes(y));
    }
    if let Some(lt) = find_metamethod_named(st, x, b"__lt") {
        protect.push(x); protect.push(y); protect.push(lt);
        let r = call_value_inner(st, lt, vec![x, y])?;
        protect.pop(); protect.pop(); protect.pop();
        return Ok(r.first().copied().map(as_bool).unwrap_or(false));
    }
    Err(err_string(st, &format!("attempt to compare {} with {}", type_name(x), type_name(y))))
}

pub fn less_eq(st: &mut State, x: Value, y: Value, protect: &mut Vec<Value>) -> VmResult<bool> {
    if is_number(x) && is_number(y) {
        let a = as_number(x).unwrap();
        let b = as_number(y).unwrap();
        if a.is_nan() || b.is_nan() {
            return Ok(false);
        }
        return Ok(a <= b);
    }
    if tag_of(x) == TAG_STRING && tag_of(y) == TAG_STRING {
        return Ok(st.str_bytes(x) <= st.str_bytes(y));
    }
    if let Some(le) = find_metamethod_named(st, x, b"__le") {
        protect.push(x); protect.push(y); protect.push(le);
        let r = call_value_inner(st, le, vec![x, y])?;
        protect.pop(); protect.pop(); protect.pop();
        return Ok(r.first().copied().map(as_bool).unwrap_or(false));
    }
    if let Some(lt) = find_metamethod_named(st, x, b"__lt") {
        protect.push(x); protect.push(y); protect.push(lt);
        let r = call_value_inner(st, lt, vec![y, x])?;
        protect.pop(); protect.pop(); protect.pop();
        return Ok(!r.first().copied().map(as_bool).unwrap_or(false));
    }
    Err(err_string(st, &format!("attempt to compare {} with {}", type_name(x), type_name(y))))
}

pub fn arith_op(st: &mut State, op: Op, x: Value, y: Value, protect: &mut Vec<Value>) -> VmResult<Value> {
    if op == Op::Unm {
        if let Some(a) = to_number_coerce(st, x) {
            return Ok(make_number(-a));
        }
        if let Some(f) = find_metamethod_named(st, x, b"__unm") {
            protect.push(x); protect.push(f);
            let r = call_value_inner(st, f, vec![x])?;
            protect.pop(); protect.pop();
            return Ok(r.into_iter().next().unwrap_or(NIL));
        }
        return Err(arith_error(st, x));
    }
    let xa = to_number_coerce(st, x);
    let ya = to_number_coerce(st, y);
    if let (Some(a), Some(b)) = (xa, ya) {
        let r = match op {
            Op::Add => a + b,
            Op::Sub => a - b,
            Op::Mul => a * b,
            Op::Div => a / b,
            Op::Mod => {
                if b == 0.0 { f64::NAN } else { a - (a / b).floor() * b }
            }
            Op::Pow => a.powf(b),
            _ => 0.0,
        };
        return Ok(make_number(r));
    }
    // Lua 5.1 falls back to metamethods when either operand is not a number
    // (even if the other one is numeric).
    let mm: &[u8] = match op {
        Op::Add => b"__add",
        Op::Sub => b"__sub",
        Op::Mul => b"__mul",
        Op::Div => b"__div",
        Op::Mod => b"__mod",
        Op::Pow => b"__pow",
        _ => b"__add",
    };
    let f = find_metamethod_named(st, x, mm).or_else(|| find_metamethod_named(st, y, mm));
    match f {
        Some(f) => {
            protect.push(x); protect.push(y); protect.push(f);
            let r = call_value_inner(st, f, vec![x, y])?;
            protect.pop(); protect.pop(); protect.pop();
            Ok(r.into_iter().next().unwrap_or(NIL))
        }
        None => {
            let bad = if xa.is_some() { y } else if ya.is_some() { x } else { x };
            Err(arith_error(st, bad))
        }
    }
}

pub fn len_op(st: &mut State, x: Value, protect: &mut Vec<Value>) -> VmResult<Value> {
    match tag_of(x) {
        TAG_STRING => Ok(make_number(st.str_bytes(x).len() as f64)),
        TAG_TABLE => {
            let t = obj_ptr::<Table>(x);
            let ll = raw_table_len(t);
            if ll >= 0 {
                return Ok(make_number(ll as f64));
            }
            if let Some(f) = find_metamethod_named(st, x, b"__len") {
                protect.push(x); protect.push(f);
                let r = call_value_inner(st, f, vec![x])?;
                protect.pop(); protect.pop();
                return Ok(r.into_iter().next().unwrap_or(NIL));
            }
            Ok(make_number(0.0))
        }
        _ => {
            if let Some(f) = find_metamethod_named(st, x, b"__len") {
                protect.push(x); protect.push(f);
                let r = call_value_inner(st, f, vec![x])?;
                protect.pop(); protect.pop();
                return Ok(r.into_iter().next().unwrap_or(NIL));
            }
            Err(err_string(st, &format!("attempt to get length of a {} value", type_name(x))))
        }
    }
}

pub fn raw_table_len(t: *const Table) -> i64 {
    unsafe {
        let arr = (*t).array_as_slice();
        let mut n = arr.len() as i64;
        while n > 0 && arr[(n - 1) as usize] == NIL {
            n -= 1;
        }
        let mut border = n;
        loop {
            let key = make_number((border + 1) as f64);
            let in_arr = border + 1 <= arr.len() as i64 && arr[border as usize] != NIL;
            let in_hash = (*t).hash_get(key).map(|v| v != NIL).unwrap_or(false);
            if in_arr || in_hash {
                border += 1;
                continue;
            }
            break;
        }
        border
    }
}

pub fn concat_op(st: &mut State, parts: &[Value], protect: &mut Vec<Value>) -> VmResult<Value> {
    // metamethod check first (any non-string/number operand with __concat)
    for (i, &p) in parts.iter().enumerate() {
        if !is_number(p) && tag_of(p) != TAG_STRING {
            if find_metamethod_named(st, p, b"__concat").is_some() {
                // pairwise like PUC: concat parts[0..i] then recurse
                if i == 0 {
                    let a = p;
                    let b = parts.get(1).copied().unwrap_or(NIL);
                    return binary_concat(st, a, b, protect);
                }
                let left = concat_op(st, &parts[..i], protect)?;
                protect.push(left);
                let r = binary_concat(st, left, p, protect);
                protect.pop();
                let mut cur = r?;
                for &q in &parts[i + 1..] {
                    protect.push(cur);
                    cur = binary_concat(st, cur, q, protect)?;
                    protect.pop();
                }
                return Ok(cur);
            }
            return Err(err_string(st, &format!("attempt to concatenate a {} value", type_name(p))));
        }
    }
    let mut out: Vec<u8> = Vec::new();
    for &p in parts {
        if is_number(p) {
            out.extend_from_slice(format_number_short(as_number(p).unwrap()).as_bytes());
        } else {
            out.extend_from_slice(st.str_bytes(p));
        }
    }
    Ok(st.new_string(&out))
}

fn binary_concat(st: &mut State, a: Value, b: Value, protect: &mut Vec<Value>) -> VmResult<Value> {
    if let Some(f) = find_metamethod_named(st, a, b"__concat").or_else(|| find_metamethod_named(st, b, b"__concat")) {
        protect.push(a); protect.push(b); protect.push(f);
        let r = call_value_inner(st, f, vec![a, b])?;
        protect.pop(); protect.pop(); protect.pop();
        return Ok(r.into_iter().next().unwrap_or(NIL));
    }
    let mut out: Vec<u8> = Vec::new();
    for &p in &[a, b] {
        if is_number(p) {
            out.extend_from_slice(format_number_short(as_number(p).unwrap()).as_bytes());
        } else if tag_of(p) == TAG_STRING {
            out.extend_from_slice(st.str_bytes(p));
        } else {
            return Err(err_string(st, &format!("attempt to concatenate a {} value", type_name(p))));
        }
    }
    Ok(st.new_string(&out))
}

pub fn close_upvalues(st: &mut State, th: *mut Thread, from_slot: usize) {
    let base_ptr = unsafe { (*th).stack.as_ptr() as usize };
    let slot_addr = base_ptr + from_slot * 8;
    let mut uv = unsafe { (*th).open_head };
    while !uv.is_null() {
        let vp = unsafe { (*uv).value_ptr as usize };
        if vp >= slot_addr {
            unsafe {
                (*uv).closed_value = *(*uv).value_ptr;
                (*uv).value_ptr = &mut (*uv).closed_value;
            }
            let next = unsafe { (*uv).next_open };
            unsafe { (*uv).next_open = std::ptr::null_mut(); }
            remove_open_upval(th, uv);
            uv = next;
        } else {
            uv = unsafe { (*uv).next_open };
        }
    }
    let _ = st;
}

fn remove_open_upval(th: *mut Thread, uv: *mut UpVal) {
    unsafe {
        let mut cur = (*th).open_head;
        if cur == uv {
            (*th).open_head = (*uv).next_open;
            return;
        }
        while !cur.is_null() {
            if (*cur).next_open == uv {
                (*cur).next_open = (*uv).next_open;
                return;
            }
            cur = (*cur).next_open;
        }
    }
}

pub fn find_or_create_upval(st: &mut State, th: *mut Thread, slot_ptr: *mut Value) -> *mut UpVal {
    unsafe {
        let mut uv = (*th).open_head;
        while !uv.is_null() {
            if (*uv).value_ptr == slot_ptr {
                return uv;
            }
            uv = (*uv).next_open;
        }
    }
    let uv = st.new_upval(slot_ptr, th);
    unsafe {
        (*uv).next_open = (*th).open_head;
        (*th).open_head = uv;
    }
    uv
}

enum CallOutcome {
    Results(Vec<Value>),
    Pushed,
    Error(Value),
}

fn call_dispatch(
    st: &mut State,
    th: *mut Thread,
    frames: &mut Vec<CallFrame>,
    caller_fi: usize,
    fval: Value,
    nargs_real: usize,
    _is_tail: bool,
) -> CallOutcome {
    let (call_a, call_c) = take_call();
    let caller_base = frames[caller_fi].base;
    let func_slot = caller_base + call_a;
    if tag_of(fval) == TAG_FUNCTION {
        let p = payload(fval) as *mut u8;
        let kind = unsafe { (*(p as *mut GcHeader)).kind };
        if kind == GcKind::Closure {
            let fp = p as *mut LuaClosure;
            let proto = unsafe { (*fp).proto };
            let nbase = func_slot + 1;
            ensure_stack(st, th, nbase + unsafe { (*proto).max_stack });
            let fr = make_frame(st, fval, fp, nbase, if call_c == 0 { -1 } else { call_c as i32 - 1 }, nargs_real, func_slot);
            frames.push(fr);
            return CallOutcome::Pushed;
        }
    }
    // immediate: C closure or __call chain (args already contiguous at func_slot+1)
    let mut args: Vec<Value> = Vec::with_capacity(nargs_real);
    for i in 0..nargs_real {
        args.push(unsafe { *((*th).stack.as_ptr().add(func_slot + 1 + i)) });
    }
    protect_call_args(st, fval, &args);
    let r = call_immediate(st, fval, args);
    unprotect_call_args(st, nargs_real);
    match r {
        Ok(v) => CallOutcome::Results(v),
        Err(e) => CallOutcome::Error(e),
    }
}

fn call_dispatch_tail(
    st: &mut State,
    th: *mut Thread,
    frames: &mut Vec<CallFrame>,
    caller_fi: usize,
    fval: Value,
    args: Vec<Value>,
) -> CallOutcome {
    let _ = (th, caller_fi);
    // Tail call: replace current frame semantics by immediate execution;
    // caller then finish_frame()s with results. For Lua callees this runs a
    // nested loop (Rust-stack depth grows per tail chain — acceptable; true
    // frame replacement is an optimization, not a correctness requirement,
    // EXCEPT recursion depth: deep tail recursion (e.g. 10^6 tail calls)
    // would overflow the Rust stack. Guard: if callee is a Lua closure, run
    // it via run_lua_function which uses its own frames vec but still one
    // Rust frame per tail hop. Mitigation: iterate here — replace the
    // caller's frame in-place when the callee is Lua.
    if tag_of(fval) == TAG_FUNCTION {
        let p = payload(fval) as *mut u8;
        let kind = unsafe { (*(p as *mut GcHeader)).kind };
        if kind == GcKind::Closure {
            let fp = p as *mut LuaClosure;
            let proto = unsafe { (*fp).proto };
            // Rewrite the current (tail-calling) frame into the callee.
            let old_func_slot = frames[caller_fi].func_slot;
            let old_nresults = frames[caller_fi].nresults;
            let old_base = frames[caller_fi].base;
            // place args at old_base (they were at registers; copy them down)
            let stk = unsafe { &mut (*th).stack };
            for (i, &a) in args.iter().enumerate() {
                let idx = old_base + i;
                if idx >= stk.len() {
                    stk.push(a);
                } else {
                    stk[idx] = a;
                }
            }
            ensure_stack(st, th, old_base + unsafe { (*proto).max_stack });
            let mut fr = make_frame(st, fval, fp, old_base, old_nresults, args.len(), old_func_slot);
            fr.code = unsafe { (*proto).code.as_ptr() };
            frames[caller_fi] = fr;
            return CallOutcome::Pushed;
        }
    }
    match call_immediate(st, fval, args) {
        Ok(v) => CallOutcome::Results(v),
        Err(e) => CallOutcome::Error(e),
    }
}

fn call_immediate(st: &mut State, fval: Value, args: Vec<Value>) -> VmResult<Vec<Value>> {
    let mut ff = fval;
    let mut call_args = args;
    loop {
        if tag_of(ff) == TAG_FUNCTION {
            let p = payload(ff) as *mut u8;
            let kind = unsafe { (*(p as *mut GcHeader)).kind };
            if kind == GcKind::CClosure {
                return run_c_function(st, ff, call_args);
            }
            return run_lua_function(st, ff, call_args);
        }
        if let Some(call) = find_metamethod_named(st, ff, b"__call") {
            let mut a2 = vec![ff];
            a2.extend(call_args);
            call_args = a2;
            ff = call;
            continue;
        }
        return Err(type_error(st, "call", ff));
    }
}

fn protect_call_args(st: &mut State, fval: Value, args: &[Value]) {
    st.roots.push(fval);
    for &a in args {
        st.roots.push(a);
    }
}
fn unprotect_call_args(st: &mut State, nargs_real: usize) {
    for _ in 0..(nargs_real + 1) {
        st.roots.pop();
    }
}

pub fn dump_proto(proto: *mut Proto) {
    unsafe {
        unsafe fn dump1(proto: *mut Proto, depth: usize) {
            let p = unsafe { &*proto };
            let ind = "  ".repeat(depth);
            eprintln!("{}--- proto depth={} len={} max_stack={} params={} vararg={}", ind, depth, p.code.len(), p.max_stack, p.param_count, p.is_vararg);
            for (pc, &ins) in p.code.iter().enumerate() {
                let op = opcode(ins);
                eprintln!("{}{:4}: {:?} a={} b={} c={} bx={} sbx={}", ind, pc, op, a_(ins), b_(ins), c_(ins), bx_(ins), sbx_(ins));
            }
            for &pp in p.protos.iter() {
                dump1(pp, depth + 1);
            }
            let _ = p;
        }
        dump1(proto, 0);
    }
}

pub fn run_chunk(st: &mut State, proto: *mut Proto, args: Vec<Value>) -> VmResult<Vec<Value>> {
    if std::env::var("LUA514RS_DUMP").is_ok() { dump_proto(proto); }
    let th = st.current;
    let cl = st.new_lua_closure(proto);
    // chunk upvalue #0 = environment (heap slot holding _G)
    let env_slot: *mut Value = Box::into_raw(Box::new(make_table(st.globals as *mut u8)));
    let uv = st.new_upval(env_slot, th);
    unsafe {
        let clp = payload(cl) as *mut LuaClosure;
        let ups = &mut (*clp).upvals;
        if !ups.is_empty() {
            ups[0] = uv;
        }
    }
    st.roots.push(cl);
    for &a in &args {
        st.roots.push(a);
    }
    let saved = st.roots.len();
    let r = call_value_inner(st, cl, args);
    st.roots.truncate(saved);
    r
}
