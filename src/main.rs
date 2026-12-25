//! lua514rs — a Lua 5.1.4 implementation in Rust.
//!
//! Architecture:
//! - NaN-boxed values (`value.rs`), heap objects with intrusive GC list
//!   (`object.rs`, `state.rs` mark-sweep with __gc support).
//! - Register bytecode (`opcode.rs`), recursive-descent compiler
//!   (`compiler.rs`), interpreter loop (`vm.rs`).
//! - Stack API emulation for the standard library (`api.rs`, `stdlib.rs`).
//! - Pattern matching (`pattern.rs`) used by string.find/match/gmatch/gsub.
//! - x64 JIT (`jit.rs`) — trace-free method JIT for hot numeric loops;
//!   falls back to the interpreter everywhere else.
//!
//! Target: strict Lua 5.1.4 semantics (numbers are doubles, __gc errors do
//! not propagate, `arg` table present in standalone mode, module() etc.).

mod api;
mod compiler;
mod jit;
mod object;
mod poolalloc;
mod opcode;
mod pattern;
mod state;
mod stdlib;
mod value;
mod vm;

#[global_allocator]
static GLOBAL_ALLOC: poolalloc::PoolAlloc = poolalloc::PoolAlloc;

use object::*;
use state::State;
use value::*;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut st = State::new();
    stdlib::open_libs(&mut st);

    // _VERSION = "Lua 5.1"
    {
        let g = make_table(st.globals as *mut u8);
        let k = st.new_string(b"_VERSION");
        let v = st.new_string(b"Lua 5.1");
        vm::table_raw_set(&mut st, g, k, v);
    }

    let mut script: Option<String> = None;
    let mut script_args: Vec<String> = Vec::new();
    let mut has_e = false;
    let mut has_i = false;
    let mut i = 1;
    while i < args.len() {
        let a = &args[i];
        if a == "-e" {
            if i + 1 < args.len() {
                let code = args[i + 1].clone();
                match run_string(&mut st, &code) {
                    Ok(_) => {}
                    Err(e) => {
                        report_error(&mut st, e);
                        std::process::exit(1);
                    }
                }
                has_e = true;
                i += 2;
                continue;
            }
        } else if a == "-v" || a == "--version" {
            println!("Lua 5.1.4  Copyright (C) 1994-2008 Lua.org, PUC-Rio (lua514rs: Rust reimplementation)");
            return;
        } else if a == "-i" {
            has_i = true;
            repl(&mut st, &args);
            return;
        } else if a.starts_with('-') {
            eprintln!("lua514rs: unrecognized option '{}'", a);
            std::process::exit(1);
        } else {
            script = Some(a.clone());
            script_args = args[i + 1..].to_vec();
            break;
        }
        i += 1;
    }

    match script {
        Some(path) => {
            set_arg_table(&mut st, &path, &script_args);
            let src = match std::fs::read(&path) {
                Ok(s) => strip_shebang(s),
                Err(e) => {
                    eprintln!("lua514rs: cannot open {}: {}", path, e);
                    std::process::exit(1);
                }
            };
            match run_chunk_named(&mut st, &src, &format!("@{}", path)) {
                Ok(_) => {}
                Err(e) => {
                    report_error(&mut st, e);
                    std::process::exit(1);
                }
            }
        }
        None => {
            if has_e && !has_i {
                return;
            }
            repl(&mut st, &args);
        }
    }
}

pub fn strip_shebang(mut src: Vec<u8>) -> Vec<u8> {
    if src.first() == Some(&b'#') {
        match src.iter().position(|&c| c == b'\n') {
            Some(p) => { src.drain(..=p); }
            None => src.clear(),
        }
    }
    src
}

fn set_arg_table(st: &mut State, script: &str, rest: &[String]) {
    let t = st.new_table();
    let tp = obj_ptr::<Table>(t);
    unsafe {
        (*tp).hash_set(st.new_string(b"0"), st.new_string(b"lua514rs"));
    }
    let arg0 = st.new_string(script.as_bytes());
    vm::table_raw_set(st, t, make_number(0.0), arg0);
    for (i, a) in rest.iter().enumerate() {
        let v = st.new_string(a.as_bytes());
        vm::table_raw_set(st, t, make_number((i + 1) as f64), v);
    }
    let g = make_table(st.globals as *mut u8);
    let k = st.new_string(b"arg");
    vm::table_raw_set(st, g, k, t);
}

fn run_string(st: &mut State, code: &str) -> Result<Vec<Value>, Value> {
    run_chunk_named(st, code.as_bytes(), "=(command line)")
}

pub fn run_chunk_named(st: &mut State, src: &[u8], name: &str) -> Result<Vec<Value>, Value> {
    let proto = match compiler::compile_chunk(st, src, name) {
        Ok(p) => p,
        Err(e) => {
            let msg = format!("{}: {}", name, e.0);
            return Err(st.new_string(msg.as_bytes()));
        }
    };
    unsafe {
        let kn = st.new_string(name.as_bytes());
        (*proto).source = kn;
    }
    vm::run_chunk(st, proto, vec![])
}

fn report_error(st: &mut State, e: Value) {
    let base = extract_error_message(st, e);
    // pass through error handler? standalone prints to stderr.
    eprintln!("{}", base);
}

fn extract_error_message(st: &State, e: Value) -> String {
    match tag_of(e) {
        TAG_STRING => String::from_utf8_lossy(st.str_bytes(e)).into_owned(),
        TAG_NIL => "nil".to_string(),
        255 | TAG_NAN => {
            let x = as_number(e).unwrap_or(f64::NAN);
            vm::format_number_short(x)
        }
        _ => format!("(error object is a {} value)", type_name(e)),
    }
}

fn repl(st: &mut State, _argv: &[String]) {
    use std::io::{BufRead, Write};
    println!("Lua 5.1.4  Copyright (C) 1994-2008 Lua.org, PUC-Rio (lua514rs)");
    let stdin = std::io::stdin();
    let mut line = String::new();
    loop {
        print!("> ");
        let _ = std::io::stdout().flush();
        line.clear();
        if stdin.lock().read_line(&mut line).unwrap_or(0) == 0 {
            println!();
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // try as expression first (PUC repl behavior: return <expr>)
        let wrapped = format!("return {}", trimmed);
        let try_expr = compiler::compile_chunk(st, wrapped.as_bytes(), "=stdin");
        match try_expr {
            Ok(proto) => {
                unsafe {
                    let kn = st.new_string(b"=stdin");
                    (*proto).source = kn;
                }
                match vm::run_chunk(st, proto, vec![]) {
                    Ok(vals) => {
                        if !vals.is_empty() && vals[0] != NIL {
                            let parts: Vec<String> = vals
                                .iter()
                                .map(|&v| tostring_display(st, v))
                                .collect();
                            println!("{}", parts.join("\t"));
                        }
                    }
                    Err(e) => eprintln!("{}", extract_error_message(st, e)),
                }
            }
            Err(_) => match run_string(st, trimmed) {
                Ok(_) => {}
                Err(e) => eprintln!("{}", extract_error_message(st, e)),
            },
        }
    }
}

pub fn main_tostring(st: &State, v: Value) -> String {
    tostring_display(st, v)
}

// stdlib reaches this via vm::tostring_value

pub fn tostring_display(st: &State, v: Value) -> String {
    match tag_of(v) {
        TAG_NIL => "nil".to_string(),
        TAG_TRUE => "true".to_string(),
        TAG_FALSE => "false".to_string(),
        TAG_STRING => String::from_utf8_lossy(st.str_bytes(v)).into_owned(),
        255 | TAG_NAN => vm::format_number_short(as_number(v).unwrap_or(f64::NAN)),
        TAG_TABLE => format!("table: {:p}", obj_ptr::<Table>(v)),
        TAG_FUNCTION => {
            let p = obj_ptr::<u8>(v);
            let kind = unsafe { (*(p as *const GcHeader)).kind };
            if kind == GcKind::CClosure {
                "function: 0x0".to_string()
            } else {
                format!("function: {:p}", p)
            }
        }
        TAG_USERDATA => format!("userdata: {:p}", obj_ptr::<UserData>(v)),
        TAG_THREAD => format!("thread: {:p}", obj_ptr::<Thread>(v)),
        _ => "?".to_string(),
    }
}
