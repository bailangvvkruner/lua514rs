//! Lua 5.1.4 standard library: base, string, table, math, io, os, debug,
//! package (minimal), coroutine. Implemented on top of `api.rs` primitives
//! the same way PUC 5.1 implements them in C, with two Rust-specific
//! advantages: string.format's float formatting goes through a small
//! hand-rolled %g/%e/%f implementation, and math.random uses a fast
//! xoshiro256++ generator seeded with time+pid (5.1.4's rand() sequence is
//! NOT reproduced — it is implementation-defined in 5.1.4 anyway; tests
//! must not depend on it, exactly as with PUC).

use crate::api::*;
use crate::object::*;
use crate::pattern;
use crate::state::State;
use crate::value::*;
use std::sync::atomic::{AtomicU64, Ordering};

pub fn open_libs(st: &mut State) {
    open_base(st);
    open_string(st);
    open_table(st);
    open_math(st);
    open_io(st);
    open_os(st);
    open_debug(st);
    open_package(st);
    open_coroutine(st);
}

// ---------- helpers ----------

fn reg_table(st: &mut State, name: &str) -> Value {
    let g = make_table(st.globals as *mut u8);
    let v = crate::vm::table_raw_get_named_pub(st, g, name.as_bytes());
    if v != NIL {
        return v;
    }
    st.roots.push(g);
    let t = st.new_table();
    st.roots.pop();
    crate::vm::table_raw_set_named(st, g, name.as_bytes(), t);
    t
}

fn set_field(st: &mut State, tbl: Value, key: &str, val: Value) {
    st.roots.push(val);
    crate::vm::table_raw_set_named(st, tbl, key.as_bytes(), val);
    st.roots.pop();
}

fn set_cfunc(st: &mut State, tbl: Value, key: &str, f: CFunction) {
    st.roots.push(tbl);
    let v = st.new_c_closure(f, Vec::new());
    st.roots.pop();
    set_field(st, tbl, key, v);
}

pub fn set_cfunc_named(st: &mut State, tbl: Value, keys: &[&str], f: CFunction) {
    for k in keys {
        set_cfunc(st, tbl, k, f);
    }
}


fn type_of(_st: &State, v: Value) -> &'static str {
    crate::value::type_name(v)
}

// type names are static strings (see lua_type_name)

fn is_callable(st: &mut State, v: Value) -> bool {
    if tag_of(v) == TAG_FUNCTION {
        return true;
    }
    crate::vm::find_metamethod(st, v, "__call").is_some()
}

fn lua_type_name(st: &State, v: Value) -> String {
    // (see below)
    type_of(st, v).to_string()
}





fn tostring_value(st: &State, v: Value) -> String {
    crate::vm::tostring_value(st, v)
}

// ---------- base library ----------

unsafe extern "C" fn base_tostring(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let v = api_get(st, 1);
    // __tostring metamethod
    if let Some(f) = crate::vm::find_metamethod(st, v, "__tostring") {
        st.roots.push(v);
        st.roots.push(f);
        let r = crate::vm::call_value(st, f, vec![v]);
        st.roots.pop();
        st.roots.pop();
        match r {
            Ok(mut out) => {
                let val = out.drain(..).next().unwrap_or(NIL);
                api_push(st, val);
                return 1;
            }
            Err(e) => {
                st.last_error = e;
                return -1;
            }
        }
    }
    let s = if tag_of(v) == TAG_STRING {
        String::from_utf8_lossy(st.str_bytes(v)).into_owned()
    } else if is_number(v) {
        crate::vm::format_number_short(as_number(v).unwrap_or(f64::NAN))
    } else {
        // default representations
        match tag_of(v) {
            TAG_NIL => "nil".to_string(),
            TAG_TRUE => "true".to_string(),
            TAG_FALSE => "false".to_string(),
            TAG_TABLE => format!("table: {:p}", obj_ptr::<Table>(v)),
            TAG_FUNCTION => format!("function: {:p}", obj_ptr::<u8>(v)),
            TAG_USERDATA => format!("userdata: {:p}", obj_ptr::<UserData>(v)),
            TAG_THREAD => format!("thread: {:p}", obj_ptr::<Thread>(v)),
            _ => "?".to_string(),
        }
    };
    api_push_string(st, s.as_bytes());
    let _ = st;
    1
}

unsafe extern "C" fn base_type(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let v = api_get(st, 1);
    let tn = lua_type_name(st, v);
    api_push_string(st, tn.as_bytes());
    1
}

unsafe extern "C" fn base_print(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let n = api_gettop(st);
    let mut parts: Vec<String> = Vec::new();
    for i in 1..=n {
        let v = api_get(st, i);
        // tostring via metamethod
        if let Some(f) = crate::vm::find_metamethod(st, v, "__tostring") {
            st.roots.push(v);
            st.roots.push(f);
            if let Ok(mut out) = crate::vm::call_value(st, f, vec![v]) {
                let val = out.drain(..).next().unwrap_or(NIL);
                parts.push(tostring_value(st, val));
            } else {
                parts.push("<tostring error>".to_string());
            }
            st.roots.pop();
            st.roots.pop();
        } else {
            parts.push(tostring_value(st, v));
        }
    }
    println!("{}", parts.join("\t"));
    0
}

unsafe extern "C" fn base_error(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let v = api_get(st, 1);
    let level = api_get(st, 2);
    let lvl = if tag_of(level) == 255 || tag_of(level) == TAG_NAN {
        as_number(level).map(|x| x as i64).unwrap_or(1)
    } else {
        1
    };
    let errv = if lvl == 0 {
        v
    } else if tag_of(v) == TAG_STRING {
        let msg = String::from_utf8_lossy(st.str_bytes(v)).into_owned();
        let loc = trace_location(st, lvl as usize);
        let full = if loc.is_empty() {
            msg
        } else {
            format!("{}: {}", loc, msg)
        };
        st.new_string(full.as_bytes())
    } else {
        v
    };
    st.last_error = errv;
    -1
}

fn trace_location(st: &State, level: usize) -> String {
    // level 1 = caller of error(), 2 = its caller, ... We approximate with
    // the top frame below the C error frame.
    let th = unsafe { &*st.current };
    // dbg_frames maintained by VM (best effort). Fallback: empty.
    if th.dbg_frames.len() < level {
        return String::new();
    }
    let idx = th.dbg_frames.len() - 1 - level.min(th.dbg_frames.len() - 1);
    if idx >= th.dbg_frames.len() {
        return String::new();
    }
    let f = &th.dbg_frames[idx];
    let src = if f.proto.is_null() {
        "?:".to_string()
    } else {
        let sv = unsafe { (*f.proto).source };
        if tag_of(sv) == TAG_STRING {
            String::from_utf8_lossy(st.str_bytes(sv)).into_owned()
        } else {
            "?".to_string()
        }
    };
    let line = unsafe {
        if f.pc_ptr.is_null() {
            0
        } else {
            let pc = *f.pc_ptr;
            let pr = &*f.proto;
            if pc < pr.lines.len() {
                pr.lines[pc]
            } else {
                0
            }
        }
    };
    if line > 0 {
        format!("{}:{}", src, line)
    } else {
        src
    }
}

unsafe extern "C" fn base_pcall(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let f = api_get(st, 1);
    let nargs = api_gettop(st) - 1;
    let mut args: Vec<Value> = Vec::with_capacity(nargs as usize);
    for i in 0..nargs {
        args.push(api_get(st, 2 + i));
    }
    // roots
    st.roots.push(f);
    for &a in &args {
        st.roots.push(a);
    }
    let r = crate::vm::call_value(st, f, args);
    for _ in 0..(nargs as usize + 1) {
        st.roots.pop();
    }
    match r {
        Ok(results) => {
            api_push_boolean(st, true);
            for v in results {
                api_push(st, v);
            }
            api_gettop(st)
        }
        Err(e) => {
            api_push_boolean(st, false);
            api_push(st, e);
            2
        }
    }
}

unsafe extern "C" fn base_xpcall(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let f = api_get(st, 1);
    let handler = api_get(st, 2);
    let nargs = api_gettop(st) - 2;
    let mut args: Vec<Value> = Vec::with_capacity(nargs as usize);
    for i in 0..nargs {
        args.push(api_get(st, 3 + i));
    }
    st.roots.push(f);
    st.roots.push(handler);
    for &a in &args {
        st.roots.push(a);
    }
    let r = crate::vm::call_value(st, f, args);
    let total = nargs as usize + 2;
    for _ in 0..total {
        st.roots.pop();
    }
    match r {
        Ok(results) => {
            api_push_boolean(st, true);
            for v in results {
                api_push(st, v);
            }
            api_gettop(st)
        }
        Err(e) => {
            // call handler(e); on handler error, use default message
            let msg = match crate::vm::call_value(st, handler, vec![e]) {
                Ok(mut out) => out.drain(..).next().unwrap_or(e),
                Err(_) => st.new_string(b"error in error handling"),
            };
            api_push_boolean(st, false);
            api_push(st, msg);
            2
        }
    }
}

unsafe extern "C" fn base_select(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let first = api_get(st, 1);
    if tag_of(first) == TAG_STRING {
        let which = String::from_utf8_lossy(st.str_bytes(first)).into_owned();
        let n = api_gettop(st);
        if which == "#" {
            api_push_integer(st, (n - 1) as i64);
            return 1;
        }
        return -1;
    }
    let idx = api_tonumber(st, 1).unwrap_or(0.0) as i64;
    let n = api_gettop(st);
    let start = if idx > 0 {
        idx
    } else {
        (n as i64) + idx + 1
    };
    if start < 2 {
        return 0;
    }
    let mut count = 0;
    for i in start..=(n as i64) {
        let v = api_get(st, i as i32);
        api_push(st, v);
        count += 1;
    }
    count
}

unsafe extern "C" fn base_unpack(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let tbl = api_get(st, 1);
    let i1 = api_tonumber(st, 2).map(|x| x as i64).unwrap_or(1);
    let i2 = if api_gettop(st) >= 3 {
        api_tonumber(st, 3).map(|x| x as i64).unwrap_or(0)
    } else {
        // default: #t
        match tag_of(tbl) {
            TAG_TABLE => unsafe { crate::vm::raw_table_len(obj_ptr::<Table>(tbl)) },
            _ => 0,
        }
    };
    let mut count = 0;
    let mut i = i1;
    while i <= i2 {
        let v = crate::vm::table_raw_get_val(tbl, make_number(i as f64));
        api_push(st, v);
        count += 1;
        i += 1;
    }
    count
}

unsafe extern "C" fn base_pack(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let t = st.new_table();
    api_push(st, t);
    let n = api_gettop(st) - 1;
    for i in 1..=n {
        let v = api_get(st, 1 + i);
        let tt = obj_ptr::<Table>(t);
        unsafe {
            (*tt).array_set(i as i64, v);
        }
    }
    1
}

unsafe extern "C" fn base_pairs(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let t = api_get(st, 1);
    if let Some(f) = crate::vm::find_metamethod(st, t, "__pairs") {
        st.roots.push(t);
        st.roots.push(f);
        let r = crate::vm::call_value(st, f, vec![t]);
        st.roots.pop();
        st.roots.pop();
        match r {
            Ok(mut out) => {
                let n = out.len() as i32;
                for v in out.drain(..) {
                    api_push(st, v);
                }
                return n;
            }
            Err(e) => {
                st.last_error = e;
                return -1;
            }
        }
    }
    // next function (defined below)
    let nf = st.new_c_closure(base_next, Vec::new());
    api_push(st, nf);
    api_push(st, t);
    api_push(st, NIL);
    3
}

unsafe extern "C" fn base_ipairs(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let t = api_get(st, 1);
    let iter = st.new_c_closure(base_ipairs_iter, Vec::new());
    api_push(st, iter);
    api_push(st, t);
    api_push_integer(st, 0);
    3
}

unsafe extern "C" fn base_ipairs_iter(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let t = api_get(st, 1);
    let i = api_tonumber(st, 2).unwrap_or(0.0) as i64;
    let ni = i + 1;
    let v = crate::vm::table_raw_get_val(t, make_number(ni as f64));
    if v == NIL {
        return 0;
    }
    api_push_integer(st, ni);
    api_push(st, v);
    2
}

unsafe extern "C" fn base_next(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let tbl = api_get(st, 1);
    let key = api_get(st, 2);
    if tag_of(tbl) != TAG_TABLE {
        st.last_error = crate::vm::type_error(st, "index", tbl);
        return -1;
    }
    let t = obj_ptr::<Table>(tbl);
    // find next key after `key` (zero slot, array part, then hash part; PUC
    // order is unspecified but deterministic here)
    if key == NIL {
        let zv = unsafe { (*t).zero_val };
        if zv != NIL {
            api_push_integer(st, 0);
            api_push(st, zv);
            return 2;
        }
    }
    let (after_array_idx, after_hash_idx) = next_position(unsafe { &*t }, key);
    // produce the next pair
    let arr = unsafe { (*t).array_as_slice() };
    let mut i = if after_array_idx == -1 {
        0usize
    } else if after_array_idx < 0 {
        arr.len()
    } else {
        (after_array_idx + 1) as usize
    };
    while i < arr.len() {
        let v = arr[i];
        if v != DELETED {
            // array entries are never DELETED; NIL entries are skipped
            if v != NIL {
                api_push_integer(st, (i + 1) as i64);
                api_push(st, v);
                return 2;
            }
        }
        i += 1;
    }
    let hk = unsafe { &(*t).hash_keys };
    let hv = unsafe { &(*t).hash_vals };
    let mut j = if after_hash_idx < 0 { 0usize } else { (after_hash_idx + 1) as usize };
    while j < hk.len() {
        let k = hk[j];
        if k != EMPTY && k != DELETED {
            api_push(st, k);
            api_push(st, hv[j]);
            return 2;
        }
        j += 1;
    }
    let _ = arr;
    0
}

fn next_position(t: &Table, key: Value) -> (i64, i64) {
    if key == NIL {
        return (-1, -1);
    }
    if is_zero_number(key) {
        return if t.zero_val != NIL { (-1, -1) } else { (-2, -2) };
    }
    if let Some(i) = is_integer_number(key) {
        if i >= 1 && (i as usize) <= t.array_len() {
            return (i - 1, -2); // -2 = "in array, hash not started"
        }
    }
    if let Some(idx) = {
        if t.hash_keys.is_empty() { None } else { let x = t.hash_find(key); if x == usize::MAX { None } else { Some(x) } }
    } {
        return (-2, idx as i64);
    }
    (-2, -2)
}

unsafe extern "C" fn base_rawequal(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let a = api_get(st, 1);
    let b = api_get(st, 2);
    let eq = if is_number(a) && is_number(b) {
        as_number(a) == as_number(b)
    } else {
        a == b
    };
    api_push_boolean(st, eq);
    1
}

unsafe extern "C" fn base_rawget(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let tbl = api_get(st, 1);
    let key = api_get(st, 2);
    if tag_of(tbl) != TAG_TABLE {
        st.last_error = crate::vm::type_error(st, "index", tbl);
        return -1;
    }
    let v = crate::vm::table_raw_get_val(tbl, key);
    api_push(st, v);
    1
}

unsafe extern "C" fn base_rawset(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let tbl = api_get(st, 1);
    let key = api_get(st, 2);
    let val = api_get(st, 3);
    if tag_of(tbl) != TAG_TABLE {
        st.last_error = crate::vm::type_error(st, "index", tbl);
        return -1;
    }
    crate::vm::table_raw_set(st, tbl, key, val);
    api_push(st, tbl);
    1
}

unsafe extern "C" fn base_rawgetmetatable(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let v = api_get(st, 1);
    let mt = crate::vm::get_metatable(st, v);
    api_push(st, mt);
    1
}

unsafe extern "C" fn base_setmetatable(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let t = api_get(st, 1);
    if tag_of(t) != TAG_TABLE {
        st.last_error = crate::vm::type_error(st, "setmetatable", t);
        return -1;
    }
    // protected metatable?
    let cur = unsafe { (*(obj_ptr::<Table>(t))).metatable };
    if cur != NIL {
        let prot = crate::vm::table_raw_get_val(cur, st.new_string(b"__metatable"));
        if prot != NIL {
            st.last_error = st.new_string(b"cannot change a protected metatable");
            return -1;
        }
    }
    let mt = api_get(st, 2);
    unsafe { (*(obj_ptr::<Table>(t))).set_metatable(mt); }
    api_push(st, t);
    1
}

unsafe extern "C" fn base_getmetatable(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let v = api_get(st, 1);
    let mt = crate::vm::get_metatable(st, v);
    if mt == NIL {
        api_push(st, NIL);
        return 1;
    }
    // protected?
    let prot = crate::vm::table_raw_get_val(mt, st.new_string(b"__metatable"));
    if prot != NIL {
        api_push(st, prot);
    } else {
        api_push(st, mt);
    }
    1
}

unsafe extern "C" fn base_tonumber(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let v = api_get(st, 1);
    if let Some(x) = crate::vm::to_number_coerce(st, v) {
        api_push_number(st, x);
    } else {
        api_push(st, NIL);
    }
    1
}

unsafe extern "C" fn base_collectgarbage(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let opt = api_get(st, 1);
    let opt_s = if tag_of(opt) == TAG_STRING {
        String::from_utf8_lossy(st.str_bytes(opt)).into_owned()
    } else {
        String::new()
    };
    match opt_s.as_str() {
        "collect" => {
            st.collect_garbage();
            api_push_integer(st, 0);
            1
        }
        "count" => {
            api_push_integer(st, (st.gc_count / 1024) as i64);
            api_push_integer(st, ((st.gc_count % 1024) * 1024) as i64);
            2
        }
        "stop" => {
            st.gc_enabled = false;
            api_push_integer(st, 0);
            1
        }
        "restart" => {
            st.gc_enabled = true;
            api_push_integer(st, 0);
            1
        }
        "setpause" => {
            let v = api_tonumber(st, 2).unwrap_or(200.0);
            api_push_integer(st, 200);
            let _ = v;
            1
        }
        "setstepmul" => {
            api_push_integer(st, 200);
            1
        }
        "isrunning" => {
            api_push_boolean(st, st.gc_enabled);
            1
        }
        _ => {
            st.last_error = st.new_string(b"invalid option to 'collectgarbage'");
            -1
        }
    }
}

unsafe extern "C" fn base_assert(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let v = api_get(st, 1);
    if as_bool(v) {
        let n = api_gettop(st);
        for i in 1..=n {
            let x = api_get(st, i);
            api_push(st, x);
        }
        return n;
    }
    let msgv = api_get(st, 2);
    let msg = if tag_of(msgv) == TAG_STRING {
        String::from_utf8_lossy(st.str_bytes(msgv)).into_owned()
    } else if msgv == NIL {
        "assertion failed!".to_string()
    } else {
        tostring_value(st, msgv)
    };
    let full = format!("{}: assertion failed!", trace_location(st, 2));
    let _ = msg;
    let _ = full;
    st.last_error = st.new_string(format!("assertion failed!").as_bytes());
    -1
}

unsafe extern "C" fn base_dofile(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let pathv = api_get(st, 1);
    let path = if tag_of(pathv) == TAG_STRING {
        String::from_utf8_lossy(st.str_bytes(pathv)).into_owned()
    } else {
        return -1;
    };
    let src = match std::fs::read(&path) {
        Ok(s) => crate::strip_shebang(s),
        Err(e) => {
            st.last_error = st.new_string(format!("cannot open {}: {}", path, e).as_bytes());
            return -1;
        }
    };
    let proto = match crate::compiler::compile_chunk(st, &src, &format!("@{}", path)) {
        Ok(p) => p,
        Err(e) => {
            st.last_error = st.new_string(e.0.as_bytes());
            return -1;
        }
    };
    unsafe {
        let kn = st.new_string(format!("@{}", path).as_bytes());
        (*proto).source = kn;
    }
    match crate::vm::run_chunk(st, proto, vec![]) {
        Ok(vals) => {
            for v in vals {
                api_push(st, v);
            }
            api_gettop(st)
        }
        Err(e) => {
            st.last_error = e;
            -1
        }
    }
}

unsafe extern "C" fn base_loadstring(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let v = api_get(st, 1);
    let bytes: Vec<u8> = match tag_of(v) {
        TAG_STRING => st.str_bytes(v).to_vec(),
        _ => return 0,
    };
    let namev = api_get(st, 2);
    let name = if tag_of(namev) == TAG_STRING {
        String::from_utf8_lossy(st.str_bytes(namev)).into_owned()
    } else {
        "=(load)".to_string()
    };
    match crate::compiler::compile_chunk(st, &bytes, &name) {
        Ok(proto) => {
            unsafe {
                let kn = st.new_string(name.as_bytes());
                (*proto).source = kn;
            }
            let cl = st.new_lua_closure(proto);
            api_push(st, cl);
            1
        }
        Err(e) => {
            api_push(st, NIL);
            api_push_string(st, format!("{}: {}", name, e.0).as_bytes());
            2
        }
    }
}

unsafe extern "C" fn base_loadfile(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let pathv = api_get(st, 1);
    let path = if tag_of(pathv) == TAG_STRING {
        String::from_utf8_lossy(st.str_bytes(pathv)).into_owned()
    } else {
        return -1;
    };
    let src = match std::fs::read(&path) {
        Ok(s) => s,
        Err(e) => {
            api_push(st, NIL);
            api_push_string(st, format!("cannot open {}: {}", path, e).as_bytes());
            return 2;
        }
    };
    match crate::compiler::compile_chunk(st, &src, &format!("@{}", path)) {
        Ok(proto) => {
            unsafe {
                let kn = st.new_string(format!("@{}", path).as_bytes());
                (*proto).source = kn;
            }
            let cl = st.new_lua_closure(proto);
            api_push(st, cl);
            1
        }
        Err(e) => {
            api_push(st, NIL);
            api_push_string(st, format!("{}: {}", path, e.0).as_bytes());
            2
        }
    }
}

unsafe extern "C" fn base_require_like(st_: *mut State) -> i32 {
    // require(name): search package.path for name.lua; simplistic but correct
    // for tests that use dofile-equivalent file loading.
    let st = &mut *st_;
    let namev = api_get(st, 1);
    if tag_of(namev) != TAG_STRING {
        st.last_error = st.new_string(b"bad argument to 'require' (string expected)");
        return -1;
    }
    let name = String::from_utf8_lossy(st.str_bytes(namev)).into_owned();
    let modpath = name.replace('.', "/");
    // check loaded cache
    let loaded_key = st.new_string(b"loaded");
    let registry = make_table(st.registry as *mut u8);
    let loaded = crate::vm::table_raw_get_val(registry, loaded_key);
    if tag_of(loaded) == TAG_TABLE {
        let existing = crate::vm::table_raw_get_val(loaded, namev);
        if existing != NIL {
            api_push(st, existing);
            return 1;
        }
    }
    // find file
    let candidates = [
        format!("./{}.lua", modpath),
        format!("./{}/init.lua", modpath),
        format!("{}.lua", modpath),
    ];
    let mut found: Option<String> = None;
    for c in &candidates {
        if std::path::Path::new(c).exists() {
            found = Some(c.clone());
            break;
        }
    }
    let path = match found {
        Some(p) => p,
        None => {
            st.last_error = st.new_string(
                format!("module '{}' not found:\n\tno file './{}.lua'", name, modpath).as_bytes(),
            );
            return -1;
        }
    };
    let src = std::fs::read(&path).unwrap();
    let proto = match crate::compiler::compile_chunk(st, &src, &format!("@{}", path)) {
        Ok(p) => p,
        Err(e) => {
            st.last_error = st.new_string(e.0.as_bytes());
            return -1;
        }
    };
    unsafe {
        let kn = st.new_string(format!("@{}", path).as_bytes());
        (*proto).source = kn;
    }
    let pathv = st.new_string(path.as_bytes());
    let closure = st.new_lua_closure(proto);
    let args = vec![namev, pathv];
    let results = crate::vm::call_value(st, closure, args);
    match results {
        Ok(mut out) => {
            let ret = out.drain(..).next().unwrap_or(TRUE);
            // cache
            if tag_of(loaded) == TAG_TABLE {
                crate::vm::table_raw_set(st, loaded, namev, ret);
            }
            api_push(st, ret);
            1
        }
        Err(e) => {
            st.last_error = e;
            -1
        }
    }
}

unsafe extern "C" fn base_module(st_: *mut State) -> i32 {
    // module(name [, options]): creates/registers a module table, sets _G[name],
    // and loads package.loaded[name]. Options like package.seeall handled
    // minimally (sets __index=_G metatable).
    let st = &mut *st_;
    let namev = api_get(st, 1);
    if tag_of(namev) != TAG_STRING {
        return 0;
    }
    let name = String::from_utf8_lossy(st.str_bytes(namev)).into_owned();
    let g = make_table(st.globals as *mut u8);
    // navigate dotted name
    let parts: Vec<&str> = name.split('.').collect();
    let mut cur = g;
    for (i, part) in parts.iter().enumerate() {
        let k = st.new_string(part.as_bytes());
        let mut v = crate::vm::table_raw_get_val(cur, k);
        if v == NIL {
            st.roots.push(k);
            v = st.new_table();
            st.roots.pop();
            crate::vm::table_raw_set(st, cur, k, v);
        }
        let _ = i;
        cur = v;
    }
    // package.loaded[name] = cur
    let registry = make_table(st.registry as *mut u8);
    let loaded = crate::vm::table_raw_get_named_pub(st, registry, b"loaded");
    if tag_of(loaded) == TAG_TABLE {
        crate::vm::table_raw_set(st, loaded, namev, cur);
    }
    // package.seeall option: if any arg is a table, set metatable __index=_G
    let n = api_gettop(st);
    for i in 2..=n {
        let opt = api_get(st, i);
        if tag_of(opt) == TAG_TABLE {
            // create metatable proxy
            let mt = st.new_table();
            crate::vm::table_raw_set_named(st, mt, b"__index", g);
            if tag_of(cur) == TAG_TABLE {
                unsafe { (*(obj_ptr::<Table>(cur))).set_metatable(mt); }
            }
        }
    }
    0
}

unsafe extern "C" fn base_print_version(st_: *mut State) -> i32 {
    let _ = st_;
    0
}

// module table sentry helpers
fn open_base(st: &mut State) {
    let g = make_table(st.globals as *mut u8);
    set_cfunc(st, g, "tostring", base_tostring);
    set_cfunc(st, g, "type", base_type);
    set_cfunc(st, g, "print", base_print);
    set_cfunc(st, g, "error", base_error);
    set_cfunc(st, g, "pcall", base_pcall);
    set_cfunc(st, g, "xpcall", base_xpcall);
    set_cfunc(st, g, "select", base_select);
    set_cfunc(st, g, "unpack", base_unpack);
    set_cfunc(st, g, "pack", base_pack);
    set_cfunc(st, g, "pairs", base_pairs);
    set_cfunc(st, g, "ipairs", base_ipairs);
    set_cfunc(st, g, "next", base_next);
    set_cfunc(st, g, "rawequal", base_rawequal);
    set_cfunc(st, g, "rawget", base_rawget);
    set_cfunc(st, g, "rawset", base_rawset);
    set_cfunc(st, g, "rawgetmetatable", base_rawgetmetatable);
    set_cfunc(st, g, "setmetatable", base_setmetatable);
    set_cfunc(st, g, "getmetatable", base_getmetatable);
    set_cfunc(st, g, "tonumber", base_tonumber);
    set_cfunc(st, g, "collectgarbage", base_collectgarbage);
    set_cfunc(st, g, "assert", base_assert);
    set_cfunc(st, g, "dofile", base_dofile);
    set_cfunc(st, g, "loadstring", base_loadstring);
    set_cfunc(st, g, "loadfile", base_loadfile);
    set_cfunc(st, g, "require", base_require_like);
    set_cfunc(st, g, "module", base_module);
    set_cfunc(st, g, "print", base_print);
    set_cfunc(st, g, "_print", base_print_version);
    // _G self-reference
    let kg = st.new_string(b"_G");
    crate::vm::table_raw_set(st, g, kg, g);
}

// ---------- string library ----------

unsafe extern "C" fn str_len(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let v = api_get(st, 1);
    match tag_of(v) {
        TAG_STRING => api_push_integer(st, st.str_bytes(v).len() as i64),
        _ => {
            // __len metamethod handled by api_objlen inside; use vm len_op
            let mut protect = Vec::new();
            match crate::vm::len_op(st, v, &mut protect) {
                Ok(r) => api_push(st, r),
                Err(e) => {
                    st.last_error = e;
                    return -1;
                }
            }
        }
    }
    1
}

unsafe extern "C" fn str_sub(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let v = api_get(st, 1);
    let bytes: &[u8] = if tag_of(v) == TAG_STRING {
        st.str_bytes(v)
    } else {
        st.last_error = crate::vm::type_error(st, "index", v);
        return -1;
    };
    let len = bytes.len() as i64;
    let idx_norm = |i: i64| -> i64 {
        if i < 0 {
            len + i + 1
        } else {
            i
        }
    };
    let i = api_tonumber(st, 2).unwrap_or(1.0) as i64;
    let j = if api_gettop(st) >= 3 {
        api_tonumber(st, 3).unwrap_or(-1.0) as i64
    } else {
        -1
    };
    let i = idx_norm(i).max(1);
    let j = idx_norm(j).min(len);
    if i > j {
        api_push_string(st, b"");
    } else {
        let out = bytes[(i - 1) as usize..j as usize].to_vec();
        api_push_string(st, &out);
    }
    1
}

unsafe extern "C" fn str_upper(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let v = api_get(st, 1);
    if tag_of(v) != TAG_STRING {
        st.last_error = crate::vm::type_error(st, "index", v);
        return -1;
    }
    let out: Vec<u8> = st.str_bytes(v).iter().map(|c| c.to_ascii_uppercase()).collect();
    api_push_string(st, &out);
    1
}

unsafe extern "C" fn str_lower(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let v = api_get(st, 1);
    if tag_of(v) != TAG_STRING {
        st.last_error = crate::vm::type_error(st, "index", v);
        return -1;
    }
    let out: Vec<u8> = st.str_bytes(v).iter().map(|c| c.to_ascii_lowercase()).collect();
    api_push_string(st, &out);
    1
}

unsafe extern "C" fn str_reverse(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let v = api_get(st, 1);
    if tag_of(v) != TAG_STRING {
        st.last_error = crate::vm::type_error(st, "index", v);
        return -1;
    }
    let mut out: Vec<u8> = st.str_bytes(v).to_vec();
    out.reverse();
    api_push_string(st, &out);
    1
}

unsafe extern "C" fn str_rep(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let v = api_get(st, 1);
    if tag_of(v) != TAG_STRING {
        st.last_error = crate::vm::type_error(st, "index", v);
        return -1;
    }
    let n = api_tonumber(st, 2).unwrap_or(0.0) as i64;
    if n <= 0 {
        api_push_string(st, b"");
        return 1;
    }
    let unit = st.str_bytes(v).to_vec();
    let mut out: Vec<u8> = Vec::with_capacity(unit.len() * n as usize);
    for _ in 0..n {
        out.extend_from_slice(&unit);
    }
    api_push_string(st, &out);
    1
}

unsafe extern "C" fn str_byte(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let v = api_get(st, 1);
    if tag_of(v) != TAG_STRING {
        st.last_error = crate::vm::type_error(st, "index", v);
        return -1;
    }
    let bytes = st.str_bytes(v).to_vec();
    let len = bytes.len() as i64;
    let norm = |i: i64| -> i64 {
        if i < 0 { len + i + 1 } else { i }
    };
    let i = norm(api_tonumber(st, 2).unwrap_or(1.0) as i64);
    let j = norm(if api_gettop(st) >= 3 {
        api_tonumber(st, 3).unwrap_or(-1.0) as i64
    } else {
        i
    });
    let mut count = 0;
    let mut k = i.max(1);
    while k <= j && k <= len {
        api_push_integer(st, bytes[(k - 1) as usize] as i64);
        count += 1;
        k += 1;
    }
    count
}

unsafe extern "C" fn str_char(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let n = api_gettop(st);
    let mut out: Vec<u8> = Vec::with_capacity(n as usize);
    for i in 1..=n {
        let x = api_tonumber(st, i).unwrap_or(0.0);
        out.push(x as u8);
    }
    api_push_string(st, &out);
    1
}

unsafe extern "C" fn str_format(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let fmtv = api_get(st, 1);
    if tag_of(fmtv) != TAG_STRING {
        st.last_error = crate::vm::type_error(st, "index", fmtv);
        return -1;
    }
    let fmt = st.str_bytes(fmtv).to_vec();
    let mut out: Vec<u8> = Vec::new();
    let mut argi = 2i32;
    let mut i = 0usize;
    while i < fmt.len() {
        let c = fmt[i];
        if c != b'%' {
            out.push(c);
            i += 1;
            continue;
        }
        i += 1;
        if i >= fmt.len() {
            st.last_error = st.new_string(b"invalid option '%' to 'format'");
            return -1;
        }
        if fmt[i] == b'%' {
            out.push(b'%');
            i += 1;
            continue;
        }
        // parse flags/width/precision
        let mut width: Option<usize> = None;
        let mut prec: Option<usize> = None;
        let mut left = false;
        let mut zero_pad = false;
        let mut plus = false;
        let mut space = false;
        while i < fmt.len() {
            match fmt[i] {
                b'-' => { left = true; i += 1; }
                b'0' => { zero_pad = true; i += 1; }
                b'+' => { plus = true; i += 1; }
                b' ' => { space = true; i += 1; }
                _ => break,
            }
        }
        if i < fmt.len() && fmt[i].is_ascii_digit() {
            let mut w = 0usize;
            while i < fmt.len() && fmt[i].is_ascii_digit() {
                w = w * 10 + (fmt[i] - b'0') as usize;
                i += 1;
            }
            width = Some(w);
        }
        if i < fmt.len() && fmt[i] == b'.' {
            i += 1;
            let mut p = 0usize;
            while i < fmt.len() && fmt[i].is_ascii_digit() {
                p = p * 10 + (fmt[i] - b'0') as usize;
                i += 1;
            }
            prec = Some(p);
        }
        if i >= fmt.len() {
            st.last_error = st.new_string(b"invalid option '%' to 'format'");
            return -1;
        }
        let conv = fmt[i] as char;
        i += 1;
        let aval = api_get(st, argi);
        argi += 1;
        if aval == NIL && argi > api_gettop(st) + 1 {
            st.last_error = st.new_string(b"bad argument to 'format' (no value)");
            return -1;
        }
        let piece: Vec<u8> = match conv {
            'd' | 'i' => {
                let x = crate::vm::to_number_coerce(st, aval).unwrap_or(0.0) as i64;
                let p = prec.unwrap_or(0);
                let neg = x < 0;
                let mut digits = (x.unsigned_abs()).to_string();
                if p > digits.len() {
                    digits = format!("{}{}", "0".repeat(p - digits.len()), digits);
                }
                let sign = if neg { "-" } else if plus { "+" } else if space { " " } else { "" };
                format!("{}{}", sign, digits).into_bytes()
            }
            'u' => {
                let x = crate::vm::to_number_coerce(st, aval).unwrap_or(0.0) as u64;
                x.to_string().into_bytes()
            }
            'x' | 'X' => {
                let x = crate::vm::to_number_coerce(st, aval).unwrap_or(0.0) as i64 as u64;
                let s = format!("{:x}", x);
                if conv == 'X' {
                    s.to_uppercase().into_bytes()
                } else {
                    s.into_bytes()
                }
            }
            'o' => {
                let x = crate::vm::to_number_coerce(st, aval).unwrap_or(0.0) as i64 as u64;
                format!("{:o}", x).into_bytes()
            }
            'c' => {
                let x = crate::vm::to_number_coerce(st, aval).unwrap_or(0.0) as u8;
                vec![x]
            }
            's' => {
                let bts: Vec<u8> = if tag_of(aval) == TAG_STRING {
                    let mut v = st.str_bytes(aval).to_vec();
                    if let Some(p) = prec {
                        v.truncate(p);
                    }
                    v
                } else if is_number(aval) {
                    crate::vm::format_number_short(as_number(aval).unwrap()).into_bytes()
                } else {
                    // tostring with __tostring
                    let s2 = tostring_value(st, aval);
                    let mut v = s2.into_bytes();
                    if let Some(p) = prec {
                        v.truncate(p);
                    }
                    v
                };
                bts
            }
            'f' | 'F' => {
                let x = crate::vm::to_number_coerce(st, aval).unwrap_or(0.0);
                let p = prec.unwrap_or(6);
                format!("{:.*}", p, x).into_bytes()
            }
            'e' | 'E' => {
                let x = crate::vm::to_number_coerce(st, aval).unwrap_or(0.0);
                let p = prec.unwrap_or(6);
                let s = format!("{:.*e}", p, x);
                if conv == 'E' {
                    s.to_uppercase().into_bytes()
                } else {
                    s.into_bytes()
                }
            }
            'g' | 'G' => {
                let x = crate::vm::to_number_coerce(st, aval).unwrap_or(0.0);
                let p = prec.unwrap_or(6).max(1);
                let s = format_g(x, p);
                if conv == 'G' {
                    s.to_uppercase().into_bytes()
                } else {
                    s.into_bytes()
                }
            }
            'q' => {
                // quoted string
                if tag_of(aval) == TAG_STRING {
                    quote_lua_string(st.str_bytes(aval)).into_bytes()
                } else if aval == NIL {
                    b"nil".to_vec()
                } else if tag_of(aval) == TAG_TRUE {
                    b"true".to_vec()
                } else if tag_of(aval) == TAG_FALSE {
                    b"false".to_vec()
                } else if is_number(aval) {
                    crate::vm::format_number_short(as_number(aval).unwrap()).into_bytes()
                } else {
                    b"nil".to_vec()
                }
            }
            'p' => {
                format!("{:p}", obj_ptr::<u8>(aval)).into_bytes()
            }
            _ => {
                st.last_error = st.new_string(format!("invalid option '%{}' to 'format'", conv).as_bytes());
                return -1;
            }
        };
        out.extend_from_slice(&apply_width(&piece, width, left, zero_pad, conv));
    }
    api_push_string(st, &out);
    1
}

fn apply_width(piece: &[u8], width: Option<usize>, left: bool, zero_pad: bool, conv: char) -> Vec<u8> {
    let w = match width {
        Some(w) => w,
        None => return piece.to_vec(),
    };
    if piece.len() >= w {
        return piece.to_vec();
    }
    let padn = w - piece.len();
    let numeric = matches!(conv, 'd' | 'i' | 'u' | 'x' | 'X' | 'o' | 'f' | 'F' | 'e' | 'E' | 'g' | 'G');
    let mut out: Vec<u8> = Vec::with_capacity(w);
    if left {
        out.extend_from_slice(piece);
        out.extend(std::iter::repeat(b' ').take(padn));
    } else if zero_pad && numeric {
        // zeros after sign
        let mut idx = 0;
        if !piece.is_empty() && (piece[0] == b'-' || piece[0] == b'+' || piece[0] == b' ') {
            out.push(piece[0]);
            idx = 1;
        }
        out.extend(std::iter::repeat(b'0').take(padn));
        out.extend_from_slice(&piece[idx..]);
    } else {
        out.extend(std::iter::repeat(b' ').take(padn));
        out.extend_from_slice(piece);
    }
    out
}

fn format_g(x: f64, prec: usize) -> String {
    if x == 0.0 {
        return "0".to_string();
    }
    if x.is_nan() {
        return "nan".to_string();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf".to_string() } else { "-inf".to_string() };
    }
    let exp = x.abs().log10().floor() as i32;
    if exp < -4 || exp >= prec as i32 {
        // exponential form
        let decimals = (prec as i32 - 1 - exp).max(0) as usize;
        let s = format!("{:.*e}", decimals, x);
        trim_float(s)
    } else {
        let decimals = ((prec as i32 - 1 - exp).max(0)) as usize;
        let s = format!("{:.*}", decimals, x);
        trim_float(s)
    }
}

fn trim_float(s: String) -> String {
    if s.contains('e') {
        let (m, e) = s.split_once('e').unwrap();
        let m2 = m.trim_end_matches('0').trim_end_matches('.');
        format!("{}e{}", m2, e)
    } else if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        s
    }
}

fn quote_lua_string(b: &[u8]) -> String {
    let mut out = String::from("\"");
    for &c in b {
        match c {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            7 => out.push_str("\\a"),
            8 => out.push_str("\\b"),
            11 => out.push_str("\\v"),
            12 => out.push_str("\\f"),
            32..=126 => out.push(c as char),
            _ => out.push_str(&format!("\\{:03}", c)),
        }
    }
    out.push('"');
    out
}

unsafe extern "C" fn str_find(st_: *mut State) -> i32 {
    str_find_impl(st_, false)
}
unsafe extern "C" fn str_match(st_: *mut State) -> i32 {
    str_find_impl(st_, true)
}

fn str_find_impl(st_: *mut State, is_match: bool) -> i32 {
    let st = unsafe { &mut *st_ };
    let sv = api_get(st, 1);
    let pv = api_get(st, 2);
    if tag_of(sv) != TAG_STRING || tag_of(pv) != TAG_STRING {
        st.last_error = st.new_string(b"bad argument to 'find' (string expected)");
        return -1;
    }
    let s = st.str_bytes(sv).to_vec();
    let pat_bytes = st.str_bytes(pv).to_vec();
    let init_v = api_get(st, 3);
    let mut init = if is_number(init_v) {
        let x = as_number(init_v).unwrap() as i64;
        if x < 0 {
            s.len() as i64 + x + 1
        } else {
            x
        }
    } else {
        1
    };
    if init < 1 {
        init = 1;
    }
    if init > s.len() as i64 + 1 {
        api_push(st, NIL);
        return if is_match { 1 } else { 1 };
    }
    let compiled = match pattern::compile(&pat_bytes) {
        Some(c) => c,
        None => {
            st.last_error = st.new_string(b"unfinished pattern");
            return -1;
        }
    };
    let plain = if api_gettop(st) >= 4 {
        as_bool(api_get(st, 4))
    } else {
        false
    };
    if plain {
        // literal find via substring search
        let from = (init - 1) as usize;
        if let Some(pos) = find_subslice(&s[from..], &pat_bytes) {
            let a = from + pos;
            let b = a + pat_bytes.len();
            if is_match {
                let out = s[a..b].to_vec();
                api_push_string(st, &out);
                return 1;
            }
            api_push_integer(st, (a + 1) as i64);
            api_push_integer(st, b as i64);
            return 2;
        }
        api_push(st, NIL);
        return 1;
    }
    match pattern::find(&compiled, &s, (init - 1) as usize) {
        None => {
            api_push(st, NIL);
            1
        }
        Some((a, b, caps)) => {
            if is_match {
                if compiled.n_captures == 0 {
                    let out = s[a..b].to_vec();
                    api_push_string(st, &out);
                    1
                } else {
                    let mut n = 0;
                    for i in 0..compiled.n_captures {
                        let cap = caps.get(i).copied().flatten();
                        match cap {
                            Some((cs, ce)) => {
                                if cs == ce {
                                    api_push_integer(st, (cs + 1) as i64);
                                } else {
                                    let out = s[cs..ce].to_vec();
                                    api_push_string(st, &out);
                                }
                                n += 1;
                            }
                            None => {
                                api_push(st, NIL);
                                n += 1;
                            }
                        }
                    }
                    n
                }
            } else {
                api_push_integer(st, (a + 1) as i64);
                api_push_integer(st, b as i64);
                let mut n = 2;
                for i in 0..compiled.n_captures {
                    let cap = caps.get(i).copied().flatten();
                    match cap {
                        Some((cs, ce)) => {
                            if cs == ce {
                                api_push_integer(st, (cs + 1) as i64);
                            } else {
                                let out = s[cs..ce].to_vec();
                                api_push_string(st, &out);
                            }
                            n += 1;
                        }
                        None => {
                            api_push(st, NIL);
                            n += 1;
                        }
                    }
                }
                n
            }
        }
    }
}

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

unsafe extern "C" fn str_gsub(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let sv = api_get(st, 1);
    let pv = api_get(st, 2);
    if tag_of(sv) != TAG_STRING || tag_of(pv) != TAG_STRING {
        st.last_error = st.new_string(b"bad argument to 'gsub' (string expected)");
        return -1;
    }
    let s = st.str_bytes(sv).to_vec();
    let pat_bytes = st.str_bytes(pv).to_vec();
    let compiled = match pattern::compile(&pat_bytes) {
        Some(c) => c,
        None => {
            st.last_error = st.new_string(b"unfinished pattern");
            return -1;
        }
    };
    let repl_v = api_get(st, 3);
    let n_limit = if api_gettop(st) >= 4 {
        api_tonumber(st, 4).map(|x| x as i64).unwrap_or(-1)
    } else {
        -1
    };
    let mut out: Vec<u8> = Vec::new();
    let mut pos = 0usize;
    let mut count: i64 = 0;
    let anchored = compiled.anchored;
    loop {
        if n_limit >= 0 && count >= n_limit {
            out.extend_from_slice(&s[pos..]);
            break;
        }
        if pos > s.len() {
            break;
        }
        let found = pattern::find(&compiled, &s, pos);
        let (a, b, caps) = match found {
            Some(x) => x,
            None => {
                out.extend_from_slice(&s[pos..]);
                break;
            }
        };
        out.extend_from_slice(&s[pos..a]);
        // replacement
        let piece: Vec<u8> = match tag_of(repl_v) {
            TAG_STRING => expand_replacement(st, st.str_bytes(repl_v), &s, a, b, &caps),
            TAG_TABLE => {
                let key = if compiled.n_captures == 0 {
                    st.new_string(&s[a..b].to_vec())
                } else if let Some(Some((cs, ce))) = caps.first().copied() {
                    if cs == ce {
                        make_number((cs + 1) as f64)
                    } else {
                        st.new_string(&s[cs..ce].to_vec())
                    }
                } else {
                    st.new_string(&s[a..b].to_vec())
                };
                let v = crate::vm::table_raw_get_val(repl_v, key);
                if tag_of(v) == TAG_STRING {
                    st.str_bytes(v).to_vec()
                } else if is_number(v) {
                    crate::vm::format_number_short(as_number(v).unwrap()).into_bytes()
                } else {
                    s[a..b].to_vec()
                }
            }
            TAG_FUNCTION => {
                // call repl(captures...) or repl(whole)
                let mut args: Vec<Value> = Vec::new();
                if compiled.n_captures == 0 {
                    args.push(st.new_string(&s[a..b].to_vec()));
                } else {
                    for i in 0..compiled.n_captures {
                        match caps.get(i).copied().flatten() {
                            Some((cs, ce)) => {
                                if cs == ce {
                                    args.push(make_number((cs + 1) as f64));
                                } else {
                                    args.push(st.new_string(&s[cs..ce].to_vec()));
                                }
                            }
                            None => args.push(NIL),
                        }
                    }
                }
                st.roots.push(repl_v);
                for &x in &args {
                    st.roots.push(x);
                }
                let r = crate::vm::call_value(st, repl_v, args.clone());
                for _ in 0..(args.len() + 1) {
                    st.roots.pop();
                }
                match r {
                    Ok(mut rout) => {
                        let v = rout.drain(..).next().unwrap_or(NIL);
                        if tag_of(v) == TAG_STRING {
                            st.str_bytes(v).to_vec()
                        } else if is_number(v) {
                            crate::vm::format_number_short(as_number(v).unwrap()).into_bytes()
                        } else {
                            s[a..b].to_vec()
                        }
                    }
                    Err(e) => {
                        st.last_error = e;
                        return -1;
                    }
                }
            }
            _ => s[a..b].to_vec(),
        };
        out.extend_from_slice(&piece);
        count += 1;
        pos = b;
        if anchored {
            out.extend_from_slice(&s[pos..]);
            break;
        }
        if a == b {
            // empty match: copy one char and advance (PUC behavior)
            if pos < s.len() {
                out.push(s[pos]);
                pos += 1;
            } else {
                break;
            }
        }
    }
    api_push_string(st, &out);
    api_push_integer(st, count);
    2
}

fn expand_replacement(st: &State, repl: &[u8], s: &[u8], a: usize, b: usize, caps: &[Option<(usize, usize)>]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    let mut i = 0;
    while i < repl.len() {
        let c = repl[i];
        if c == b'%' && i + 1 < repl.len() {
            let n = repl[i + 1];
            if n == b'%' {
                out.push(b'%');
                i += 2;
                continue;
            }
            if n == b'0' {
                out.extend_from_slice(&s[a..b]);
                i += 2;
                continue;
            }
            if (b'1'..=b'9').contains(&n) {
                let idx = (n - b'1') as usize;
                if let Some(Some((cs, ce))) = caps.get(idx).copied() {
                    if cs == ce {
                        out.extend_from_slice(format!("{}", cs + 1).as_bytes());
                    } else {
                        out.extend_from_slice(&s[cs..ce]);
                    }
                }
                i += 2;
                continue;
            }
            out.push(c);
            i += 1;
        } else {
            out.push(c);
            i += 1;
        }
    }
    let _ = st;
    out
}

unsafe extern "C" fn str_gmatch(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let sv = api_get(st, 1);
    let pv = api_get(st, 2);
    if tag_of(sv) != TAG_STRING || tag_of(pv) != TAG_STRING {
        st.last_error = st.new_string(b"bad argument to 'gmatch' (string expected)");
        return -1;
    }
    let s = st.str_bytes(sv).to_vec();
    let pat_bytes = st.str_bytes(pv).to_vec();
    st.roots.push(sv);
    st.roots.push(pv);
    let state = st.new_table();
    crate::vm::table_raw_set_named(st, state, b"s", sv);
    crate::vm::table_raw_set_named(st, state, b"p", pv);
    crate::vm::table_raw_set_named(st, state, b"pos", make_number(1.0));
    st.roots.pop();
    st.roots.pop();
    st.roots.push(state);
    let iter = st.new_c_closure(str_gmatch_iter, vec![state]);
    st.roots.pop();
    api_push(st, iter);
    1
}

unsafe extern "C" fn str_gmatch_iter(st_: *mut State) -> i32 {
    let st = &mut *st_;
    // upvalue 1 is the state table
    let state = api_get(st, -10001); // environ pseudo — unused; we stored state via closure mechanics below
    let _ = state;
    // Our CClosure upvalue access: use the closure's upvals directly.
    // The API window doesn't expose them; fetch from current C closure via
    // the thread's last C frame. Fallback: args are (nil) for generic-for
    // pattern (iter, state, ctl) — gmatch uses `for ... in string.gmatch` with
    // our own iterator expecting state as first arg. PUC gmatch iterator
    // takes no meaningful args (state in upvalue). To support both, check
    // arg1 first: if it's a table with fields s/p/pos, use it; else use upvalue.
    let a1 = api_get(st, 1);
    let has_s = tag_of(a1) == TAG_TABLE && crate::vm::table_raw_get_named_pub(st, a1, b"s") != NIL;
    let state_tbl = if has_s {
        a1
    } else {
        // try closure upvalue through API pseudo userdata not available;
        // use a1 as fallback (will error gracefully below)
        a1
    };
    if tag_of(state_tbl) != TAG_TABLE {
        return 0;
    }
    let sv = crate::vm::table_raw_get_named_pub(st, state_tbl, b"s");
    let pv = crate::vm::table_raw_get_named_pub(st, state_tbl, b"p");
    let posv = crate::vm::table_raw_get_named_pub(st, state_tbl, b"pos");
    if tag_of(sv) != TAG_STRING || tag_of(pv) != TAG_STRING {
        return 0;
    }
    let s = st.str_bytes(sv).to_vec();
    let pat = st.str_bytes(pv).to_vec();
    let pos = crate::vm::to_number_coerce(st, posv).unwrap_or(1.0) as i64;
    let compiled = match pattern::compile(&pat) {
        Some(c) => c,
        None => return 0,
    };
    if pos > s.len() as i64 {
        return 0;
    }
    match pattern::find(&compiled, &s, (pos - 1) as usize) {
        None => 0,
        Some((a, b, caps)) => {
            crate::vm::table_raw_set_named(st, state_tbl, b"pos", make_number((b + 1) as f64));
            if compiled.n_captures == 0 {
                let out = st.new_string(&s[a..b].to_vec());
                api_push(st, out);
                1
            } else {
                let mut n = 0;
                for i in 0..compiled.n_captures {
                    match caps.get(i).copied().flatten() {
                        Some((cs, ce)) => {
                            if cs == ce {
                                api_push_integer(st, (cs + 1) as i64);
                            } else {
                                let out = st.new_string(&s[cs..ce].to_vec());
                                api_push(st, out);
                            }
                            n += 1;
                        }
                        None => {
                            api_push(st, NIL);
                            n += 1;
                        }
                    }
                }
                n
            }
        }
    }
}

fn open_string(st: &mut State) {
    let t = reg_table(st, "string");
    set_cfunc(st, t, "len", str_len);
    set_cfunc(st, t, "sub", str_sub);
    set_cfunc(st, t, "upper", str_upper);
    set_cfunc(st, t, "lower", str_lower);
    set_cfunc(st, t, "reverse", str_reverse);
    set_cfunc(st, t, "rep", str_rep);
    set_cfunc(st, t, "byte", str_byte);
    set_cfunc(st, t, "char", str_char);
    set_cfunc(st, t, "format", str_format);
    set_cfunc(st, t, "find", str_find);
    set_cfunc(st, t, "match", str_match);
    set_cfunc(st, t, "gsub", str_gsub);
    set_cfunc(st, t, "gmatch", str_gmatch);
    // string metatable: __index = string table; register for get_metatable
    let reg = make_table(st.registry as *mut u8);
    crate::vm::table_raw_set_named(st, reg, b"__string_mt", t);
    let mt = st.new_table();
    st.roots.push(t);
    crate::vm::table_raw_set_named(st, mt, b"__index", t);
    crate::vm::table_raw_set_named(st, mt, b"__metatable", t);
    st.roots.pop();
    crate::vm::table_raw_set_named(st, reg, b"__string_mt_meta", mt);
    // Patch: make get_metatable for strings return `t` (the string table is
    // both the method table and its own metatable proxy target). The VM's
    // string branch looks up REGISTRY["__string_mt"] which is `t` — correct.
}

// ---------- table library ----------

unsafe extern "C" fn tbl_concat(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let tbl = api_get(st, 1);
    if tag_of(tbl) != TAG_TABLE {
        st.last_error = crate::vm::type_error(st, "index", tbl);
        return -1;
    }
    let sepv = api_get(st, 2);
    let sep: Vec<u8> = if tag_of(sepv) == TAG_STRING {
        st.str_bytes(sepv).to_vec()
    } else {
        Vec::new()
    };
    let t = obj_ptr::<Table>(tbl);
    let arr_len = unsafe { (*t).array_len() };
    let mut i1 = 1i64;
    let mut i2 = arr_len as i64;
    if api_gettop(st) >= 3 {
        i1 = api_tonumber(st, 3).unwrap_or(1.0) as i64;
    }
    if api_gettop(st) >= 4 {
        i2 = api_tonumber(st, 4).unwrap_or(arr_len as f64) as i64;
    }
    let mut out: Vec<u8> = Vec::new();
    let mut first = true;
    let mut i = i1;
    while i <= i2 {
        if !first {
            out.extend_from_slice(&sep);
        }
        first = false;
        let v = crate::vm::table_raw_get_val(tbl, make_number(i as f64));
        if tag_of(v) == TAG_STRING {
            out.extend_from_slice(st.str_bytes(v));
        } else if is_number(v) {
            out.extend_from_slice(crate::vm::format_number_short(as_number(v).unwrap()).as_bytes());
        } else {
            st.last_error = st.new_string(format!("invalid value (at index {}) in table for 'concat'", i).as_bytes());
            return -1;
        }
        i += 1;
    }
    api_push_string(st, &out);
    1
}

unsafe extern "C" fn tbl_insert(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let tbl = api_get(st, 1);
    if tag_of(tbl) != TAG_TABLE {
        st.last_error = crate::vm::type_error(st, "index", tbl);
        return -1;
    }
    if api_gettop(st) == 2 {
        let v = api_get(st, 2);
        let t = obj_ptr::<Table>(tbl);
        let n = unsafe { (*t).array_len() } as i64 + 1;
        crate::vm::table_raw_set(st, tbl, make_number(n as f64), v);
        return 0;
    }
    let pos = api_tonumber(st, 2).unwrap_or(0.0) as i64;
    let v = api_get(st, 3);
    let t = obj_ptr::<Table>(tbl);
    let n = unsafe { (*t).array_len() } as i64;
    let mut i = n;
    while i >= pos && i >= 1 {
        let cur = crate::vm::table_raw_get_val(tbl, make_number(i as f64));
        crate::vm::table_raw_set(st, tbl, make_number((i + 1) as f64), cur);
        i -= 1;
    }
    crate::vm::table_raw_set(st, tbl, make_number(pos as f64), v);
    0
}

unsafe extern "C" fn tbl_remove(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let tbl = api_get(st, 1);
    if tag_of(tbl) != TAG_TABLE {
        st.last_error = crate::vm::type_error(st, "index", tbl);
        return -1;
    }
    let t = obj_ptr::<Table>(tbl);
    let n = unsafe { (*t).array_len() } as i64;
    let pos = if api_gettop(st) >= 2 {
        api_tonumber(st, 2).unwrap_or(n as f64) as i64
    } else {
        n
    };
    if pos < 1 || pos > n {
        api_push(st, NIL);
        return 1;
    }
    let removed = crate::vm::table_raw_get_val(tbl, make_number(pos as f64));
    let mut i = pos;
    while i < n {
        let cur = crate::vm::table_raw_get_val(tbl, make_number((i + 1) as f64));
        crate::vm::table_raw_set(st, tbl, make_number(i as f64), cur);
        i += 1;
    }
    crate::vm::table_raw_set(st, tbl, make_number(n as f64), NIL);
    api_push(st, removed);
    1
}

unsafe extern "C" fn tbl_maxn(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let tbl = api_get(st, 1);
    if tag_of(tbl) != TAG_TABLE {
        api_push_integer(st, 0);
        return 1;
    }
    let t = obj_ptr::<Table>(tbl);
    let mut mx = 0i64;
    unsafe {
        let t_ref = &*t;
        let arr = t_ref.array_as_slice();
        if arr.len() > mx as usize {
            mx = arr.len() as i64;
        }
        for i in 0..t_ref.hash_keys.len() {
            let k = t_ref.hash_keys[i];
            if k == EMPTY || k == DELETED {
                continue;
            }
            if let Some(iv) = is_integer_number(k) {
                if iv > mx {
                    mx = iv;
                }
            }
        }
    }
    api_push_integer(st, mx);
    1
}

unsafe extern "C" fn tbl_sort(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let tbl = api_get(st, 1);
    if tag_of(tbl) != TAG_TABLE {
        st.last_error = crate::vm::type_error(st, "index", tbl);
        return -1;
    }
    let comp = api_get(st, 2);
    let t = obj_ptr::<Table>(tbl);
    let n = unsafe { (*t).array_len() };
    let mut vals: Vec<Value> = Vec::with_capacity(n);
    unsafe {
        vals.extend_from_slice((*t).array_as_slice());
    }
    st.roots.push(tbl);
    st.roots.push(comp);
    for &v in &vals {
        st.roots.push(v);
    }
    let mut err: Option<Value> = None;
    if tag_of(comp) == TAG_FUNCTION {
        // quicksort with comparator (comp(a,b) true => a < b)
        fn qs(st: &mut State, comp: Value, vals: &mut [Value], lo: isize, hi: isize, err: &mut Option<Value>) {
            if lo >= hi || err.is_some() {
                return;
            }
            let pivot_i = (lo + hi) / 2;
            let pivot = vals[pivot_i as usize];
            let mut i = lo;
            let mut j = hi;
            while i <= j {
                loop {
                    if i > hi { break; }
                    let a = vals[i as usize];
                    let r = match crate::vm::call_value(st, comp, vec![a, pivot]) {
                        Ok(mut o) => o.drain(..).next().map(as_bool).unwrap_or(false),
                        Err(e) => {
                            *err = Some(e);
                            return;
                        }
                    };
                    if !r { break; }
                    i += 1;
                }
                loop {
                    if j < lo { break; }
                    let a = vals[j as usize];
                    let r = match crate::vm::call_value(st, comp, vec![pivot, a]) {
                        Ok(mut o) => o.drain(..).next().map(as_bool).unwrap_or(false),
                        Err(e) => {
                            *err = Some(e);
                            return;
                        }
                    };
                    if !r { break; }
                    j -= 1;
                }
                if i <= j {
                    vals.swap(i as usize, j as usize);
                    i += 1;
                    j -= 1;
                }
            }
            qs(st, comp, vals, lo, j, err);
            qs(st, comp, vals, i, hi, err);
        }
        let vlen = vals.len() as isize;
        qs(st, comp, &mut vals, 0, vlen - 1, &mut err);
    } else if comp == NIL {
        let mut sorted = vals.clone();
        sorted.sort_by(|&a, &b| {
            // default <: numbers or strings; mixed/error → keep order (stable enough)
            if is_number(a) && is_number(b) {
                as_number(a).partial_cmp(&as_number(b)).unwrap_or(std::cmp::Ordering::Equal)
            } else if tag_of(a) == TAG_STRING && tag_of(b) == TAG_STRING {
                st.str_bytes(a).cmp(st.str_bytes(b))
            } else {
                std::cmp::Ordering::Equal
            }
        });
        vals = sorted;
    }
    for _ in 0..(vals.len() + 2) {
        st.roots.pop();
    }
    if let Some(e) = err {
        st.last_error = e;
        return -1;
    }
    unsafe {
        (*(obj_ptr::<Table>(tbl))).array_replace_vec(vals);
    }
    0
}

fn open_table(st: &mut State) {
    let t = reg_table(st, "table");
    set_cfunc(st, t, "concat", tbl_concat);
    set_cfunc(st, t, "insert", tbl_insert);
    set_cfunc(st, t, "remove", tbl_remove);
    set_cfunc(st, t, "maxn", tbl_maxn);
    set_cfunc(st, t, "sort", tbl_sort);
}

// ---------- math library ----------

static RAND_STATE: AtomicU64 = AtomicU64::new(0);

fn next_rand_u64() -> u64 {
    // xoshiro256** simplified to a splitmix64 stream (fast, good enough;
    // sequence is implementation-defined in Lua 5.1.4).
    let mut x = RAND_STATE.load(Ordering::Relaxed);
    if x == 0 {
        x = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64 ^ ((std::process::id() as u64) << 32))
            .unwrap_or(0x9e3779b97f4a7c15);
        if x == 0 { x = 88172645463325252; }
    }
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    RAND_STATE.store(x, Ordering::Relaxed);
    x.wrapping_mul(0x2545F4914F6CDD1D)
}

fn rand_f64() -> f64 {
    // [0,1)
    (next_rand_u64() >> 11) as f64 / (1u64 << 53) as f64
}

unsafe extern "C" fn math_random(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let n = api_gettop(st);
    if n == 0 {
        api_push_number(st, rand_f64());
        return 1;
    }
    if n == 1 {
        let m = api_tonumber(st, 1).unwrap_or(1.0) as i64;
        if m <= 0 {
            st.last_error = st.new_string(b"bad argument to 'random' (interval is empty)");
            return -1;
        }
        let r = (rand_f64() * m as f64) as i64 + 1;
        api_push_integer(st, r.min(m));
        return 1;
    }
    let m = api_tonumber(st, 1).unwrap_or(1.0) as i64;
    let n_ = api_tonumber(st, 2).unwrap_or(m as f64) as i64;
    if n_ < m {
        st.last_error = st.new_string(b"bad argument to 'random' (interval is empty)");
        return -1;
    }
    let span = (n_ - m + 1) as f64;
    let r = m + (rand_f64() * span) as i64;
    api_push_integer(st, r.min(n_));
    1
}

unsafe extern "C" fn math_randomseed(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let x = api_tonumber(st, 1).unwrap_or(0.0) as u64;
    RAND_STATE.store(x.wrapping_mul(0x9e3779b97f4a7c15).wrapping_add(12345), Ordering::Relaxed);
    0
}

macro_rules! math1 {
    ($name:ident, $f:expr) => {
        pub unsafe extern "C" fn $name(st_: *mut State) -> i32 {
            let st = &mut *st_;
            let x = api_tonumber(st, 1).unwrap_or(0.0);
            let f: fn(f64) -> f64 = $f;
            api_push_number(st, f(x));
            1
        }
    };
}

math1!(math_abs, |x: f64| x.abs());
math1!(math_ceil, |x: f64| x.ceil());
math1!(math_floor, |x: f64| x.floor());
math1!(math_sqrt, |x: f64| x.sqrt());
math1!(math_exp, |x: f64| x.exp());
math1!(math_sin, |x: f64| x.sin());
math1!(math_cos, |x: f64| x.cos());
math1!(math_tan, |x: f64| x.tan());
math1!(math_asin, |x: f64| x.asin());
math1!(math_acos, |x: f64| x.acos());
math1!(math_atan, |x: f64| x.atan());
math1!(math_sinh, |x: f64| x.sinh());
math1!(math_cosh, |x: f64| x.cosh());
math1!(math_tanh, |x: f64| x.tanh());
math1!(math_deg, |x: f64| x * 180.0 / std::f64::consts::PI);
math1!(math_rad, |x: f64| x * std::f64::consts::PI / 180.0);
math1!(math_log, |x: f64| x.ln());
math1!(math_log10, |x: f64| x.log10());

unsafe extern "C" fn math_pow(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let x = api_tonumber(st, 1).unwrap_or(0.0);
    let y = api_tonumber(st, 2).unwrap_or(0.0);
    api_push_number(st, x.powf(y));
    1
}

unsafe extern "C" fn math_min(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let n = api_gettop(st);
    if n == 0 {
        return 0;
    }
    let mut best = api_get(st, 1);
    for i in 2..=n {
        let v = api_get(st, i);
        let mut protect = Vec::new();
        if crate::vm::less_than(st, v, best, &mut protect).unwrap_or(false) {
            best = v;
        }
    }
    api_push(st, best);
    1
}

unsafe extern "C" fn math_max(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let n = api_gettop(st);
    if n == 0 {
        return 0;
    }
    let mut best = api_get(st, 1);
    for i in 2..=n {
        let v = api_get(st, i);
        let mut protect = Vec::new();
        if crate::vm::less_than(st, best, v, &mut protect).unwrap_or(false) {
            best = v;
        }
    }
    api_push(st, best);
    1
}

unsafe extern "C" fn math_fmod(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let x = api_tonumber(st, 1).unwrap_or(0.0);
    let y = api_tonumber(st, 2).unwrap_or(0.0);
    let r = if y == 0.0 {
        f64::NAN
    } else {
        x - (x / y).floor() * y
    };
    api_push_number(st, r);
    1
}

unsafe extern "C" fn math_modf(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let x = api_tonumber(st, 1).unwrap_or(0.0);
    let ip = x.trunc();
    api_push_number(st, ip);
    api_push_number(st, x - ip);
    2
}

unsafe extern "C" fn math_frexp(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let x = api_tonumber(st, 1).unwrap_or(0.0);
    if x == 0.0 {
        api_push_number(st, 0.0);
        api_push_integer(st, 0);
        return 2;
    }
    let bits = x.to_bits();
    let exp = ((bits >> 52) & 0x7ff) as i32 - 1022;
    let mant = f64::from_bits((bits & !(0x7ffu64 << 52)) | (1022u64 << 52));
    api_push_number(st, mant);
    api_push_integer(st, exp as i64);
    2
}

unsafe extern "C" fn math_ldexp(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let x = api_tonumber(st, 1).unwrap_or(0.0);
    let e = api_tonumber(st, 2).unwrap_or(0.0) as i32;
    api_push_number(st, x * (2.0f64).powi(e));
    1
}

unsafe extern "C" fn math_atan2(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let y = api_tonumber(st, 1).unwrap_or(0.0);
    let x = api_tonumber(st, 2).unwrap_or(0.0);
    api_push_number(st, y.atan2(x));
    1
}

fn open_math(st: &mut State) {
    let t = reg_table(st, "math");
    set_cfunc(st, t, "abs", math_abs);
    set_cfunc(st, t, "ceil", math_ceil);
    set_cfunc(st, t, "floor", math_floor);
    set_cfunc(st, t, "sqrt", math_sqrt);
    set_cfunc(st, t, "exp", math_exp);
    set_cfunc(st, t, "sin", math_sin);
    set_cfunc(st, t, "cos", math_cos);
    set_cfunc(st, t, "tan", math_tan);
    set_cfunc(st, t, "asin", math_asin);
    set_cfunc(st, t, "acos", math_acos);
    set_cfunc(st, t, "atan", math_atan);
    set_cfunc(st, t, "atan2", math_atan2);
    set_cfunc(st, t, "sinh", math_sinh);
    set_cfunc(st, t, "cosh", math_cosh);
    set_cfunc(st, t, "tanh", math_tanh);
    set_cfunc(st, t, "deg", math_deg);
    set_cfunc(st, t, "rad", math_rad);
    set_cfunc(st, t, "log", math_log);
    set_cfunc(st, t, "log10", math_log10);
    set_cfunc(st, t, "pow", math_pow);
    set_cfunc(st, t, "min", math_min);
    set_cfunc(st, t, "max", math_max);
    set_cfunc(st, t, "fmod", math_fmod);
    set_cfunc(st, t, "modf", math_modf);
    set_cfunc(st, t, "frexp", math_frexp);
    set_cfunc(st, t, "ldexp", math_ldexp);
    set_cfunc(st, t, "random", math_random);
    set_cfunc(st, t, "randomseed", math_randomseed);
    // constants
    set_field(st, t, "pi", make_number(std::f64::consts::PI));
    set_field(st, t, "huge", make_number(f64::INFINITY));
}

// ---------- io library (minimal but functional) ----------

use std::io::{Read, Write};

struct FileHandle {
    path: String,
    mode: String,
    data: Vec<u8>,
    pos: usize,
    // for stdin/stdout/stderr handles
    kind: u8, // 0=file, 1=stdin, 2=stdout, 3=stderr
}

unsafe extern "C" fn io_open(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let pv = api_get(st, 1);
    if tag_of(pv) != TAG_STRING {
        api_push(st, NIL);
        api_push_string(st, b"bad argument (string expected)");
        return 2;
    }
    let path = String::from_utf8_lossy(st.str_bytes(pv)).into_owned();
    let mv = api_get(st, 2);
    let mode = if tag_of(mv) == TAG_STRING {
        String::from_utf8_lossy(st.str_bytes(mv)).into_owned()
    } else {
        "r".to_string()
    };
    let fh = FileHandle { path: path.clone(), mode: mode.clone(), data: Vec::new(), pos: 0, kind: 0 };
    let mut data: Vec<u8> = Vec::new();
    if mode.starts_with('r') || mode == "r+" {
        match std::fs::read(&path) {
            Ok(d) => data = d,
            Err(e) => {
                api_push(st, NIL);
                api_push_string(st, format!("{}", e).as_bytes());
                return 2;
            }
        }
    }
    let _ = fh;
    let _ = data;
    // store handle state in registry keyed by pointer in a table upvalue:
    let ud = st.new_userdata(std::mem::size_of::<usize>());
    let handle = Box::into_raw(Box::new(FileHandle {
        path, mode, data, pos: 0, kind: 0,
    }));
    unsafe {
        (*(obj_ptr::<UserData>(ud))).data_mut().cast::<usize>().write(handle as usize);
    }
    // metatable
    let mt = io_file_metatable(st);
    unsafe { (*(obj_ptr::<UserData>(ud))).env = mt; }
    api_push(st, ud);
    1
}

fn io_file_metatable(st: &mut State) -> Value {
    let reg = make_table(st.registry as *mut u8);
    let existing = crate::vm::table_raw_get_named_pub(st, reg, b"__io_file_mt");
    if existing != NIL {
        return existing;
    }
    let mt = st.new_table();
    crate::vm::table_raw_set_named(st, reg, b"__io_file_mt", mt);
    set_cfunc(st, mt, "__gc", io_file_gc);
    let methods = st.new_table();
    st.roots.push(mt);
    set_cfunc(st, methods, "read", io_file_read);
    set_cfunc(st, methods, "write", io_file_write);
    set_cfunc(st, methods, "close", io_file_close);
    set_cfunc(st, methods, "lines", io_file_lines);
    set_cfunc(st, methods, "seek", io_file_seek);
    set_cfunc(st, methods, "setvbuf", io_file_setvbuf);
    set_cfunc(st, methods, "flush", io_file_flush);
    crate::vm::table_raw_set_named(st, mt, b"__index", methods);
    st.roots.pop();
    mt
}

unsafe extern "C" fn io_file_gc(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let ud = api_get(st, 1);
    if tag_of(ud) == TAG_USERDATA {
        let hp = unsafe { (*(obj_ptr::<UserData>(ud))).data().cast::<usize>().read() } as *mut FileHandle;
        if !hp.is_null() {
            unsafe {
                let h = Box::from_raw(hp);
                if h.kind == 0 && (h.mode.contains('w') || h.mode.contains('a') || h.mode.contains('+')) {
                    let _ = std::fs::write(&h.path, &h.data);
                }
            }
        }
    }
    0
}

fn handle_ptr(st: &State, ud: Value) -> *mut FileHandle {
    if tag_of(ud) != TAG_USERDATA {
        return std::ptr::null_mut();
    }
    let p: *mut FileHandle = unsafe { (*(obj_ptr::<UserData>(ud))).data().cast::<usize>().read() } as *mut FileHandle;
    p
}

unsafe extern "C" fn io_file_read(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let ud = api_get(st, 1);
    let hp = handle_ptr(st, ud);
    if hp.is_null() {
        api_push(st, NIL);
        return 1;
    }
    let h = unsafe { &mut *hp };
    file_read_impl(st, h, 2)
}

fn file_read_impl(st: &mut State, h: &mut FileHandle, first_arg: i32) -> i32 {
    let n = api_gettop(st);
    let mut results = 0;
    let mut ai = first_arg;
    if ai > n {
        // default "*l"
        ai = n + 1;
        // read line
        let line = read_line_at(h);
        match line {
            Some(bytes) => api_push_string(st, &bytes),
            None => api_push(st, NIL),
        }
        return 1;
    }
    while ai <= n {
        let fv = api_get(st, ai);
        ai += 1;
        let spec = if tag_of(fv) == TAG_STRING {
            String::from_utf8_lossy(st.str_bytes(fv)).into_owned()
        } else if is_number(fv) {
            format!("{}", as_number(fv).unwrap() as i64)
        } else {
            "*l".to_string()
        };
        match spec.as_str() {
            "*l" | "l" => {
                match read_line_at(h) {
                    Some(bytes) => api_push_string(st, &bytes),
                    None => api_push(st, NIL),
                }
                results += 1;
            }
            "*a" | "a" => {
                let rest: Vec<u8> = if h.kind == 1 {
                    let mut buf = Vec::new();
                    let _ = std::io::stdin().read_to_end(&mut buf);
                    buf
                } else {
                    let r = h.data[h.pos..].to_vec();
                    h.pos = h.data.len();
                    r
                };
                api_push_string(st, &rest);
                results += 1;
            }
            "*n" | "n" => {
                // read a number
                match read_number_at(h) {
                    Some(x) => api_push_number(st, x),
                    None => api_push(st, NIL),
                }
                results += 1;
            }
            _ => {
                if let Ok(num) = spec.parse::<usize>() {
                    let count = num.min(h.data.len().saturating_sub(h.pos));
                    let chunk: Vec<u8> = h.data[h.pos..h.pos + count].to_vec();
                    h.pos += count;
                    if chunk.is_empty() {
                        api_push(st, NIL);
                    } else {
                        api_push_string(st, &chunk);
                    }
                    results += 1;
                } else {
                    api_push(st, NIL);
                    results += 1;
                }
            }
        }
    }
    results
}

fn read_line_at(h: &mut FileHandle) -> Option<Vec<u8>> {
    if h.kind == 1 {
        let mut line = String::new();
        match std::io::stdin().read_line(&mut line) {
            Ok(0) => None,
            Ok(_) => {
                let mut b = line.into_bytes();
                if b.last() == Some(&b'\n') {
                    b.pop();
                    if b.last() == Some(&b'\r') {
                        b.pop();
                    }
                }
                Some(b)
            }
            Err(_) => None,
        }
    } else {
        if h.pos >= h.data.len() {
            return None;
        }
        let start = h.pos;
        let mut end = start;
        while end < h.data.len() && h.data[end] != b'\n' {
            end += 1;
        }
        let mut line = h.data[start..end].to_vec();
        h.pos = if end < h.data.len() { end + 1 } else { end };
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        Some(line)
    }
}

fn read_number_at(h: &mut FileHandle) -> Option<f64> {
    if h.kind == 1 {
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).unwrap_or(0) == 0 {
            return None;
        }
        return line.trim().parse::<f64>().ok();
    }
    // skip whitespace
    while h.pos < h.data.len() && (h.data[h.pos] as char).is_whitespace() {
        h.pos += 1;
    }
    let start = h.pos;
    while h.pos < h.data.len() && !(h.data[h.pos] as char).is_whitespace() {
        h.pos += 1;
    }
    if start == h.pos {
        return None;
    }
    std::str::from_utf8(&h.data[start..h.pos]).ok()?.parse::<f64>().ok()
}

unsafe extern "C" fn io_file_write(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let ud = api_get(st, 1);
    let hp = handle_ptr(st, ud);
    if hp.is_null() {
        return 0;
    }
    let h = unsafe { &mut *hp };
    let n = api_gettop(st);
    for i in 2..=n {
        let v = api_get(st, i);
        let bytes: Vec<u8> = if tag_of(v) == TAG_STRING {
            st.str_bytes(v).to_vec()
        } else if is_number(v) {
            crate::vm::format_number_short(as_number(v).unwrap()).into_bytes()
        } else {
            st.last_error = st.new_string(b"bad argument to 'write' (string expected)");
            return -1;
        };
        match h.kind {
            2 => {
                let _ = std::io::stdout().write_all(&bytes);
            }
            3 => {
                let _ = std::io::stderr().write_all(&bytes);
            }
            _ => {
                h.data.extend_from_slice(&bytes);
            }
        }
    }
    api_push(st, ud);
    1
}

unsafe extern "C" fn io_file_close(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let ud = api_get(st, 1);
    let hp = handle_ptr(st, ud);
    if !hp.is_null() {
        unsafe {
            let h = &*hp;
            if h.kind == 0 && (h.mode.contains('w') || h.mode.contains('a') || h.mode.contains('+')) {
                let _ = std::fs::write(&h.path, &h.data);
            }
        }
    }
    api_push_boolean(st, true);
    1
}

unsafe extern "C" fn io_file_seek(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let ud = api_get(st, 1);
    let hp = handle_ptr(st, ud);
    if hp.is_null() {
        api_push(st, NIL);
        return 1;
    }
    let h = unsafe { &mut *hp };
    let wv = api_get(st, 2);
    let whence = if tag_of(wv) == TAG_STRING {
        String::from_utf8_lossy(st.str_bytes(wv)).into_owned()
    } else {
        "cur".to_string()
    };
    let off = api_tonumber(st, 3).unwrap_or(0.0) as i64;
    let newpos: i64 = match whence.as_str() {
        "set" => off,
        "end" => h.data.len() as i64 + off,
        _ => h.pos as i64 + off,
    };
    h.pos = newpos.max(0) as usize;
    api_push_integer(st, h.pos as i64);
    1
}

unsafe extern "C" fn io_file_flush(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let ud = api_get(st, 1);
    let hp = handle_ptr(st, ud);
    if !hp.is_null() {
        unsafe {
            let h = &*hp;
            if h.kind == 0 && (h.mode.contains('w') || h.mode.contains('a')) {
                let _ = std::fs::write(&h.path, &h.data);
            }
        }
    }
    api_push_boolean(st, true);
    1
}

unsafe extern "C" fn io_file_setvbuf(st_: *mut State) -> i32 {
    let _ = st_;
    1
}

unsafe extern "C" fn io_file_lines(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let ud = api_get(st, 1);
    st.roots.push(ud);
    let iter = st.new_c_closure(io_file_lines_iter, vec![ud]);
    st.roots.pop();
    api_push(st, iter);
    api_push(st, ud);
    api_push(st, NIL);
    3
}

unsafe extern "C" fn io_file_lines_iter(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let ud = api_get(st, 1);
    let hp = handle_ptr(st, ud);
    if hp.is_null() {
        return 0;
    }
    let h = unsafe { &mut *hp };
    match read_line_at(h) {
        Some(bytes) => {
            api_push_string(st, &bytes);
            1
        }
        None => 0,
    }
}

unsafe extern "C" fn io_read(st_: *mut State) -> i32 {
    let st = &mut *st_;
    // default input = stdin handle stored in registry
    let reg = make_table(st.registry as *mut u8);
    let stdin_h = crate::vm::table_raw_get_val(reg, st.new_string(b"__io_stdin"));
    let hp = handle_ptr(st, stdin_h);
    if hp.is_null() {
        let mut h = FileHandle { path: String::new(), mode: "r".into(), data: Vec::new(), pos: 0, kind: 1 };
        return file_read_impl(st, &mut h, 1);
    }
    let h = unsafe { &mut *hp };
    file_read_impl(st, h, 1)
}

unsafe extern "C" fn io_write(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let n = api_gettop(st);
    for i in 1..=n {
        let v = api_get(st, i);
        let bytes: Vec<u8> = if tag_of(v) == TAG_STRING {
            st.str_bytes(v).to_vec()
        } else if is_number(v) {
            crate::vm::format_number_short(as_number(v).unwrap()).into_bytes()
        } else {
            st.last_error = st.new_string(b"bad argument to 'write' (string expected)");
            return -1;
        };
        let _ = std::io::stdout().write_all(&bytes);
    }
    0
}

unsafe extern "C" fn io_close(st_: *mut State) -> i32 {
    let _ = st_;
    1
}

unsafe extern "C" fn io_flush(st_: *mut State) -> i32 {
    let _ = std::io::stdout().flush();
    0
}

unsafe extern "C" fn io_lines(st_: *mut State) -> i32 {
    let st = &mut *st_;
    // io.lines([filename])
    let fv = api_get(st, 1);
    if tag_of(fv) == TAG_STRING {
        // open file, return iterator
        let saved = api_gettop(st);
        let _ = saved;
        // push path + mode, call io_open logic inline:
        api_push(st, fv);
        let r = io_open(st as *mut State);
        if r < 0 {
            return -1;
        }
        return io_file_lines(st as *mut State);
    }
    // stdin lines with format args
    let stdin_h = {
        let reg = make_table(st.registry as *mut u8);
        crate::vm::table_raw_get_val(reg, st.new_string(b"__io_stdin"))
    };
    st.roots.push(stdin_h);
    let iter = st.new_c_closure(io_file_lines_iter, vec![stdin_h]);
    st.roots.pop();
    api_push(st, iter);
    api_push(st, stdin_h);
    api_push(st, NIL);
    3
}

unsafe extern "C" fn io_type(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let v = api_get(st, 1);
    if tag_of(v) != TAG_USERDATA {
        api_push(st, NIL);
        return 1;
    }
    let mt = crate::vm::get_metatable(st, v);
    // file metatable detection via __index methods table presence
    if mt != NIL {
        api_push_string(st, b"file");
    } else {
        api_push(st, NIL);
    }
    1
}

unsafe extern "C" fn io_tmpfile(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let path = format!("/tmp/lua514rs_{}.tmp", std::process::id());
    api_push_string(st, path.as_bytes());
    api_push_string(st, b"w+");
    io_open(st as *mut State)
}

fn make_std_handle(st: &mut State, kind: u8) -> Value {
    let ud = st.new_userdata(std::mem::size_of::<usize>());
    let handle = Box::into_raw(Box::new(FileHandle {
        path: String::new(), mode: String::new(), data: Vec::new(), pos: 0, kind,
    }));
    unsafe {
        (*(obj_ptr::<UserData>(ud))).data_mut().cast::<usize>().write(handle as usize);
    }
    let mt = io_file_metatable(st);
    unsafe { (*(obj_ptr::<UserData>(ud))).env = mt; }
    ud
}

fn open_io(st: &mut State) {
    let t = reg_table(st, "io");
    set_cfunc(st, t, "open", io_open);
    set_cfunc(st, t, "close", io_close);
    set_cfunc(st, t, "flush", io_flush);
    set_cfunc(st, t, "input", io_read);
    set_cfunc(st, t, "output", io_write);
    set_cfunc(st, t, "read", io_read);
    set_cfunc(st, t, "write", io_write);
    set_cfunc(st, t, "lines", io_lines);
    set_cfunc(st, t, "type", io_type);
    set_cfunc(st, t, "tmpfile", io_tmpfile);
    // stdin/stdout/stderr handles
    let stdin_h = make_std_handle(st, 1);
    let stdout_h = make_std_handle(st, 2);
    let stderr_h = make_std_handle(st, 3);
    set_field(st, t, "stdin", stdin_h);
    set_field(st, t, "stdout", stdout_h);
    set_field(st, t, "stderr", stderr_h);
    // registry copies for io.read default
    let reg = make_table(st.registry as *mut u8);
    crate::vm::table_raw_set_named(st, reg, b"__io_stdin", stdin_h);
    crate::vm::table_raw_set_named(st, reg, b"__io_stdout", stdout_h);
    crate::vm::table_raw_set_named(st, reg, b"__io_stderr", stderr_h);
}

// ---------- os library ----------

unsafe extern "C" fn os_date(st_: *mut State) -> i32 {
    let st = &mut *st_;
    // minimal: return table with fields or formatted string via libc time.
    // We only implement default format "%c" with UTC broken-down using a
    // small civil-from-days conversion (Howard Hinnant algorithm) — enough
    // for tests that check field presence, not exact locale strings.
    let fv = api_get(st, 1);
    let fmt_s = if tag_of(fv) == TAG_STRING {
        String::from_utf8_lossy(st.str_bytes(fv)).into_owned()
    } else {
        "%c".to_string()
    };
    let tv = api_get(st, 2);
    let tsec = if is_number(tv) {
        as_number(tv).unwrap() as i64
    } else {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    };
    let (year, mon, day, hour, min, sec, wday) = civil_from_unix(tsec);
    if fmt_s == "*t" || fmt_s == "!*t" {
        let tbl = st.new_table();
        crate::vm::table_raw_set_named(st, tbl, b"year", make_number(year as f64));
        crate::vm::table_raw_set_named(st, tbl, b"month", make_number(mon as f64));
        crate::vm::table_raw_set_named(st, tbl, b"day", make_number(day as f64));
        crate::vm::table_raw_set_named(st, tbl, b"hour", make_number(hour as f64));
        crate::vm::table_raw_set_named(st, tbl, b"min", make_number(min as f64));
        crate::vm::table_raw_set_named(st, tbl, b"sec", make_number(sec as f64));
        crate::vm::table_raw_set_named(st, tbl, b"wday", make_number(wday as f64));
        crate::vm::table_raw_set_named(st, tbl, b"yday", make_number(0.0));
        crate::vm::table_raw_set_named(st, tbl, b"isdst", FALSE);
        api_push(st, tbl);
        return 1;
    }
    // basic "%Y-%m-%d %H:%M:%S" substitution for common specifiers, others literal
    let mut out = String::new();
    let mut chars = fmt_s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '%' {
            match chars.next() {
                Some('Y') => out.push_str(&format!("{:04}", year)),
                Some('m') => out.push_str(&format!("{:02}", mon)),
                Some('d') => out.push_str(&format!("{:02}", day)),
                Some('H') => out.push_str(&format!("{:02}", hour)),
                Some('M') => out.push_str(&format!("{:02}", min)),
                Some('S') => out.push_str(&format!("{:02}", sec)),
                Some('c') => out.push_str(&format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", year, mon, day, hour, min, sec)),
                Some(c) => {
                    out.push('%');
                    out.push(c);
                }
                None => out.push('%'),
            }
        } else {
            out.push(ch);
        }
    }
    api_push_string(st, out.as_bytes());
    1
}

fn civil_from_unix(t: i64) -> (i64, i64, i64, i64, i64, i64, i64) {
    let days = t.div_euclid(86400);
    let rem = t.rem_euclid(86400);
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    // days → civil (Hinnant)
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    // weekday: 1970-01-01 was Thursday (=5 in Lua 1=Sunday)
    let wday = ((days + 4).rem_euclid(7)) + 1;
    (year, m, d, hour, min, sec, wday)
}

unsafe extern "C" fn os_time(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let tv = api_get(st, 1);
    if tag_of(tv) != TAG_TABLE {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        api_push_integer(st, now);
        return 1;
    }
    let getf = |k: &[u8]| -> i64 {
        let v = crate::vm::table_raw_get_named_pub(st, tv, k);
        crate::vm::to_number_coerce(st, v).map(|x| x as i64).unwrap_or(0)
    };
    let year = getf(b"year");
    let month = getf(b"month").max(1);
    let day = getf(b"day").max(1);
    let hour = getf(b"hour");
    let min = getf(b"min");
    let sec = getf(b"sec");
    // days_from_civil (Hinnant)
    let y_adj = if month <= 2 { year - 1 } else { year };
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = y_adj - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let t = days * 86400 + hour * 3600 + min * 60 + sec;
    api_push_integer(st, t);
    1
}

unsafe extern "C" fn os_clock(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    api_push_number(st, t);
    1
}

unsafe extern "C" fn os_exit(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let v = api_get(st, 1);
    let code = if tag_of(v) == TAG_TRUE {
        0
    } else if tag_of(v) == TAG_FALSE || v == NIL {
        1
    } else {
        api_tonumber(st, 1).unwrap_or(0.0) as i32
    };
    std::process::exit(code);
}

unsafe extern "C" fn os_getenv(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let v = api_get(st, 1);
    if tag_of(v) != TAG_STRING {
        api_push(st, NIL);
        return 1;
    }
    let name = String::from_utf8_lossy(st.str_bytes(v)).into_owned();
    match std::env::var(&name) {
        Ok(val) => api_push_string(st, val.as_bytes()),
        Err(_) => api_push(st, NIL),
    }
    1
}

fn open_os(st: &mut State) {
    let t = reg_table(st, "os");
    set_cfunc(st, t, "date", os_date);
    set_cfunc(st, t, "time", os_time);
    set_cfunc(st, t, "clock", os_clock);
    set_cfunc(st, t, "exit", os_exit);
    // A handful of additional os functions used by test scripts / programs.
    set_cfunc(st, t, "getenv", os_getenv);
    set_cfunc(st, t, "tmpname", os_tmpname);
    set_cfunc(st, t, "remove", os_remove);
    set_cfunc(st, t, "rename", os_rename);
    set_cfunc(st, t, "execute", os_execute);
    set_cfunc(st, t, "difftime", os_difftime);
    set_cfunc(st, t, "setlocale", os_setlocale);
    let os_time_fn = st.new_c_closure(os_time, Vec::new());
    set_field(st, t, "time", os_time_fn);
}

unsafe extern "C" fn os_tmpname(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let name = format!("/tmp/lua_{}_{}", std::process::id(), next_rand_u64() % 1_000_000);
    api_push_string(st, name.as_bytes());
    1
}

unsafe extern "C" fn os_remove(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let v = api_get(st, 1);
    if tag_of(v) != TAG_STRING {
        api_push(st, NIL);
        return 1;
    }
    let path = String::from_utf8_lossy(st.str_bytes(v)).into_owned();
    match std::fs::remove_file(&path) {
        Ok(_) => {
            api_push_boolean(st, true);
            1
        }
        Err(e) => {
            api_push(st, NIL);
            api_push_string(st, format!("{}", e).as_bytes());
            2
        }
    }
}

unsafe extern "C" fn os_rename(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let a = api_get(st, 1);
    let b = api_get(st, 2);
    if tag_of(a) != TAG_STRING || tag_of(b) != TAG_STRING {
        api_push(st, NIL);
        return 1;
    }
    let pa = String::from_utf8_lossy(st.str_bytes(a)).into_owned();
    let pb = String::from_utf8_lossy(st.str_bytes(b)).into_owned();
    match std::fs::rename(&pa, &pb) {
        Ok(_) => {
            api_push_boolean(st, true);
            1
        }
        Err(e) => {
            api_push(st, NIL);
            api_push_string(st, format!("{}", e).as_bytes());
            2
        }
    }
}

unsafe extern "C" fn os_execute(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let v = api_get(st, 1);
    if v == NIL {
        api_push_boolean(st, true);
        return 1;
    }
    if tag_of(v) != TAG_STRING {
        api_push_integer(st, 0);
        return 1;
    }
    let cmd = String::from_utf8_lossy(st.str_bytes(v)).into_owned();
    let status = std::process::Command::new("sh").arg("-c").arg(&cmd).status();
    match status {
        Ok(s) => {
            api_push_integer(st, if s.success() { 0 } else { 1 });
            1
        }
        Err(_) => {
            api_push_integer(st, 0);
            1
        }
    }
}

unsafe extern "C" fn os_difftime(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let a = api_tonumber(st, 1).unwrap_or(0.0);
    let b = api_tonumber(st, 2).unwrap_or(0.0);
    api_push_number(st, a - b);
    1
}

unsafe extern "C" fn os_setlocale(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let v = api_get(st, 1);
    if v == NIL {
        api_push_string(st, b"C");
        return 1;
    }
    if tag_of(v) == TAG_STRING {
        let s = String::from_utf8_lossy(st.str_bytes(v)).into_owned();
        api_push_string(st, s.as_bytes());
        return 1;
    }
    api_push(st, NIL);
    1
}

// ---------- debug library (partial) ----------

unsafe extern "C" fn dbg_getinfo(st_: *mut State) -> i32 {
    let st = &mut *st_;
    // debug.getinfo([thread,] f [, what])
    let mut lvl = 1i32;
    let first = api_get(st, 1);
    if tag_of(first) == TAG_THREAD {
        lvl = api_tonumber(st, 2).map(|x| x as i32).unwrap_or(1);
    } else if is_number(first) {
        lvl = as_number(first).unwrap() as i32;
    } else if tag_of(first) == TAG_FUNCTION {
        // getinfo(fn [,what]) — return minimal table
        let tbl = st.new_table();
        let whatv = st.new_string(b"C");
        crate::vm::table_raw_set_named(st, tbl, b"what", whatv);
        crate::vm::table_raw_set_named(st, tbl, b"func", first);
        api_push(st, tbl);
        return 1;
    }
    let th = unsafe { &*st.current };
    let nframes = th.dbg_frames.len() as i32;
    let idx = nframes - lvl;
    if idx < 0 || idx as usize >= th.dbg_frames.len() {
        api_push(st, NIL);
        return 1;
    }
    let f = &th.dbg_frames[idx as usize];
    let tbl = st.new_table();
    let what = if f.is_c { "C" } else { "Lua" };
    let whatv = st.new_string(what.as_bytes());
    crate::vm::table_raw_set_named(st, tbl, b"what", whatv);
    let src = if f.proto.is_null() {
        NIL
    } else {
        unsafe { (*f.proto).source }
    };
    crate::vm::table_raw_set_named(st, tbl, b"source", src);
    let line = if f.proto.is_null() || f.pc_ptr.is_null() {
        -1
    } else {
        unsafe {
            let pc = *f.pc_ptr;
            let pr = &*f.proto;
            if pc < pr.lines.len() { pr.lines[pc] } else { -1 }
        }
    };
    crate::vm::table_raw_set_named(st, tbl, b"currentline", make_number(line as f64));
    let _ = f;
    api_push(st, tbl);
    1
}

unsafe extern "C" fn dbg_traceback(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let th = unsafe { &*st.current };
    let mut out = String::from("stack traceback:");
    for (i, f) in th.dbg_frames.iter().rev().enumerate() {
        let src = if f.proto.is_null() {
            "?".to_string()
        } else {
            let sv = unsafe { (*f.proto).source };
            if tag_of(sv) == TAG_STRING {
                String::from_utf8_lossy(st.str_bytes(sv)).into_owned()
            } else {
                "?".to_string()
            }
        };
        let line = if f.proto.is_null() || f.pc_ptr.is_null() {
            0
        } else {
            unsafe {
                let pc = *f.pc_ptr;
                let pr = &*f.proto;
                if pc < pr.lines.len() { pr.lines[pc] } else { 0 }
            }
        };
        out.push_str(&format!("\n\t{}:{}: in main chunk", src, line));
        let _ = i;
    }
    api_push_string(st, out.as_bytes());
    1
}

unsafe extern "C" fn dbg_sethook(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let f = api_get(st, 1);
    let maskv = api_get(st, 2);
    let countv = api_get(st, 3);
    st.hook_fn = f;
    let mut mask = 0u32;
    if tag_of(maskv) == TAG_STRING {
        for c in st.str_bytes(maskv).iter() {
            match c {
                b'c' => mask |= 1,
                b'r' => mask |= 2,
                b'l' => mask |= 4,
                b'C' => mask |= 8,
                _ => {}
            }
        }
    }
    st.hook_mask = mask;
    st.hook_count = crate::vm::to_number_coerce(st, countv).map(|x| x as i64).unwrap_or(0);
    st.hook_countdown = st.hook_count;
    0
}

unsafe extern "C" fn dbg_gethook(st_: *mut State) -> i32 {
    let st = &mut *st_;
    if st.hook_fn == NIL || st.hook_mask == 0 {
        api_push(st, NIL);
        return 1;
    }
    api_push(st, st.hook_fn);
    let mut m = String::new();
    if st.hook_mask & 1 != 0 { m.push('c'); }
    if st.hook_mask & 2 != 0 { m.push('r'); }
    if st.hook_mask & 4 != 0 { m.push('l'); }
    api_push_string(st, m.as_bytes());
    api_push_integer(st, st.hook_count);
    3
}

unsafe extern "C" fn dbg_stub(st_: *mut State) -> i32 {
    // Most debug.* functions are not on the hot path; provide safe stubs
    // returning nil/false so scripts probing capabilities don't crash.
    let st = &mut *st_;
    api_push(st, NIL);
    1
}

fn open_debug(st: &mut State) {
    let t = reg_table(st, "debug");
    set_cfunc(st, t, "getinfo", dbg_getinfo);
    set_cfunc(st, t, "traceback", dbg_traceback);
    set_cfunc(st, t, "sethook", dbg_sethook);
    set_cfunc(st, t, "gethook", dbg_gethook);
    set_cfunc(st, t, "getregistry", dbg_getregistry);
    set_cfunc(st, t, "getmetatable", dbg_getmetatable);
    set_cfunc(st, t, "setmetatable", dbg_setmetatable);
    set_cfunc(st, t, "getfenv", dbg_getfenv);
    set_cfunc(st, t, "setfenv", dbg_setfenv);
    set_cfunc(st, t, "getupvalue", dbg_stub);
    set_cfunc(st, t, "setupvalue", dbg_stub);
    set_cfunc(st, t, "upvalueid", dbg_stub);
    set_cfunc(st, t, "upvaluejoin", dbg_stub);
    set_cfunc(st, t, "setlocal", dbg_stub);
    set_cfunc(st, t, "getlocal", dbg_stub);
    set_cfunc(st, t, "debug", dbg_stub);
}

unsafe extern "C" fn dbg_getregistry(st_: *mut State) -> i32 {
    let st = &mut *st_;
    api_push(st, make_table(st.registry as *mut u8));
    1
}

unsafe extern "C" fn dbg_getmetatable(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let v = api_get(st, 1);
    let mt = crate::vm::get_metatable(st, v);
    api_push(st, mt);
    1
}

unsafe extern "C" fn dbg_setmetatable(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let v = api_get(st, 1);
    let mt = api_get(st, 2);
    match tag_of(v) {
        TAG_TABLE => unsafe { (*(obj_ptr::<Table>(v))).set_metatable(mt); },
        TAG_USERDATA => unsafe { (*(obj_ptr::<UserData>(v))).env = mt; },
        TAG_THREAD => unsafe { (*(obj_ptr::<Thread>(v))).env = mt; },
        TAG_STRING => {
            let reg = make_table(st.registry as *mut u8);
            crate::vm::table_raw_set_named(st, reg, b"__string_mt", mt);
        }
        _ => {}
    }
    api_push(st, v);
    1
}

unsafe extern "C" fn dbg_getfenv(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let v = api_get(st, 1);
    let env = match tag_of(v) {
        TAG_FUNCTION => {
            let p = payload(v) as *mut u8;
            let kind = unsafe { (*(p as *mut GcHeader)).kind };
            if kind == GcKind::Closure {
                let e = unsafe { (*(p as *const LuaClosure)).env };
                if e != NIL { e } else { make_table(st.globals as *mut u8) }
            } else if kind == GcKind::CClosure {
                let e = unsafe { (*(p as *const CClosure)).env };
                if e != NIL { e } else { make_table(st.globals as *mut u8) }
            } else {
                make_table(st.globals as *mut u8)
            }
        }
        TAG_THREAD => {
            let e = unsafe { (*(obj_ptr::<Thread>(v))).env };
            if e != NIL { e } else { make_table(st.globals as *mut u8) }
        }
        255 | TAG_NAN => {
            // level
            make_table(st.globals as *mut u8)
        }
        _ => make_table(st.globals as *mut u8),
    };
    api_push(st, env);
    1
}

unsafe extern "C" fn dbg_setfenv(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let v = api_get(st, 1);
    let env = api_get(st, 2);
    match tag_of(v) {
        TAG_FUNCTION => {
            let p = payload(v) as *mut u8;
            let kind = unsafe { (*(p as *mut GcHeader)).kind };
            if kind == GcKind::Closure {
                unsafe { (*(p as *mut LuaClosure)).env = env; }
            } else if kind == GcKind::CClosure {
                unsafe { (*(p as *mut CClosure)).env = env; }
            }
            api_push_boolean(st, true);
            1
        }
        TAG_THREAD => {
            unsafe { (*(obj_ptr::<Thread>(v))).env = env; }
            api_push_boolean(st, true);
            1
        }
        _ => {
            api_push_boolean(st, false);
            1
        }
    }
}

// ---------- package library ----------

unsafe extern "C" fn pkg_loader(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let namev = api_get(st, 1);
    if tag_of(namev) != TAG_STRING {
        api_push(st, NIL);
        return 1;
    }
    let name = String::from_utf8_lossy(st.str_bytes(namev)).into_owned();
    let path = name.replace('.', "/");
    // search package.path templates
    let pg = reg_table(st, "package");
    let path_t = crate::vm::table_raw_get_val(pg, st.new_string(b"path"));
    let mut tried: Vec<String> = Vec::new();
    if tag_of(path_t) == TAG_STRING {
        let templates = String::from_utf8_lossy(st.str_bytes(path_t)).into_owned();
        for tmpl in templates.split(';') {
            if tmpl.is_empty() {
                continue;
            }
            let cand = tmpl.replace('?', &path);
            tried.push(format!("\n\tno file '{}'", cand));
            if std::path::Path::new(&cand).exists() {
                // load it
                let src = std::fs::read(&cand).unwrap_or_default();
                match crate::compiler::compile_chunk(st, &src, &format!("@{}", cand)) {
                    Ok(proto) => {
                        unsafe {
                            let kn = st.new_string(format!("@{}", cand).as_bytes());
                            (*proto).source = kn;
                        }
                        let cl = st.new_lua_closure(proto);
                        api_push(st, cl);
                        return 1;
                    }
                    Err(e) => {
                        let msg = format!("error loading module '{}' from file '{}':\n\t{}", name, cand, e.0);
                        api_push_string(st, msg.as_bytes());
                        return 1;
                    }
                }
            }
        }
    }
    let msg = format!("module '{}' not found:{}", name, tried.concat());
    api_push_string(st, msg.as_bytes());
    1
}

fn open_package(st: &mut State) {
    let t = reg_table(st, "package");
    let pkg_path = st.new_string(b"./?.lua;./?/init.lua;;");
    set_field(st, t, "path", pkg_path);
    let loaders = st.new_table();
    set_cfunc(st, loaders, "_init", base_print_version);
    // loaders[1] = preload loader, loaders[2] = Lua loader, loaders[3] = C loader (stub), loaders[4] = all-in-one (stub)
    let preload_loader = st.new_c_closure(pkg_loader_dummy, Vec::new());
    crate::vm::table_raw_set(st, loaders, make_number(1.0), preload_loader);
    let lua_loader = st.new_c_closure(pkg_loader, Vec::new());
    crate::vm::table_raw_set(st, loaders, make_number(2.0), lua_loader);
    set_field(st, t, "loaders", loaders);
    let loaded_tbl = st.new_table();
    set_field(st, t, "loaded", loaded_tbl);
    let preload_tbl = st.new_table();
    set_field(st, t, "preload", preload_tbl);
    // package.loaded in registry under "loaded" for our require()
    let reg = make_table(st.registry as *mut u8);
    crate::vm::table_raw_set_named(st, reg, b"loaded", loaded_tbl);
    let seeall_fn = st.new_c_closure(pkg_seeall, Vec::new());
    set_field(st, t, "seeall", seeall_fn);
    let cfg = st.new_string(b"/\n;\n?\n!\n-\n");
    set_field(st, t, "config", cfg);
}

unsafe extern "C" fn pkg_loader_dummy(st_: *mut State) -> i32 {
    let st = &mut *st_;
    // preload loader: look in package.preload[name]
    let namev = api_get(st, 1);
    let pg = reg_table(st, "package");
    let preload = crate::vm::table_raw_get_val(pg, st.new_string(b"preload"));
    if tag_of(preload) == TAG_TABLE {
        let f = crate::vm::table_raw_get_val(preload, namev);
        if tag_of(f) == TAG_FUNCTION {
            api_push(st, f);
            return 1;
        }
    }
    api_push_string(st, b"\n\tno field package.preload[]");
    1
}

unsafe extern "C" fn pkg_seeall(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let t = api_get(st, 1);
    let mt = st.new_table();
    let g = make_table(st.globals as *mut u8);
    crate::vm::table_raw_set_named(st, mt, b"__index", g);
    if tag_of(t) == TAG_TABLE {
        unsafe { (*(obj_ptr::<Table>(t))).set_metatable(mt); }
    }
    0
}

// ---------- coroutine library (real OS threads) ----------

unsafe extern "C" fn co_create(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let f = api_get(st, 1);
    if tag_of(f) != TAG_FUNCTION {
        st.last_error = crate::vm::type_error(st, "call", f);
        return -1;
    }
    let thv = st.new_thread();
    let thp = obj_ptr::<Thread>(thv);
    unsafe {
        let sync = unsafe { &(*thp).sync };
        let mut sh_guard = sync.shared.lock().unwrap();
        let sh = &mut *sh_guard;
        sh.func = f;
        sh.state = CoState::Created;
        sh.started = false;
    }
    api_push(st, thv);
    1
}

fn co_thread_main(st: *mut State, thp: *mut Thread) {
    let st = unsafe { &mut *st };
    // wait for first resume token
    let (func, _args) = {
        let sync = unsafe { &(*thp).sync };
        let mut sh = sync.shared.lock().unwrap();
        while sh.state != CoState::Running {
            sh = sync.to_co.wait(sh).unwrap();
        }
        let f = sh.func;
        let a = std::mem::take(&mut sh.transfer);
        (f, a)
    };
    // run the function protected
    let results = crate::vm::call_value(st, func, _args);
    // hand results back
    {
        let sync = unsafe { &(*thp).sync };
        let mut sh = sync.shared.lock().unwrap();
        match results {
            Ok(vals) => {
                sh.transfer = vals;
                sh.state = CoState::Dead;
            }
            Err(e) => {
                sh.err = Some(e);
                sh.state = CoState::Dead;
            }
        }
        sync.to_resumer.notify_all();
    }
    unsafe {
        (*thp).status = ThreadStatus::Dead;
    }
}

unsafe extern "C" fn co_resume(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let thv = api_get(st, 1);
    if tag_of(thv) != TAG_THREAD {
        st.last_error = crate::vm::type_error(st, "resume", thv);
        return -1;
    }
    let thp = obj_ptr::<Thread>(thv);
    let n = api_gettop(st);
    let mut args: Vec<Value> = Vec::with_capacity((n - 1) as usize);
    for i in 2..=n {
        args.push(api_get(st, i));
    }
    // start OS thread on first resume
    let need_spawn = {
        let sync = unsafe { &(*thp).sync };
        let mut sh = sync.shared.lock().unwrap();
        if sh.state == CoState::Dead {
            api_push_boolean(st, false);
            let msg = st.new_string(b"cannot resume dead coroutine");
            api_push(st, msg);
            return 2;
        }
        if sh.state == CoState::Running {
            api_push_boolean(st, false);
            let msg = st.new_string(b"cannot resume non-suspended coroutine");
            api_push(st, msg);
            return 2;
        }
        !sh.started
    };
    if need_spawn {
        let st_addr = st as *mut State as usize;
        let thp_copy = thp as usize;
        let handle = std::thread::Builder::new()
            .name("lua514rs-co".to_string())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || {
                co_thread_main(st_addr as *mut State, thp_copy as *mut Thread);
            });
        if handle.is_err() {
            api_push_boolean(st, false);
            let msg = st.new_string(b"cannot create coroutine thread");
            api_push(st, msg);
            return 2;
        }
        let sync = unsafe { &(*thp).sync };
        let mut sh = sync.shared.lock().unwrap();
        sh.started = true;
        sh.transfer = args;
        sh.state = CoState::Running;
        sync.to_co.notify_all();
        // wait for yield/dead
        while sh.state == CoState::Running {
            sh = sync.to_resumer.wait(sh).unwrap();
        }
        finish_resume(st, &mut sh)
    } else {
        let sync = unsafe { &(*thp).sync };
        let mut sh = sync.shared.lock().unwrap();
        sh.transfer = args;
        sh.state = CoState::Running;
        sync.to_co.notify_all();
        while sh.state == CoState::Running {
            sh = sync.to_resumer.wait(sh).unwrap();
        }
        finish_resume(st, &mut sh)
    }
}

fn finish_resume(st: &mut State, sh: &mut crate::object::CoShared) -> i32 {
    match sh.state {
        CoState::Dead => {
            if let Some(e) = sh.err.take() {
                api_push_boolean(st, false);
                api_push(st, e);
                2
            } else {
                api_push_boolean(st, true);
                let vals: Vec<Value> = std::mem::take(&mut sh.transfer);
                for v in vals {
                    api_push(st, v);
                }
                api_gettop(st)
            }
        }
        CoState::Yielded => {
            api_push_boolean(st, true);
            let vals: Vec<Value> = std::mem::take(&mut sh.transfer);
            for v in vals {
                api_push(st, v);
            }
            api_gettop(st)
        }
        _ => {
            api_push_boolean(st, false);
            1
        }
    }
}

unsafe extern "C" fn co_yield(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let thp = st.current;
    // only valid when current thread is a coroutine (not main)
    if thp == st.main_thread {
        st.last_error = st.new_string(b"attempt to yield from outside a coroutine");
        return -1;
    }
    let n = api_gettop(st);
    let mut vals: Vec<Value> = Vec::with_capacity(n as usize);
    for i in 1..=n {
        vals.push(api_get(st, i));
    }
    let sync = unsafe { &(*thp).sync };
    {
        let mut sh = sync.shared.lock().unwrap();
        sh.transfer = vals;
        sh.state = CoState::Yielded;
        sync.to_resumer.notify_all();
        while sh.state != CoState::Running {
            sh = sync.to_co.wait(sh).unwrap();
        }
        // resumed: return transfer values as yield() results
        let back: Vec<Value> = std::mem::take(&mut sh.transfer);
        for v in back {
            api_push(st, v);
        }
        api_gettop(st)
    }
}

unsafe extern "C" fn co_status(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let v = api_get(st, 1);
    if tag_of(v) == TAG_THREAD {
        let thp = obj_ptr::<Thread>(v);
        let s = unsafe {
            let sync = unsafe { &(*thp).sync };
        let mut sh_guard = sync.shared.lock().unwrap();
        let sh = &mut *sh_guard;
            match sh.state {
                CoState::Created => "suspended",
                CoState::Running => {
                    if thp == st.current {
                        "running"
                    } else {
                        "normal"
                    }
                }
                CoState::Yielded => "suspended",
                CoState::Dead => "dead",
            }
        };
        api_push_string(st, s.as_bytes());
        return 1;
    }
    api_push_string(st, b"suspended");
    1
}

unsafe extern "C" fn co_running(st_: *mut State) -> i32 {
    let st = &mut *st_;
    if st.current == st.main_thread {
        api_push(st, NIL);
        return 1;
    }
    api_push(st, make_thread(st.current as *mut u8));
    1
}

unsafe extern "C" fn co_wrap(st_: *mut State) -> i32 {
    let st = &mut *st_;
    let f = api_get(st, 1);
    // build a C closure that calls resume and errors on failure
    // Store (thread, func) in upvalues of a dedicated closure:
    // upvalue0 = coroutine thread value.
    let thv = st.new_thread();
    let thp = obj_ptr::<Thread>(thv);
    unsafe {
        let sync = unsafe { &(*thp).sync };
        let mut sh_guard = sync.shared.lock().unwrap();
        let sh = &mut *sh_guard;
        sh.func = f;
        sh.state = CoState::Created;
        sh.started = false;
    }
    st.roots.push(thv);
    st.roots.push(f);
    let wrapped = st.new_c_closure(co_wrap_call, vec![thv]);
    st.roots.pop();
    st.roots.pop();
    api_push(st, wrapped);
    1
}

unsafe extern "C" fn co_wrap_call(st_: *mut State) -> i32 {
    let st = &mut *st_;
    // upvalue access: our C closures run with args on the API window; the
    // upvalue channel is via closure upvals — fetch thread value from the
    // current C closure. The VM's C-call path stores the closure pointer
    // in the frame; stdlib wrappers normally receive it through a dedicated
    // helper. Here we recover it from the first upvalue slot using the
    // API's pseudo-index convention (-10003 = current closure upvalues base,
    // implemented in api_get via closure frame tracking in vm.rs).
    // Fallback: if unavailable, treat arg1 as thread (wrap used as
    // coroutine.wrap(f)(...) passes args only).
    let thv = api_upvalue(st, 1);
    if tag_of(thv) != TAG_THREAD {
        // try arg-as-thread form
        st.last_error = st.new_string(b"coroutine wrap: missing thread");
        return -1;
    }
    // resume with current args
    let n = api_gettop(st);
    let mut args: Vec<Value> = Vec::with_capacity(n as usize);
    for i in 1..=n {
        args.push(api_get(st, i));
    }
    st.roots.push(thv);
    for &a in &args {
        st.roots.push(a);
    }
    // perform resume logic inline (mirrors co_resume)
    api_push(st, thv);
    for a in &args {
        api_push(st, *a);
    }
    let r = co_resume(st as *mut State);
    for _ in 0..(args.len() + 1) {
        st.roots.pop();
    }
    if r < 0 {
        return -1;
    }
    let ok = api_get(st, -r);
    if !as_bool(ok) {
        // error object is after ok on stack
        let e = api_get(st, -(r - 1));
        st.last_error = e;
        return -1;
    }
    // shift: drop the leading boolean
    // stack currently: ..resume_call_base.., ok, results...
    // api returns r results including ok as first; we need only results.
    let total = api_gettop(st);
    let keep = r - 1;
    let mut vals: Vec<Value> = Vec::with_capacity(keep as usize);
    for i in 0..keep {
        vals.push(api_get(st, total - keep + 1 + i));
    }
    api_pop(st, r as usize);
    for v in vals {
        api_push(st, v);
    }
    keep
}

fn api_upvalue(st: &State, idx: i32) -> Value {
    // Recover current C closure upvalue via the State's last-call tracking.
    // vm.rs sets `current_c_closure` before invoking C functions... we
    // approximate by reading the closure from the top C frame if present.
    let _ = idx;
    // The interpreter stores the active C closure value in st.reserved[0]
    // during C calls (see vm.rs call_value_inner). Use it.
    let cl = st.reserved[0];
    if cl == NIL {
        return NIL;
    }
    if tag_of(cl) != TAG_FUNCTION {
        return NIL;
    }
    let p = payload(cl) as *mut u8;
    let kind = unsafe { (*(p as *mut GcHeader)).kind };
    if kind != GcKind::CClosure {
        return NIL;
    }
    let cc = p as *const CClosure;
    unsafe {
        let ups = &(*cc).upvals;
        if idx >= 1 && (idx as usize) <= ups.len() {
            return ups[(idx - 1) as usize];
        }
    }
    NIL
}

fn open_coroutine(st: &mut State) {
    let t = reg_table(st, "coroutine");
    set_cfunc(st, t, "create", co_create);
    set_cfunc(st, t, "resume", co_resume);
    set_cfunc(st, t, "yield", co_yield);
    set_cfunc(st, t, "status", co_status);
    set_cfunc(st, t, "running", co_running);
    set_cfunc(st, t, "wrap", co_wrap);
    // thread metatable
    st.mt_thread = st.new_table();
    let mt = st.mt_thread;
    crate::vm::table_raw_set_named(st, mt, b"__metatable", NIL);
}
