//! Stack-based C-API emulation used by the stdlib (PUC 5.1 style).
//!
//! Convention: the "API stack" is the current thread's Value stack; the
//! current frame's window is managed by the VM loop. C functions read args
//! via `api_get` (1-based from the base of the C call window) and push
//! results; return value = number of results.
//!
//! Because our C closures run with args already pushed on the thread stack,
//! we track the window base in a thread-local during the call. VM-driven
//! calls (call_value) push args then invoke; api_get indexes from the
//! window base. Nested calls save/restore the window.

use crate::object::*;
use crate::state::State;
use crate::value::*;
use std::cell::Cell;

thread_local! {
    static API_BASE: Cell<usize> = Cell::new(0);
    static API_NARGS: Cell<usize> = Cell::new(0);
}

pub fn set_api_window(base: usize, nargs: usize) {
    API_BASE.with(|b| b.set(base));
    API_NARGS.with(|n| n.set(nargs));
}
pub fn api_window() -> (usize, usize) {
    (API_BASE.with(|b| b.get()), API_NARGS.with(|n| n.get()))
}

pub fn with_api_window<R>(base: usize, nargs: usize, f: impl FnOnce() -> R) -> R {
    let (ob, on) = api_window();
    set_api_window(base, nargs);
    let r = f();
    set_api_window(ob, on);
    r
}

#[inline]
pub fn api_get(st: &State, idx: i32) -> Value {
    let th = st.current;
    let (base, nargs) = api_window();
    let abs = if idx > 0 {
        base + (idx as usize) - 1
    } else if idx < 0 {
        // negative: from current top of stack
        let _ = base;
        let top = unsafe { (*th).stack.len() };
        top - ((-idx) as usize)
    } else {
        // pseudo-indices
        return pseudo_index(st, idx);
    };
    let stk = unsafe { &(*th).stack };
    if abs < stk.len() {
        stk[abs]
    } else {
        NIL
    }
}

#[inline]
pub fn api_push(st: &mut State, v: Value) {
    let th = st.current;
    unsafe {
        let need = (*th).stack.len() + 1;
        crate::vm::reserve_stack(th, need);
        (*th).stack.push(v);
    }
}

#[inline]
pub fn api_pop(st: &mut State, n: usize) {
    let th = st.current;
    unsafe {
        let l = (*th).stack.len();
        (*th).stack.truncate(l.saturating_sub(n));
    }
}

pub fn api_set_top(st: &mut State, idx: i32) {
    let th = st.current;
    let (base, nargs) = api_window();
    let _ = nargs;
    let newtop = if idx >= 0 {
        base + idx as usize
    } else {
        let t = unsafe { (*st.current).stack.len() };
        t - ((-idx) as usize) + 1
    };
    unsafe {
        if (*th).stack.len() < newtop {
            crate::vm::grow_stack(th, newtop);
        }
        let stk = &mut (*th).stack;
        if stk.len() < newtop {
            stk.resize(newtop, NIL);
        } else {
            stk.truncate(newtop);
        }
    }
}

pub fn api_top(st: &State) -> i32 {
    let _ = st;
    let (base, _) = api_window();
    let th = st.current;
    let len = unsafe { (*th).stack.len() };
    (len - base) as i32
}

pub fn api_type(st: &State, idx: i32) -> i32 {
    let v = api_get(st, idx);
    match tag_of(v) {
        255 | TAG_NAN => 3, // LUA_TNUMBER=3
        TAG_NIL => 0,
        TAG_FALSE => 1,
        TAG_TRUE => 1, // booleans both LUA_TBOOLEAN=1 in 5.1 C API; refined below via pushboolean semantics
        TAG_TABLE => 5,
        TAG_STRING => 4,
        TAG_FUNCTION => 6,
        TAG_USERDATA => 7,
        TAG_THREAD => 8,
        _ => -1,
    }
}

// 5.1 types: nil=0 boolean=1 number=3 string=4 table=5 function=6 userdata=7 thread=8
pub const T_NIL: i32 = 0;
pub const T_BOOLEAN: i32 = 1;
pub const T_LIGHTUSERDATA: i32 = 2;
pub const T_NUMBER: i32 = 3;
pub const T_STRING: i32 = 4;
pub const T_TABLE: i32 = 5;
pub const T_FUNCTION: i32 = 6;
pub const T_USERDATA: i32 = 7;
pub const T_THREAD: i32 = 8;

pub fn pseudo_index(_st: &State, idx: i32) -> Value {
    // LUA_REGISTRYINDEX = -10000, LUA_ENVIRONINDEX = -10001, LUA_GLOBALSINDEX = -10002
    match idx {
        -10000 => {
            // registry: caller should pass st; handled specially in helpers
            NIL
        }
        _ => NIL,
    }
}

pub fn api_registry(st: &State) -> Value {
    make_table(st.registry as *mut u8)
}
pub fn api_globals(st: &State) -> Value {
    make_table(st.globals as *mut u8)
}

pub fn api_push_value(st: &mut State, idx: i32) {
    let v = if idx == -10000 {
        api_registry(st)
    } else if idx == -10002 {
        api_globals(st)
    } else if idx < 0 && idx > -10002 {
        // upvalue index of current C closure: handled by stdlib wrappers
        // that know their closure; fall back to recent push.
        api_get(st, idx)
    } else {
        api_get(st, idx)
    };
    api_push(st, v);
}

pub fn api_push_nil(st: &mut State) {
    api_push(st, NIL);
}
pub fn api_push_boolean(st: &mut State, b: bool) {
    api_push(st, if b { TRUE } else { FALSE });
}
pub fn api_push_integer(st: &mut State, i: i64) {
    api_push(st, make_number(i as f64));
}
pub fn api_push_number(st: &mut State, x: f64) {
    api_push(st, make_number(x));
}
pub fn api_push_string(st: &mut State, s: &[u8]) {
    let v = st.new_string(s);
    api_push(st, v);
}
pub fn api_push_cclosure(st: &mut State, f: CFunction, nu: usize) {
    // upvalues are the top `nu` values
    let th = st.current;
    let mut ups: Vec<Value> = Vec::with_capacity(nu);
    unsafe {
        let stk = &mut (*th).stack;
        let start = stk.len() - nu;
        ups.extend_from_slice(&stk[start..]);
        stk.truncate(start);
    }
    let v = st.new_c_closure(f, ups);
    api_push(st, v);
}

pub fn api_tonumber(st: &State, idx: i32) -> Option<f64> {
    let v = api_get(st, idx);
    crate::vm::to_number_coerce(st, v)
}

pub fn api_tolstring(st: &State, idx: i32) -> Option<Vec<u8>> {
    let v = api_get(st, idx);
    match tag_of(v) {
        TAG_STRING => Some(st.str_bytes(v).to_vec()),
        255 | TAG_NAN => {
            let x = as_number(v).unwrap_or(f64::NAN);
            Some(crate::vm::format_number_short(x).into_bytes())
        }
        _ => None,
    }
}

pub fn api_tointeger(st: &State, idx: i32) -> i64 {
    api_tonumber(st, idx).map(|x| x as i64).unwrap_or(0)
}

pub fn api_toboolean(st: &State, idx: i32) -> bool {
    as_bool(api_get(st, idx))
}

pub fn api_gettop(st: &State) -> i32 { api_top(st) }

pub fn api_error(st: &mut State, msg: &str) -> i32 {
    let v = st.new_string(msg.as_bytes());
    st.last_error = v;
    -1
}

pub fn api_error_value(st: &mut State, v: Value) -> i32 {
    st.last_error = v;
    -1
}

/// Call function at `func_idx` (API-relative; negative counts from top).
/// args = narg values on top (above the function value position conventions
/// of PUC: function is at top-narg-1). nresults: LUA_MULTRET=-1.
pub fn api_call(st: &mut State, _func_idx: i32, narg: i32, nresults: i32) -> Result<i32, Value> {
    let (base, _) = api_window();
    let th = st.current;
    let stk_len = unsafe { (*th).stack.len() };
    let narg = narg as usize;
    let fpos = stk_len - narg - 1;
    let f = unsafe { let stk = &(*th).stack; stk[fpos] };
    let mut args: Vec<Value> = Vec::with_capacity(narg);
    for i in 0..narg {
        args.push(unsafe { let stk = &(*th).stack; stk[fpos + 1 + i] });
    }
    st.roots.push(f);
    for &a in &args {
        st.roots.push(a);
    }
    let r = crate::vm::call_value_inner_pub(st, f, args.clone());
    let total_roots = 1 + args.len();
    for _ in 0..total_roots {
        st.roots.pop();
    }
    let results = r?;
    // truncate stack to func pos, push results
    unsafe { (*th).stack.truncate(fpos); }
    let want = if nresults < 0 {
        results.len()
    } else {
        nresults as usize
    };
    for i in 0..want {
        let v = results.get(i).copied().unwrap_or(NIL);
        api_push(st, v);
    }
    let _ = base;
    Ok(want as i32)
}

pub fn api_pcall(st: &mut State, narg: i32, nresults: i32, errfunc: i32) -> Result<i32, (i32, Value)> {
    // PUC errfunc>0 indexes the message handler from the base of the window.
    // Our implementation: run the call; on error, if errfunc names a valid
    // handler, invoke it with the error to transform it.
    let save_top = api_gettop(st);
    let _ = save_top;
    match api_call(st, 0, narg, nresults) {
        Ok(n) => Ok(n),
        Err(e) => {
            if errfunc > 0 {
                // errfunc is an absolute API index; fetch and call.
                let h = api_get(st, errfunc);
                if tag_of(h) == TAG_FUNCTION {
                    // truncate to errfunc position to keep stack sane
                    let transformed = crate::vm::call_value(st, h, vec![e]);
                    let msg = transformed
                        .map(|v| v.into_iter().next().unwrap_or(NIL))
                        .unwrap_or(e);
                    return Err((2, msg));
                }
            }
            Err((1, e))
        }
    }
}

pub fn api_rawequal(st: &State, i1: i32, i2: i32) -> bool {
    let a = api_get(st, i1);
    let b = api_get(st, i2);
    if is_number(a) && is_number(b) {
        as_number(a) == as_number(b)
    } else {
        a == b
    }
}

pub fn api_equal(st: &mut State, i1: i32, i2: i32) -> bool {
    let a = api_get(st, i1);
    let b = api_get(st, i2);
    let mut protect = Vec::new();
    crate::vm::values_equal(st, a, b, &mut protect).unwrap_or(false)
}

pub fn api_objlen(st: &mut State, idx: i32) -> i64 {
    let v = api_get(st, idx);
    let mut protect = Vec::new();
    match crate::vm::len_op(st, v, &mut protect) {
        Ok(r) => as_number(r).map(|x| x as i64).unwrap_or(0),
        Err(_) => 0,
    }
}

pub fn api_newtable(st: &mut State) {
    let t = st.new_table();
    api_push(st, t);
}

pub fn api_rawget(st: &mut State, idx: i32) -> Value {
    let tbl = api_get(st, idx);
    let key = api_get(st, -1);
    let v = crate::vm::table_raw_get_val(tbl, key);
    api_pop(st, 1);
    api_push(st, v);
    v
}

pub fn api_rawset(st: &mut State, idx: i32) {
    let tbl = api_get(st, idx);
    let key = api_get(st, -2);
    let val = api_get(st, -1);
    crate::vm::table_raw_set(st, tbl, key, val);
    api_pop(st, 2);
}

pub fn api_gettable(st: &mut State, idx: i32) {
    let tbl = api_get(st, idx);
    let key = api_get(st, -1);
    let mut protect = Vec::new();
    let v = crate::vm::table_index(st, tbl, key, &mut protect).unwrap_or(NIL);
    api_pop(st, 1);
    api_push(st, v);
}

pub fn api_settable(st: &mut State, idx: i32) {
    let tbl = api_get(st, idx);
    let key = api_get(st, -2);
    let val = api_get(st, -1);
    let mut protect = Vec::new();
    let _ = crate::vm::table_newindex(st, tbl, key, val, &mut protect);
    api_pop(st, 2);
}

pub fn api_getfield(st: &mut State, idx: i32, key: &str) {
    let tbl = api_get(st, idx);
    let kv = st.new_string(key.as_bytes());
    api_push(st, kv);
    api_gettable(st, idx);
}

pub fn api_setfield(st: &mut State, idx: i32, key: &str) {
    let kv = st.new_string(key.as_bytes());
    let val = api_get(st, -1);
    api_push(st, kv);
    api_push(st, val);
    api_pop(st, 1); // pop val copy; key+val remain? adjust: stack: tbl.., kv, val
    api_settable(st, idx);
}

pub fn api_createtable(st: &mut State, _narr: i32, _nrec: i32) {
    api_newtable(st);
}

pub fn api_setmetatable(st: &mut State, idx: i32) -> bool {
    let v = api_get(st, idx);
    let mt = api_get(st, -1);
    api_pop(st, 1);
    match tag_of(v) {
        TAG_TABLE => unsafe { (*(obj_ptr::<Table>(v))).set_metatable(mt); },
        TAG_USERDATA => unsafe { (*(obj_ptr::<UserData>(v))).env = mt; },
        TAG_THREAD => unsafe { (*(obj_ptr::<Thread>(v))).env = mt; },
        TAG_STRING => {
            let key = st.new_string(b"__string_mt");
            let reg = make_table(st.registry as *mut u8);
            crate::vm::table_raw_set(st, reg, key, mt);
        }
        _ => return false,
    }
    true
}

pub fn api_getmetatable(st: &mut State, idx: i32) -> bool {
    let v = api_get(st, idx);
    let mt = crate::vm::get_metatable(st, v);
    if mt == NIL {
        false
    } else {
        api_push(st, mt);
        true
    }
}

pub fn api_type_name(t: i32) -> &'static str {
    match t {
        0 => "nil",
        1 => "boolean",
        2 => "light userdata",
        3 => "number",
        4 => "string",
        5 => "table",
        6 => "function",
        7 => "userdata",
        8 => "thread",
        _ => "?",
    }
}
