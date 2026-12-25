//! Lexer + recursive-descent parser + code generator for Lua 5.1.
//!
//! Produces `Proto` objects with the register instruction set in
//! `opcode.rs`. Scoping matches PUC 5.1: locals are registers, upvalues are
//! indexed through the closure's upvalue list, `...` handled via Vararg /
//! param slots. Numeric for loops get the dedicated ForPrep/ForLoop pair;
//! generic for uses TForCall/TForLoop.

use crate::object::*;
use crate::opcode::*;
use crate::state::State;
use crate::value::*;

#[derive(Debug)]
pub struct LexError(pub String);

// ---------------- lexer ----------------
#[derive(Clone, Debug, PartialEq)]
pub enum Tok {
    Eof,
    Nil,
    True,
    False,
    Number(f64),
    Str(Vec<u8>),
    Name(String),
    // punctuation / keywords as their text
    Sym(String),
}

pub struct Lexer<'a> {
    src: &'a [u8],
    pub pos: usize,
    pub line: i32,
    pub cur: Tok,
    pub peeked: Option<Tok>,
}

impl<'a> Lexer<'a> {
    pub fn new(src: &'a [u8]) -> Lexer<'a> {
        let mut lx = Lexer { src, pos: 0, line: 1, cur: Tok::Eof, peeked: None };
        lx.next_token().unwrap();
        lx
    }

    fn adv(&mut self) -> Option<u8> {
        if self.pos < self.src.len() {
            let c = self.src[self.pos];
            self.pos += 1;
            Some(c)
        } else {
            None
        }
    }

    fn peekc(&self) -> u8 {
        if self.pos < self.src.len() { self.src[self.pos] } else { 0 }
    }

    fn skip_ws_comments(&mut self) -> Result<(), LexError> {
        loop {
            let c = self.peekc();
            if c == b'\n' {
                self.line += 1;
                self.pos += 1;
            } else if c == b' ' || c == b'\t' || c == b'\r' || c == 0x0b || c == 0x0c {
                self.pos += 1;
            } else if c == b'-' && self.pos + 1 < self.src.len() && self.src[self.pos + 1] == b'-' {
                // comment: -- ... or --[[ ... ]] / --[=[ ... ]=]
                self.pos += 2;
                let mut level = 0i32;
                if self.peekc() == b'[' {
                    let mut j = self.pos + 1;
                    while j < self.src.len() && self.src[j] == b'=' {
                        level += 1;
                        j += 1;
                    }
                    if j < self.src.len() && self.src[j] == b'[' {
                        // long comment
                        self.pos = j + 1;
                        let close1 = b']';
                        let close2 = close1;
                        let mut eqs = 0i32;
                        while self.pos < self.src.len() {
                            let ch = self.src[self.pos];
                            if ch == b'\n' {
                                self.line += 1;
                            }
                            if ch == b']' {
                                let mut k = self.pos + 1;
                                let mut n = 0i32;
                                while k < self.src.len() && self.src[k] == b'=' {
                                    n += 1;
                                    k += 1;
                                }
                                if n == level && k < self.src.len() && self.src[k] == b']' {
                                    self.pos = k + 1;
                                    break;
                                }
                                let _ = (close1, close2, eqs);
                            }
                            self.pos += 1;
                        }
                        continue;
                    }
                }
                // line comment
                while self.pos < self.src.len() && self.src[self.pos] != b'\n' {
                    self.pos += 1;
                }
            } else {
                break;
            }
        }
        Ok(())
    }

    fn read_long_str(&mut self, level: i32) -> Result<Vec<u8>, LexError> {
        // self.pos is just past the opening '['..'[[' handled by caller
        let mut out: Vec<u8> = Vec::new();
        // skip first newline
        if self.peekc() == b'\n' {
            self.line += 1;
            self.pos += 1;
        }
        while self.pos < self.src.len() {
            let c = self.src[self.pos];
            if c == b'\n' {
                self.line += 1;
            }
            if c == b']' {
                let mut k = self.pos + 1;
                let mut n = 0i32;
                while k < self.src.len() && self.src[k] == b'=' {
                    n += 1;
                    k += 1;
                }
                if n == level && k < self.src.len() && self.src[k] == b']' {
                    self.pos = k + 1;
                    return Ok(out);
                }
            }
            out.push(c);
            self.pos += 1;
        }
        Err(LexError(format!("unfinished long string at line {}", self.line)))
    }

    fn read_number(&mut self, first: u8) -> Result<Tok, LexError> {
        let mut s: Vec<u8> = vec![first];
        // hex?
        if first == b'0' && (self.peekc() == b'x' || self.peekc() == b'X') {
            s.push(self.adv().unwrap());
            let mut any = false;
            while self.peekc().is_ascii_hexdigit() {
                any = true;
                s.push(self.adv().unwrap());
            }
            if !any {
                return Err(LexError(format!("malformed number at line {}", self.line)));
            }
            let text = String::from_utf8_lossy(&s).into_owned();
            let v = i64::from_str_radix(&text[2..], 16)
                .map(|i| i as f64)
                .unwrap_or(f64::INFINITY);
            return Ok(Tok::Number(v));
        }
        let mut has_dot = false;
        let mut has_exp = false;
        loop {
            let c = self.peekc();
            if c.is_ascii_digit() {
                s.push(self.adv().unwrap());
            } else if c == b'.' && !has_dot && !has_exp {
                // '..' concatenation starts here?
                if self.pos + 1 < self.src.len() && self.src[self.pos + 1] == b'.' {
                    break;
                }
                has_dot = true;
                s.push(self.adv().unwrap());
            } else if (c == b'e' || c == b'E') && !has_exp {
                has_exp = true;
                s.push(self.adv().unwrap());
                if self.peekc() == b'+' || self.peekc() == b'-' {
                    s.push(self.adv().unwrap());
                }
            } else {
                break;
            }
        }
        let text = String::from_utf8_lossy(&s).into_owned();
        match text.parse::<f64>() {
            Ok(v) => Ok(Tok::Number(v)),
            Err(_) => Err(LexError(format!("malformed number '{}' at line {}", text, self.line))),
        }
    }

    fn read_short_str(&mut self, quote: u8) -> Result<Vec<u8>, LexError> {
        let mut out: Vec<u8> = Vec::new();
        loop {
            if self.pos >= self.src.len() {
                return Err(LexError(format!("unfinished string at line {}", self.line)));
            }
            let c = self.src[self.pos];
            self.pos += 1;
            if c == quote {
                return Ok(out);
            }
            if c == b'\n' {
                return Err(LexError(format!("unfinished string at line {} (newline in string)", self.line)));
            }
            if c == b'\\' {
                if self.pos >= self.src.len() {
                    return Err(LexError(format!("unfinished string at line {}", self.line)));
                }
                let e = self.src[self.pos];
                self.pos += 1;
                match e {
                    b'\n' => {
                        self.line += 1;
                        out.push(b'\n');
                    }
                    b'a' => out.push(7),
                    b'b' => out.push(8),
                    b'f' => out.push(12),
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'v' => out.push(11),
                    b'\\' => out.push(b'\\'),
                    b'"' => out.push(b'"'),
                    b'\'' => out.push(b'\''),
                    b'\r' => {
                        // \ followed by \n? Lua treats \<newline> as newline;
                        // \<CR><LF> also. Handle \r\n.
                        if self.peekc() == b'\n' {
                            self.pos += 1;
                        }
                        self.line += 1;
                        out.push(b'\n');
                    }
                    b'0'..=b'9' => {
                        let mut v = (e - b'0') as u32;
                        let mut count = 1;
                        while count < 3 && self.pos < self.src.len() && self.src[self.pos].is_ascii_digit() {
                            v = v * 10 + (self.src[self.pos] - b'0') as u32;
                            self.pos += 1;
                            count += 1;
                        }
                        if v > 255 {
                            return Err(LexError(format!("decimal escape too large at line {}", self.line)));
                        }
                        out.push(v as u8);
                    }
                    _ => out.push(e),
                }
            } else {
                out.push(c);
            }
        }
    }

    pub fn next_token(&mut self) -> Result<(), LexError> {
        if let Some(t) = self.peeked.take() {
            self.cur = t;
            return Ok(());
        }
        self.skip_ws_comments()?;
        if self.pos >= self.src.len() {
            self.cur = Tok::Eof;
            return Ok(());
        }
        let c = self.src[self.pos];
        self.pos += 1;
        self.cur = match c {
            b'0'..=b'9' => self.read_number(c)?,
            b'.' => {
                if self.peekc() == b'.' {
                    self.pos += 1;
                    if self.peekc() == b'.' {
                        self.pos += 1;
                        Tok::Sym("...".into())
                    } else {
                        Tok::Sym("..".into())
                    }
                } else if self.peekc().is_ascii_digit() {
                    self.read_number(c)?
                } else {
                    Tok::Sym(".".into())
                }
            }
            b'"' => Tok::Str(self.read_short_str(b'"')?),
            b'\'' => Tok::Str(self.read_short_str(b'\'')?),
            b'[' => {
                // long string or '[' symbol?
                let save = self.pos;
                let mut level = 0i32;
                let mut j = self.pos;
                while j < self.src.len() && self.src[j] == b'=' {
                    level += 1;
                    j += 1;
                }
                if j < self.src.len() && self.src[j] == b'[' {
                    self.pos = j + 1;
                    Tok::Str(self.read_long_str(level)?)
                } else {
                    self.pos = save;
                    Tok::Sym("[".into())
                }
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let mut s: Vec<u8> = vec![c];
                while self.peekc().is_ascii_alphanumeric() || self.peekc() == b'_' {
                    s.push(self.adv().unwrap());
                }
                let name = String::from_utf8_lossy(&s).into_owned();
                match name.as_str() {
                    "nil" => Tok::Nil,
                    "true" => Tok::True,
                    "false" => Tok::False,
                    _ => Tok::Name(name),
                }
            }
            b':' => {
                if self.peekc() == b':' {
                    self.pos += 1;
                    Tok::Sym("::".into())
                } else {
                    Tok::Sym(":".into())
                }
            }
            b'=' => {
                if self.peekc() == b'=' {
                    self.pos += 1;
                    Tok::Sym("==".into())
                } else {
                    Tok::Sym("=".into())
                }
            }
            b'~' => {
                if self.peekc() == b'=' {
                    self.pos += 1;
                    Tok::Sym("~=".into())
                } else {
                    Tok::Sym("~".into())
                }
            }
            b'<' => {
                if self.peekc() == b'=' {
                    self.pos += 1;
                    Tok::Sym("<=".into())
                } else {
                    Tok::Sym("<".into())
                }
            }
            b'>' => {
                if self.peekc() == b'=' {
                    self.pos += 1;
                    Tok::Sym(">=".into())
                } else {
                    Tok::Sym(">".into())
                }
            }
            _ => Tok::Sym(((c as char).to_string())),
        };
        Ok(())
    }

    pub fn is_sym(&self, s: &str) -> bool {
        matches!(&self.cur, Tok::Sym(x) if x == s)
    }
    pub fn accept_sym(&mut self, s: &str) -> Result<bool, LexError> {
        if self.is_sym(s) {
            self.next_token()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }
    pub fn expect_sym(&mut self, s: &str) -> Result<(), LexError> {
        if self.accept_sym(s)? {
            Ok(())
        } else {
            Err(LexError(format!("expected '{}' near {:?} at line {}", s, self.cur, self.line)))
        }
    }
    pub fn is_name(&self, s: &str) -> bool {
        matches!(&self.cur, Tok::Name(x) if x == s)
    }
    pub fn expect_name(&mut self, s: &str) -> Result<(), LexError> {
        if self.accept_name(s)? {
            Ok(())
        } else {
            Err(LexError(format!("expected '{}' near {:?} at line {}", s, self.cur, self.line)))
        }
    }
    pub fn cur_name(&self, s: &str) -> bool {
        matches!(&self.cur, Tok::Name(x) if x == s)
    }
    pub fn accept_name(&mut self, s: &str) -> Result<bool, LexError> {
        if self.cur_name(s) {
            self.next_token()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

// ---------------- compiler ----------------

pub struct FuncBuilder<'s> {
    pub st: &'s mut State,
    pub proto: *mut Proto,
    // locals: name -> register; upvalue sources tracked separately in parser
    pub locals: Vec<(String, usize)>, // name, register; back = innermost
    pub upval_names: Vec<(String, bool, usize)>, // name, is_local, index (reg in enclosing or upidx)
    pub parent: Option<*mut FuncBuilderState>,
}

// We need parent builders alive across child compile; use a stack in Parser.
pub struct FuncBuilderState {
    pub proto: *mut Proto,
    pub locals: Vec<(String, usize)>,
    pub upvals: Vec<(String, bool, usize)>, // (name, from_local, index)
    pub n_locals: usize,
    pub scope_depth: usize,
    pub is_vararg: bool,
    pub param_count: usize,
    pub freereg: usize,
}

pub struct Parser<'s> {
    pub st: &'s mut State,
    pub lx: Lexer<'s>,
    pub funcs: Vec<FuncBuilderState>,
    /// break-jump sites in the current loop (patched by loop handlers)
    pub break_sites: Vec<usize>,
}

impl<'s> Parser<'s> {
    pub fn new(st: &'s mut State, src: &'s [u8]) -> Parser<'s> {
        Parser { st, lx: Lexer::new(src), funcs: Vec::new(), break_sites: Vec::new() }
    }

    fn cur_func(&mut self) -> &mut FuncBuilderState {
        self.funcs.last_mut().unwrap()
    }

    fn proto(&self) -> *mut Proto {
        self.funcs.last().unwrap().proto
    }

    fn emit(&mut self, ins: Instr) -> usize {
        let p = self.proto();
        unsafe { (*p).code.push(ins); }
        unsafe { (*p).code.len() - 1 }
    }

    fn emit_abc(&mut self, op: Op, a: usize, b: usize, c: usize) -> usize {
        self.emit(encode(op, a, b, c))
    }

    fn emit_abx(&mut self, op: Op, a: usize, bx: usize) -> usize {
        self.emit((op as u32) | ((a as u32) << 6) | ((bx as u32) << 14))
    }

    fn code_set(&mut self, idx: usize, ins: Instr) {
        let p = self.proto();
        let code = unsafe { &mut (*p).code };
        code[idx] = ins;
    }

    fn add_const(&mut self, v: Value) -> usize {
        let p = self.proto();
        unsafe {
            // dedupe numbers/strings by value where possible
            for (i, &k) in (*p).constants.iter().enumerate() {
                if !is_tagged(k) && !is_tagged(v) && k == v {
                    return i;
                }
                if crate::value::tag_of(k) == crate::value::TAG_STRING
                    && crate::value::tag_of(v) == crate::value::TAG_STRING
                    && k == v
                {
                    return i;
                }
            }
            (*p).constants.push(v);
            (*p).constants.len() - 1
        }
    }

    fn const_str(&mut self, bytes: &[u8]) -> usize {
        let v = self.st.new_string(bytes);
        self.add_const(v)
    }

    fn const_num(&mut self, x: f64) -> usize {
        let v = make_number(x);
        if crate::value::tag_of(v) == crate::value::TAG_NAN {
            // NaN constant: keep as-is (comparisons will just be false)
        }
        self.add_const(v)
    }

    fn alloc_reg(&mut self) -> usize {
        let (r, free_after) = {
            let f = self.cur_func();
            let r = f.freereg;
            let after = r + 1;
            f.freereg = after;
            (r, after)
        };
        let p = self.proto();
        let ms = unsafe { (*p).max_stack };
        if free_after > ms {
            unsafe { (*p).max_stack = free_after; }
        }
        r
    }

    fn free_reg(&mut self, to: usize) {
        self.cur_func().freereg = to;
    }

    fn reserve(&mut self, upto: usize) {
        let f = self.cur_func();
        if f.freereg < upto {
            f.freereg = upto;
        }
        let p = f.proto;
        let ms = unsafe { (*p).max_stack };
        if upto > ms {
            unsafe { (*p).max_stack = upto; }
        }
    }

    fn declare_local(&mut self, name: String) -> usize {
        let f = self.cur_func();
        let r = f.freereg;
        f.freereg += 1;
        f.locals.push((name, r));
        let p = f.proto;
        let ms = unsafe { (*p).max_stack };
        if f.freereg > ms {
            unsafe { (*p).max_stack = f.freereg; }
        }
        r
    }

    fn find_local(&self, name: &str) -> Option<usize> {
        let f = self.funcs.last()?;
        for (n, r) in f.locals.iter().rev() {
            if n == name {
                return Some(*r);
            }
        }
        None
    }

    /// Resolve `name` as upvalue in current function. Returns upvalue index.
    /// Recursively captures from enclosing function.
    fn resolve_upvalue(&mut self, name: &str) -> Option<usize> {
        if self.funcs.len() < 2 {
            return None;
        }
        let cur_idx = self.funcs.len() - 1;
        // check current function's upvals
        {
            let f = &self.funcs[cur_idx];
            for (i, (n, _, _)) in f.upvals.iter().enumerate() {
                if n == name {
                    return Some(i);
                }
            }
        }
        // look in parent (function cur_idx-1)
        let parent_idx = cur_idx - 1;
        let (parent_local, parent_upval) = {
            let pf = &self.funcs[parent_idx];
            let mut l = None;
            let mut u = None;
            for (n, r) in pf.locals.iter().rev() {
                if n == name {
                    l = Some(*r);
                    break;
                }
            }
            if l.is_none() {
                for (i, (n, _, _)) in pf.upvals.iter().enumerate() {
                    if n == name {
                        u = Some(i);
                        break;
                    }
                }
            }
            (l, u)
        };
        let (from_local, idx) = match (parent_local, parent_upval) {
            (Some(r), _) => (true, r),
            (None, Some(i)) => (false, i),
            (None, None) => return None,
        };
        // NOTE: capturing from a parent that is not the immediate lexical
        // parent of the *current* frame requires the recursive resolution in
        // the parent first. Our funcs stack is the lexical nesting chain, so
        // resolving one level at a time is correct: we first ensure the name
        // in the parent is itself an upvalue if it's not a local there.
        if !from_local {
            // parent's upvalue idx already exists; ensure it by resolving in parent context.
            // (It exists per the search above.)
        } else {
            // local in parent: fine as-is.
        }
        let f = &mut self.funcs[cur_idx];
        // encode: upvals entries store (name, is_local_from_parent, parent_index)
        // The Closure instruction encoding carries this; see compile_closure.
        f.upvals.push((name.to_string(), from_local, idx));
        Some(f.upvals.len() - 1)
    }

    // ----- expression parsing -----
    // Result of an expression: a register holding the value, and whether the
    // register is "owned" (caller frees by resetting freereg).
    fn expr(&mut self, prec: i32) -> Result<ExprRes, LexError> {
        self.expr_bp(prec)
    }

    fn expr_bp(&mut self, _min_bp: i32) -> Result<ExprRes, LexError> {
        // Pratt-lite with true short-circuit for and/or: rhs op subtree is
        // emitted *after* the conditional jump, so it is never evaluated
        // when short-circuited. `and` binds tighter (2) than `or` (1).
        let mut lhs = self.unary()?;
        loop {
            // short-circuit ops handled inline
            let curop: &str = match &self.lx.cur {
                Tok::Name(n) if n == "or" => "or",
                Tok::Name(n) if n == "and" => "and",
                _ => "",
            };
            if !curop.is_empty() {
                let prio = if curop == "or" { 1 } else { 2 };
                if prio <= _min_bp {
                    break;
                }
                self.next_token()?;
                let lr = self.materialize(lhs)?;
                let r = self.alloc_reg();
                self.emit_abc(Op::Move, r, lr, 0);
                if curop == "or" {
                    // if lhs truthy: skip rhs evaluation entirely
                    self.emit_abc(Op::Test, lr, 0, 1); // truthy -> skip next
                    let jend = self.emit_abc(Op::Jmp, 0, 0, 0);
                    let rhs = self.expr_bp(prio)?;
                    let _ = jend;
                    let rr = self.materialize(rhs)?;
                    if rr != r {
                        self.emit_abc(Op::Move, r, rr, 0);
                    }
                    let here = unsafe { (*self.proto()).code.len() };
                    unsafe { self.code_set(jend, encode_sbx(Op::Jmp, 0, here as i32 - jend as i32 - 1)); }
                } else {
                    // and: if lhs falsy, result is lhs; skip rhs
                    self.emit_abc(Op::Test, lr, 0, 0); // falsy -> skip next
                    let jend = self.emit_abc(Op::Jmp, 0, 0, 0);
                    let rhs = self.expr_bp(prio)?;
                    let rr = self.materialize(rhs)?;
                    if rr != r {
                        self.emit_abc(Op::Move, r, rr, 0);
                    }
                    let here = unsafe { (*self.proto()).code.len() };
                    unsafe { self.code_set(jend, encode_sbx(Op::Jmp, 0, here as i32 - jend as i32 - 1)); }
                }
                lhs = ExprRes { reg: r, owned_from: None, kind: ValKind::Reg, upidx: 0, constidx: 0, call_pc: None, get_pc: None, write_pc: None };
                continue;
            }
            let (op_s, lbp, rbp) = match self.peek_binop() {
                Some(x) => x,
                None => break,
            };
            if lbp <= _min_bp {
                break;
            }
            self.next_token()?;
            let rhs = self.expr_bp(rbp)?;
            lhs = self.combine(lhs, op_s, rhs)?;
        }
        Ok(lhs)
    }

    fn peek_binop(&self) -> Option<(&'static str, i32, i32)> {
        // precedence (PUC): or=1, and=2, comparisons=3, ..=5 (right), +-=6, */%=7, ^=10 (right), unary=8
        match &self.lx.cur {
            Tok::Name(n) if n == "or" => Some(("or", 1, 1)),
            Tok::Name(n) if n == "and" => Some(("and", 2, 2)),
            Tok::Sym(s) if s == "<" || s == ">" || s == "<=" || s == ">=" || s == "~=" || s == "==" => Some((leak(s), 3, 3)),
            Tok::Sym(s) if s == ".." => Some(("..", 5, 4)),
            Tok::Sym(s) if s == "+" || s == "-" => Some((leak(s), 6, 6)),
            Tok::Sym(s) if s == "*" || s == "/" || s == "%" => Some((leak(s), 7, 7)),
            Tok::Sym(s) if s == "^" => Some(("^", 10, 9)),
            _ => None,
        }
    }

    fn unary(&mut self) -> Result<ExprRes, LexError> {
        match &self.lx.cur {
            Tok::Name(n) if n == "not" => {
                self.next_token()?;
                let e = self.expr_bp(8)?;
                let er = self.materialize(e)?;
                let r = self.alloc_reg();
                let wpc = self.emit_abc(Op::Not, r, er, 0);
                Ok(ExprRes { reg: r, owned_from: None, kind: ValKind::Reg, upidx: 0, constidx: 0, call_pc: None, get_pc: None, write_pc: Some(wpc) })
            }
            Tok::Sym(s) if s == "-" => {
                self.next_token()?;
                let e = self.expr_bp(8)?;
                let er = self.materialize(e)?;
                let r = self.alloc_reg();
                let wpc = self.emit_abc(Op::Unm, r, er, 0);
                Ok(ExprRes { reg: r, owned_from: None, kind: ValKind::Reg, upidx: 0, constidx: 0, call_pc: None, get_pc: None, write_pc: Some(wpc) })
            }
            Tok::Sym(s) if s == "#" => {
                self.next_token()?;
                let e = self.expr_bp(8)?;
                let er = self.materialize(e)?;
                let r = self.alloc_reg();
                let wpc = self.emit_abc(Op::Len, r, er, 0);
                Ok(ExprRes { reg: r, owned_from: None, kind: ValKind::Reg, upidx: 0, constidx: 0, call_pc: None, get_pc: None, write_pc: Some(wpc) })
            }
            _ => self.primary(),
        }
    }

    fn combine(&mut self, lhs: ExprRes, op: &str, rhs: ExprRes) -> Result<ExprRes, LexError> {
        let lr = lhs.reg;
        let rr = rhs.reg;
        let base_freereg = self.cur_func().freereg;
        let _ = base_freereg;
        match op {
            "or" => {
                // result = lhs if truthy else rhs. Both operands are already
                // evaluated into registers (rhs evaluated by expr_bp before
                // combine, which loses short-circuit side effects — but for
                // pure values it is correct; short-circuit matters only for
                // side-effecting rhs. To keep it correct we handle and/or at
                // expr_bp level instead; see expr_bp override below. This
                // branch is reached only when expr_bp fell through with
                // pre-evaluated operands: still needs correct value pick.)
                let r = self.alloc_reg();
                self.emit_abc(Op::Move, r, lr, 0);
                self.emit_abc(Op::Test, lr, 0, 0); // if falsy -> skip next
                let j1 = self.emit_abc(Op::Jmp, 0, 0, 0); // patched to end
                self.emit_abc(Op::Move, r, rr, 0);
                let here = unsafe { (*self.proto()).code.len() };
                unsafe { self.code_set(j1, encode_sbx(Op::Jmp, 0, here as i32 - (j1 as i32) - 1)); }
                Ok(ExprRes { reg: r, owned_from: Some(lhs_owned_base(lhs)), kind: ValKind::Reg, upidx: 0, constidx: 0, call_pc: None, get_pc: None, write_pc: None })
            }
            "and" => {
                let r = self.alloc_reg();
                self.emit_abc(Op::Move, r, lr, 0);
                self.emit_abc(Op::Test, lr, 0, 1); // if truthy -> skip next (Jmp to end)
                let j1 = self.emit_abc(Op::Jmp, 0, 0, 0);
                self.emit_abc(Op::Move, r, rr, 0);
                let here = unsafe { (*self.proto()).code.len() };
                unsafe { self.code_set(j1, encode_sbx(Op::Jmp, 0, here as i32 - (j1 as i32) - 1)); }
                Ok(ExprRes { reg: r, owned_from: Some(lhs_owned_base(lhs)), kind: ValKind::Reg, upidx: 0, constidx: 0, call_pc: None, get_pc: None, write_pc: None })
            }
            "+" | "-" | "*" | "/" | "%" | "^" => {
                let opc = match op {
                    "+" => Op::Add, "-" => Op::Sub, "*" => Op::Mul, "/" => Op::Div, "%" => Op::Mod, _ => Op::Pow,
                };
                let r = self.alloc_reg();
                let rk1 = self.rk_of(lhs)?;
                let rk2 = self.rk_of(rhs)?;
                let wpc = self.emit_abc(opc, r, rk1, rk2);
                Ok(ExprRes { reg: r, owned_from: Some(lhs_owned_base(lhs)), kind: ValKind::Reg, upidx: 0, constidx: 0, call_pc: None, get_pc: None, write_pc: Some(wpc) })
            }
            ".." => {
                let lreg = self.materialize(lhs)?;
                let rreg = self.materialize(rhs)?;
                let r = self.alloc_reg();
                let wpc = self.emit_abc(Op::Concat, r, lreg, rreg);
                Ok(ExprRes { reg: r, owned_from: None, kind: ValKind::Reg, upidx: 0, constidx: 0, call_pc: None, get_pc: None, write_pc: Some(wpc) })
            }
            "==" | "~=" | "<" | ">" | "<=" | ">=" => {
                let r = self.alloc_reg();
                // emit conditional skip + LoadBool
                let cond_op = match op {
                    "==" => Some(Op::Eq),
                    "~=" => Some(Op::Eq),
                    "<" => Some(Op::Lt),
                    "<=" => Some(Op::Le),
                    ">" => Some(Op::Lt),   // swap operands
                    ">=" => Some(Op::Le),  // swap
                    _ => None,
                }.unwrap();
                let (a_op, b_op) = if op == ">" || op == ">=" {
                    let x = self.rk_of(rhs)?;
                    let y = self.rk_of(lhs)?;
                    (x, y)
                } else {
                    let x = self.rk_of(lhs)?;
                    let y = self.rk_of(rhs)?;
                    (x, y)
                };
                let expect = if op == "~=" { 0 } else { 1 };
                // cond: if tru != expect then skip next instruction.
                // Materialize true/false without Jmp: on cond false skip
                // LoadBool(true); on cond true LoadBool(true, c=1) skips
                // the following LoadBool(false).
                self.emit_abc(cond_op, expect, a_op, b_op);
                self.emit_abc(Op::LoadBool, r, 1, 1);
                self.emit_abc(Op::LoadBool, r, 0, 0);
                Ok(ExprRes { reg: r, owned_from: Some(lhs_owned_base(lhs)), kind: ValKind::Reg, upidx: 0, constidx: 0, call_pc: None, get_pc: None, write_pc: None })
            }
            _ => Err(LexError(format!("unknown operator {}", op))),
        }
    }

    fn rk_of(&mut self, e: ExprRes) -> Result<usize, LexError> {
        match e.kind {
            ValKind::Const(idx) => Ok(k_index(idx)),
            ValKind::Reg => Ok(e.reg),
            ValKind::UpVal(_) => {
                let r = self.alloc_reg();
                self.emit_abc(Op::GetUpVal, r, e.upidx, 0);
                Ok(r)
            }
            ValKind::Global(_) => {
                let r = self.alloc_reg();
                self.emit_abc(Op::GetGlobal, r, e.constidx, 0);
                Ok(r)
            }
            ValKind::TableIdx(_, _) => Ok(e.reg),
        }
    }

    fn primary(&mut self) -> Result<ExprRes, LexError> {
        let t = self.lx.cur.clone();
        match t {
            Tok::Nil => {
                self.next_token()?;
                let r = self.alloc_reg();
                self.emit_abc(Op::LoadNil, r, 0, 0);
                Ok(simple_reg(r))
            }
            Tok::True | Tok::False => {
                let v = if t == Tok::True { 1 } else { 0 };
                self.next_token()?;
                let r = self.alloc_reg();
                self.emit_abc(Op::LoadBool, r, v, 0);
                Ok(simple_reg(r))
            }
            Tok::Number(x) => {
                self.next_token()?;
                let k = self.const_num(x);
                let r = self.alloc_reg();
                let wpc = self.emit_abx(Op::LoadK, r, k);
                Ok(ExprRes { reg: r, owned_from: None, kind: ValKind::Const(k), upidx: 0, constidx: k, call_pc: None, get_pc: None, write_pc: Some(wpc) })
            }
            Tok::Str(bytes) => {
                self.next_token()?;
                let k = self.const_str(&bytes);
                let r = self.alloc_reg();
                let wpc = self.emit_abx(Op::LoadK, r, k);
                // string literal may be called/indexed: "x":upper() etc.
                let e = ExprRes { reg: r, owned_from: None, kind: ValKind::Const(k), upidx: 0, constidx: k, call_pc: None, get_pc: None, write_pc: Some(wpc) };
                self.suffix_chain(e)
            }
            Tok::Sym(ref s) if s == "..." => {
                self.lx.next_token()?;
                let r = self.alloc_reg();
                let vpc = self.emit_abc(Op::Vararg, r, 1, 0);
                let mut e = simple_reg(r);
                e.call_pc = Some(vpc);
                Ok(e)
            }
            Tok::Sym(ref s) if s == "{" => self.table_ctor(),
            Tok::Sym(ref s) if s == "(" => {
                self.next_token()?;
                let e = self.expr(0)?;
                self.lx.expect_sym(")")?;
                self.suffix_chain(e)
            }
            Tok::Name(ref name) if name == "function" => {
                let start = self.lx.line;
                self.next_token()?;
                self.function_body(start)
            }
            Tok::Name(name) => {
                self.next_token()?;
                let base = self.name_expr(name)?;
                self.suffix_chain(base)
            }
            _ => Err(LexError(format!("unexpected token {:?} at line {}", t, self.lx.line))),
        }
    }

    fn name_expr(&mut self, name: String) -> Result<ExprRes, LexError> {
        if let Some(r) = self.find_local(&name) {
            return Ok(simple_reg(r));
        }
        if let Some(u) = self.resolve_upvalue(&name) {
            return Ok(ExprRes { reg: usize::MAX, owned_from: None, kind: ValKind::UpVal(u), upidx: u, constidx: 0, call_pc: None, get_pc: None, write_pc: None });
        }
        let k = self.const_str(name.as_bytes());
        Ok(ExprRes { reg: usize::MAX, owned_from: None, kind: ValKind::Global(()), constidx: k, upidx: 0, call_pc: None, get_pc: None, write_pc: None })
    }

    /// Postfix chain: `.name`, `[expr]`, `:name(args)`, `(args)`, `"str"`,
    /// `{table}` — all Lua 5.1 primary-expression suffixes. Returns a fresh
    /// register holding the value. The returned ExprRes carries `reg` set;
    /// callers that need multi-values (call in exprlist tail position) go
    /// through `exprlist`'s call handling instead of here.
    fn suffix_chain(&mut self, mut base: ExprRes) -> Result<ExprRes, LexError> {
        loop {
            if self.lx.is_sym(".") {
                self.next_token()?;
                let fname = match self.lx.cur.clone() {
                    Tok::Name(n) => n,
                    _ => return Err(LexError(format!("expected field name after '.' at line {}", self.lx.line))),
                };
                self.next_token()?;
                let br = self.materialize(base)?;
                let k = self.const_str(fname.as_bytes());
                let r = self.alloc_reg();
                let gp = self.emit_abc(Op::GetTableRK, r, br, k_index(k));
                base = ExprRes { reg: r, owned_from: None, kind: ValKind::TableIdx(br, k_index(k)), upidx: 0, constidx: 0, call_pc: None, get_pc: Some(gp), write_pc: Some(gp) };
                continue;
            }
            if self.lx.is_sym("[") {
                self.next_token()?;
                let key = self.expr(0)?;
                self.lx.expect_sym("]")?;
                let br = self.materialize(base)?;
                let krk = self.rk_of(key)?;
                let r = self.alloc_reg();
                let gp = self.emit_abc(Op::GetTableRK, r, br, krk);
                base = ExprRes { reg: r, owned_from: None, kind: ValKind::TableIdx(br, krk), upidx: 0, constidx: 0, call_pc: None, get_pc: Some(gp), write_pc: Some(gp) };
                continue;
            }
            if self.lx.is_sym(":") {
                self.next_token()?;
                let mname = match self.lx.cur.clone() {
                    Tok::Name(n) => n,
                    _ => return Err(LexError(format!("expected method name after ':' at line {}", self.lx.line))),
                };
                self.next_token()?;
                // obj:method(args) == obj.method(obj, ...)
                let br = self.materialize(base)?;
                let r = self.alloc_reg();
                let k = self.const_str(mname.as_bytes());
                let gp = self.emit_abc(Op::GetTableRK, r, br, k_index(k));
                self.reserve(r + 2);
                if br != r + 1 {
                    self.emit_abc(Op::Move, r + 1, br, 0);
                }
                let (nargs_after_self, expanded) = self.parse_args_into(r + 2)?;
                let bfield = if expanded.is_some() { 0 } else { nargs_after_self + 2 };
                let fres = self.emit_abc(Op::Call, r, bfield, 2);
                base = ExprRes { reg: r, owned_from: None, kind: ValKind::Reg, upidx: 0, constidx: 0, call_pc: Some(fres), get_pc: None, write_pc: None };
                continue;
            }
            if self.lx.is_sym("(") || matches!(&self.lx.cur, Tok::Str(_)) || self.lx.is_sym("{") {
                // plain call: f(args) / f"str" / f{table}
                let fr = self.materialize(base)?;
                let base_reg = self.alloc_reg();
                if fr != base_reg {
                    self.emit_abc(Op::Move, base_reg, fr, 0);
                }
                let (nargs, expanded) = self.parse_args_into(base_reg + 1)?;
                let bfield = if expanded.is_some() { 0 } else { nargs + 1 };
                let cpc = self.emit_abc(Op::Call, base_reg, bfield, 2);
                base = ExprRes { reg: base_reg, owned_from: None, kind: ValKind::Reg, upidx: 0, constidx: 0, call_pc: Some(cpc), get_pc: None, write_pc: None };
                continue;
            }
            break;
        }
        Ok(base)
    }

    /// Parse call arguments placing fixed args at dst, dst+1, ... starting
    /// from register `dst`. If the final argument is a call/vararg
    /// expression it is expanded to multret at the next slot (using Spread
    /// when its result base differs) and returned via the Option.
    fn parse_args_into(&mut self, dst: usize) -> Result<(usize, Option<ExprRes>), LexError> {
        if self.lx.is_sym("(") {
            self.next_token()?;
            if self.lx.is_sym(")") {
                self.next_token()?;
                return Ok((0, None));
            }
            let mut k = 0usize;
            loop {
                self.reserve(dst + k);
                let e = self.expr(0)?;
                if self.lx.accept_sym(",")? {
                    let r = self.materialize(e)?;
                    self.reserve(dst + k + 1);
                    if r != dst + k {
                        self.emit_abc(Op::Move, dst + k, r, 0);
                    }
                    k += 1;
                    continue;
                }
                self.lx.expect_sym(")")?;
                if e.call_pc.is_some() {
                    let oldbase = self.expand_multi(e, None);
                    let target = dst + k;
                    if oldbase != target {
                        self.reserve(target + 1);
                        self.emit_abc(Op::Spread, oldbase, target, 0);
                    }
                    return Ok((k, Some(e)));
                }
                let r = self.materialize(e)?;
                self.reserve(dst + k + 1);
                if r != dst + k {
                    self.emit_abc(Op::Move, dst + k, r, 0);
                }
                return Ok((k + 1, None));
            }
        }
        match self.lx.cur {
            Tok::Str(_) => {
                let e = self.primary()?;
                let r = self.materialize(e)?;
                self.reserve(dst + 1);
                if r != dst {
                    self.emit_abc(Op::Move, dst, r, 0);
                }
                Ok((1, None))
            }
            Tok::Sym(ref s) if s == "{" => {
                let e = self.table_ctor()?;
                let r = self.materialize(e)?;
                self.reserve(dst + 1);
                if r != dst {
                    self.emit_abc(Op::Move, dst, r, 0);
                }
                Ok((1, None))
            }
            _ => Err(LexError(format!("expected call arguments at line {}", self.lx.line))),
        }
    }

    fn table_ctor(&mut self) -> Result<ExprRes, LexError> {
        // current token '{'
        self.next_token()?;
        let r = self.alloc_reg();
        // Pointer to the NewTable instruction; its B/C size hints are patched
        // once the constructor items have been counted.
        let ct_idx = self.emit_abc(Op::NewTable, r, 0, 0);
        let mut nlist = 0usize;
        let mut nhash = 0usize;
        loop {
            if self.lx.accept_sym("}")? {
                break;
            }
            if self.lx.is_sym("[") {
                self.next_token()?;
                let k = self.expr(0)?;
                self.lx.expect_sym("]")?;
                self.lx.expect_sym("=")?;
                let v = self.expr(0)?;
                let krk = self.rk_of(k)?;
                let vrk = self.rk_of(v)?;
                self.emit_abc(Op::SetTableRK, r, krk, vrk);
                nhash += 1;
            } else if matches!(&self.lx.cur, Tok::Name(_)) && self.peek_is_assign_after_name()? {
                let name = match &self.lx.cur { Tok::Name(n) => n.clone(), _ => unreachable!() };
                self.next_token()?;
                self.lx.expect_sym("=")?;
                let v = self.expr(0)?;
                let vrk = self.rk_of(v)?;
                let k = self.const_str(name.as_bytes());
                self.emit_abc(Op::SetTableRK, r, k_index(k), vrk);
                nhash += 1;
            } else {
                let v = self.expr(0)?;
                nlist += 1;
                let nk = self.const_num(nlist as f64);
                let vrk = self.rk_of(v)?;
                self.emit_abc(Op::SetTableRK, r, k_index(nk), vrk);
            }
            if !self.lx.accept_sym(",")? {
                self.lx.accept_sym(";")?;
            }
            if self.lx.is_sym("}") {
                self.next_token()?;
                break;
            }
        }
        self.code_set(ct_idx, encode(Op::NewTable, r, nhash.min(511), nlist.min(511)));
        Ok(simple_reg(r))
    }

    fn peek_is_assign_after_name(&mut self) -> Result<bool, LexError> {
        // lookahead: current token is Name; is the next token '='?
        // Save the complete lexer state and restore it after the probe.
        let save_pos = self.lx.pos;
        let save_line = self.lx.line;
        let save_cur = self.lx.cur.clone();
        let save_peek = self.lx.peeked.clone();
        self.lx.next_token()?;
        let is_eq = self.lx.is_sym("=");
        self.lx.pos = save_pos;
        self.lx.line = save_line;
        self.lx.cur = save_cur;
        self.lx.peeked = save_peek;
        Ok(is_eq)
    }

    fn function_body(&mut self, _start_line: i32) -> Result<ExprRes, LexError> {
        // '(' params ')'
        self.lx.expect_sym("(")?;
        let mut params: Vec<String> = Vec::new();
        let mut is_vararg = false;
        loop {
            if self.lx.is_sym(")") {
                break;
            }
            if self.lx.is_sym("...") {
                is_vararg = true;
                self.next_token()?;
                break;
            }
            match self.lx.cur.clone() {
                Tok::Name(n) => {
                    params.push(n);
                    self.next_token()?;
                }
                _ => return Err(LexError(format!("expected parameter name at line {}", self.lx.line))),
            }
            if !self.lx.accept_sym(",")? {
                break;
            }
        }
        self.lx.expect_sym(")")?;
        // create child builder
        let child_proto = self.st.new_proto();
        let mut fb = FuncBuilderState {
            proto: child_proto,
            locals: Vec::new(),
            upvals: Vec::new(),
            n_locals: 0,
            scope_depth: 0,
            is_vararg,
            param_count: params.len(),
            freereg: 0,
        };
        for p in &params {
            let r = fb.freereg;
            fb.freereg += 1;
            fb.locals.push((p.clone(), r));
        }
        unsafe {
            (*child_proto).param_count = params.len();
            (*child_proto).is_vararg = is_vararg;
            (*child_proto).linedefined = _start_line;
            (*child_proto).max_stack = params.len().max(1);
        }
        self.funcs.push(fb);
        // body until 'end'
        let res = self.block();
        if res.is_ok() {
            if let Err(e) = self.expect_name("end") {
                self.funcs.pop();
                return Err(e);
            }
        }
        // pop builder
        let done = self.funcs.pop().unwrap();
        if let Err(e) = res {
            return Err(e);
        }
        unsafe {
            (*child_proto).lastlinedefined = self.lx.line;
            for (n, from_local, idx) in &done.upvals {
                (*child_proto).upvals_info.push(UpValInfo { name: n.clone(), from_local: *from_local, index: *idx });
            }
        }
        // implicit return nil — emitted into the CHILD proto (builder still
        // on stack during its own block; after pop we must target child
        // explicitly, not the parent).
        unsafe {
            (*child_proto).code.push(encode(Op::LoadNil, 0, 0, 0));
            (*child_proto).code.push(encode(Op::Return, 0, 1, 0));
        }
        // closure in parent: register child proto in parent's protos vec;
        // Closure encodes idx with B=idx&0x1ff, C=idx>>9 (vm decodes same).
        let idx = unsafe {
            let p = self.proto();
            (*p).protos.push(child_proto);
            (*p).protos.len() - 1
        };
        let r = self.alloc_reg();
        self.emit_abc(Op::Closure, r, idx & 0x1ff, (idx >> 9) & 0x1ff);
        // emit upvalue descriptors immediately after Closure (PUC style)
        for (_n, from_local, idx) in &done.upvals {
            let (b, c) = if *from_local { (1usize, *idx) } else { (0usize, *idx) };
            self.emit_abc(if *from_local { Op::Move } else { Op::GetUpVal }, 0, b, c);
        }
        Ok(simple_reg(r))
    }

    fn block(&mut self) -> Result<(), LexError> {
        loop {
            match &self.lx.cur {
                Tok::Eof => break,
                Tok::Name(n) if n == "end" => break,
                Tok::Name(n) if n == "else" => break,
                Tok::Name(n) if n == "elseif" => break,
                Tok::Name(n) if n == "until" => break,
                Tok::Sym(s) if s == "}" => break,
                _ => self.statement()?,
            }
        }
        Ok(())
    }

    fn statement(&mut self) -> Result<(), LexError> {
        match self.lx.cur.clone() {
            Tok::Name(ref n) if n == "do" => {
                self.next_token()?;
                let saved = self.cur_func().locals.len();
                self.block()?;
                self.expect_name("end")?;
                self.cur_func().locals.truncate(saved);
                Ok(())
            }
            Tok::Name(ref n) if n == "local" => {
                self.next_token()?;
                if self.lx.accept_name("function")? {
                    // local function NAME funcbody
                    let name = match self.lx.cur.clone() {
                        Tok::Name(x) => x,
                        _ => return Err(LexError(format!("expected function name at line {}", self.lx.line))),
                    };
                    self.next_token()?; // name
                    let r = self.declare_local(name);
                    let e = self.function_body(self.lx.line)?;
                    self.emit_abc(Op::Move, r, e.reg, 0);
                    return Ok(());
                }
                let mut names: Vec<String> = Vec::new();
                loop {
                    match self.lx.cur.clone() {
                        Tok::Name(x) => {
                            names.push(x);
                            self.next_token()?;
                        }
                        _ => return Err(LexError(format!("expected local name at line {}", self.lx.line))),
                    }
                    if !self.lx.accept_sym(",")? {
                        break;
                    }
                }
                let mut regs: Vec<usize> = Vec::new();
                for _ in &names {
                    regs.push(self.alloc_reg());
                }
                if self.lx.accept_sym("=")? {
                    let vals = self.exprlist()?;
                    let ntargets = regs.len();
                    let nvals = vals.len();
                    let include_last = if nvals < ntargets && nvals > 0 && vals[nvals - 1].call_pc.is_some() {
                        true
                    } else {
                        false
                    };
                    let fixed = if include_last { nvals - 1 } else { nvals.min(ntargets) };
                    for i in 0..fixed {
                        let v = vals[i];
                        let dst = regs[i];
                        if v.reg != dst {
                            if let Some(wp) = v.write_pc {
                                let code = unsafe { &(*self.proto()).code };
                                if wp < code.len() && a(code[wp]) == v.reg {
                                    let ins = code[wp];
                                    let newins = (ins & !(0xffu32 << 6)) | ((dst as u32) << 6);
                                    self.code_set(wp, newins);
                                    continue;
                                }
                            }
                        }
                        let src = self.materialize(v)?;
                        if src != dst {
                            self.emit_abc(Op::Move, dst, src, 0);
                        }
                    }
                    if include_last {
                        let want = ntargets - fixed;
                        let base = self.expand_multi(vals[nvals - 1], Some(want));
                        self.reserve(base + want);
                        for k in 0..want {
                            let dst = regs[fixed + k];
                            if dst != base + k {
                                self.emit_abc(Op::Move, dst, base + k, 0);
                            }
                        }
                    } else {
                        for i in fixed..ntargets {
                            self.emit_abc(Op::LoadNil, regs[i], 0, 0);
                        }
                    }
                } else {
                    for &dst in &regs {
                        self.emit_abc(Op::LoadNil, dst, 0, 0);
                    }
                }
                // declare locals now that initializers evaluated
                for (i, name) in names.into_iter().enumerate() {
                    let f = self.cur_func();
                    f.locals.push((name, regs[i]));
                }
                Ok(())
            }
            Tok::Name(ref n) if n == "if" => self.if_stmt(),
            Tok::Name(ref n) if n == "while" => {
                self.next_token()?;
                let cond_start = unsafe { (*self.proto()).code.len() };
                let c = self.expr(0)?;
                let cr = self.materialize(c)?;
                // if not cond jump to end
                self.emit_abc(Op::Test, cr, 0, 0);
                let jexit = self.emit_abc(Op::Jmp, 0, 0, 0);
                self.lx.expect_name("do")?;
                let saved_breaks = std::mem::take(&mut self.break_sites);
                self.block()?;
                let breaks = std::mem::take(&mut self.break_sites);
                self.break_sites = saved_breaks;
                self.expect_name("end")?;
                let back = self.emit_abc(Op::Jmp, 0, 0, 0);
                let here = unsafe { (*self.proto()).code.len() };
                unsafe {
                    self.code_set(back, encode_sbx(Op::Jmp, 0, cond_start as i32 - back as i32 - 1));
                    self.code_set(jexit, encode_sbx(Op::Jmp, 0, here as i32 - jexit as i32 - 1));
                    for b in breaks {
                        self.code_set(b, encode_sbx(Op::Jmp, 0, here as i32 - b as i32 - 1));
                    }
                }
                Ok(())
            }
            Tok::Name(ref n) if n == "repeat" => {
                self.next_token()?;
                let start = unsafe { (*self.proto()).code.len() };
                let saved = self.cur_func().locals.len();
                let saved_breaks = std::mem::take(&mut self.break_sites);
                self.block()?;
                let breaks = std::mem::take(&mut self.break_sites);
                self.break_sites = saved_breaks;
                self.expect_name("until")?;
                let c = self.expr(0)?;
                let cr = self.materialize(c)?;
                self.emit_abc(Op::Test, cr, 0, 0); // if cond truthy jump back? invert:
                // repeat: loop while not cond. Test(c,0 as C means: if falsy skip next) -> use:
                // TEST cr 0 : if (truthy != 0) pc++ i.e. if truthy skip Jmp; else Jmp back.
                let jback = self.emit_abc(Op::Jmp, 0, 0, 0);
                // adjust: Test above already emitted with C=0 meaning skip-next-on-truthy. Good.
                let here = unsafe { (*self.proto()).code.len() };
                unsafe {
                    self.code_set(jback, encode_sbx(Op::Jmp, 0, start as i32 - jback as i32 - 1));
                    for b in breaks {
                        self.code_set(b, encode_sbx(Op::Jmp, 0, here as i32 - b as i32 - 1));
                    }
                }
                self.cur_func().locals.truncate(saved);
                Ok(())
            }
            Tok::Name(ref n) if n == "for" => self.for_stmt(),
            Tok::Name(ref n) if n == "return" => {
                self.next_token()?;
                let at_block_end = matches!(&self.lx.cur, Tok::Eof)
                    || matches!(&self.lx.cur, Tok::Name(x) if x == "end" || x == "else" || x == "elseif" || x == "until");
                match at_block_end {
                    true => {
                        let r0 = 0;
                        self.emit_abc(Op::LoadNil, r0, 0, 0);
                        self.emit_abc(Op::Return, r0, 0, 0);
                    }
                    false => {
                        let vals = self.exprlist()?;
                        let n = vals.len();
                        if n == 1 && vals[0].call_pc.is_some() {
                            let base = self.expand_multi(vals[0], None);
                            self.emit_abc(Op::Return, base, 0, 0);
                        } else if n > 0 {
                            let base = self.materialize_contig(vals)?;
                            self.emit_abc(Op::Return, base, n + 1, 0);
                        } else {
                            self.emit_abc(Op::Return, 0, 1, 0);
                        }
                    }
                }
                Ok(())
            }
            Tok::Name(ref n) if n == "break" => {
                self.next_token()?;
                // syntax check for enclosing loop is done by for/while handlers recording break sites;
                // emit Jmp patched by loop handler via pending stack.
                let j = self.emit_abc(Op::Jmp, 0, 0, 0);
                self.break_sites.push(j);
                Ok(())
            }
            Tok::Name(ref n) if n == "function" => {
                // function a.b.c:m (...) ... end  /  function name (...) ... end
                self.next_token()?;
                self.funcdef_stmt()
            }
            Tok::Sym(ref s) if s == ";" => {
                self.next_token()?;
                Ok(())
            }
            _ => {
                // assignment or call statement
                let first = self.exprlist()?;
                if self.lx.is_sym("=") {
                    self.next_token()?;
                    let vals = self.exprlist()?;
                    let ntargets = first.len();
                    let nvals = vals.len();
                    let include_last = if nvals < ntargets && nvals > 0 && vals[nvals - 1].call_pc.is_some() {
                        true
                    } else {
                        false
                    };
                    let fixed = if include_last { nvals - 1 } else { nvals.min(ntargets) };
                    for i in 0..fixed {
                        self.assign_to(first[i], vals[i])?;
                    }
                    if include_last {
                        let want = ntargets - fixed;
                        let base = self.expand_multi(vals[nvals - 1], Some(want));
                        self.reserve(base + want);
                        for k in 0..want {
                            self.assign_to(first[fixed + k], simple_reg(base + k))?;
                        }
                    } else {
                        for i in fixed..ntargets {
                            let r = self.alloc_reg();
                            self.emit_abc(Op::LoadNil, r, 0, 0);
                            self.assign_to(first[i], simple_reg(r))?;
                        }
                    }
                    Ok(())
                } else {
                    // call statement: first must be a call expr (we mark by kind)
                    if first.len() == 1 {
                        // ensure it was a call: materialize already emitted call with 0 results? Our call expr emits Call with C=2 (1 value). For statement we need 0 results: re-emit is messy; accept C=2 and discard.
                        let e = first[0];
                        let _ = self.materialize(e);
                    }
                    Ok(())
                }
            }
        }
    }

    fn expect_name(&mut self, n: &str) -> Result<(), LexError> {
        if self.lx.accept_name(n)? {
            Ok(())
        } else {
            Err(LexError(format!("expected '{}' at line {}", n, self.lx.line)))
        }
    }

    fn if_stmt(&mut self) -> Result<(), LexError> {
        self.next_token()?;
        let mut jumps: Vec<usize> = Vec::new();
        loop {
            let c = self.expr(0)?;
            let cr = self.materialize(c)?;
            self.lx.expect_name("then")?;
            self.emit_abc(Op::Test, cr, 0, 0); // if falsy skip Jmp
            let jcond = self.emit_abc(Op::Jmp, 0, 0, 0); // -> next elseif/else/end
            let saved = self.cur_func().locals.len();
            self.block()?;
            self.cur_func().locals.truncate(saved);
            // jump over remaining branches
            let jend = self.emit_abc(Op::Jmp, 0, 0, 0);
            jumps.push(jend);
            let here = unsafe { (*self.proto()).code.len() };
            unsafe {
                self.code_set(jcond, encode_sbx(Op::Jmp, 0, here as i32 - jcond as i32 - 1));
            }
            if self.lx.cur_name("elseif") {
                self.next_token()?;
                continue;
            }
            if self.lx.cur_name("else") {
                self.next_token()?;
                let saved = self.cur_func().locals.len();
                self.block()?;
                self.cur_func().locals.truncate(saved);
            }
            break;
        }
        self.expect_name("end")?;
        let here = unsafe { (*self.proto()).code.len() };
        for j in jumps {
            unsafe {
                self.code_set(j, encode_sbx(Op::Jmp, 0, here as i32 - j as i32 - 1));
            }
        }
        Ok(())
    }

    fn for_stmt(&mut self) -> Result<(), LexError> {
        self.next_token()?; // 'for'
        let name1 = match self.lx.cur.clone() {
            Tok::Name(x) => x,
            _ => return Err(LexError(format!("expected loop variable at line {}", self.lx.line))),
        };
        self.next_token()?;
        if self.lx.accept_sym("=")? {
            // numeric for
            let init = self.expr(0)?;
            self.lx.expect_sym(",")?;
            let limit = self.expr(0)?;
            let step = if self.lx.accept_sym(",")? {
                self.expr(0)?
            } else {
                ExprRes { reg: usize::MAX, owned_from: None, kind: ValKind::Const(usize::MAX), upidx: 0, constidx: usize::MAX, call_pc: None, get_pc: None, write_pc: None }
            };
            self.lx.expect_name("do")?;
            // layout: [init, limit, step, index, var] at base..base+4.
            // Reserve the 5-slot block first so temp regs used to evaluate
            // the three expressions live above it and cannot clobber it.
            let base = self.cur_func().freereg;
            self.reserve(base + 5);
            let ir = self.materialize(init)?;
            let lr = self.materialize(limit)?;
            let sr = if step.kind == ValKind::Const(usize::MAX) {
                let one = self.const_num(1.0);
                let r = self.alloc_reg();
                self.emit_abx(Op::LoadK, r, one);
                r
            } else {
                self.materialize(step)?
            };
            self.emit_abc(Op::Move, base, ir, 0);
            self.emit_abc(Op::Move, base + 1, lr, 0);
            self.emit_abc(Op::Move, base + 2, sr, 0);
            self.emit_abc(Op::Move, base + 3, ir, 0);
            let prep_pc = self.emit_abc(Op::ForPrep, base, 0, 0);
            let var_r = base + 4;
            self.reserve(base + 5);
            let saved_locals = self.cur_func().locals.len();
            self.cur_func().locals.push((name1, var_r));
            let saved_breaks = std::mem::take(&mut self.break_sites);
            self.block()?;
            self.cur_func().locals.truncate(saved_locals);
            let loop_pc = unsafe { (*self.proto()).code.len() };
            // ForLoop base: index += step; if index <= limit continue
            self.emit_abc(Op::ForLoop, base, 0, 0);
            // Jmp back to loop body start = ForPrep+1 (first body instr)
            let jback = self.emit_abc(Op::Jmp, 0, 0, 0);
            let end_pc = unsafe { (*self.proto()).code.len() };
            unsafe {
                self.code_set(jback, encode_sbx(Op::Jmp, 0, (prep_pc + 1) as i32 - jback as i32 - 1));
                // ForPrep B field = offset from prep to end_pc (just past ForLoop)
                self.code_set(prep_pc, encode(Op::ForPrep, base, (end_pc as i32 - prep_pc as i32) as usize, 0));
            }
            // close locals
            self.cur_func().freereg = base;
            self.expect_name("end")?;
            let breaks = std::mem::take(&mut self.break_sites);
            for b in breaks {
                unsafe {
                    self.code_set(b, encode_sbx(Op::Jmp, 0, end_pc as i32 - b as i32 - 1));
                }
            }
            self.break_sites = saved_breaks;
            Ok(())
        } else {
            // generic for: name1 [, name2...] in exprlist do ... end
            let mut names = vec![name1];
            while self.lx.accept_sym(",")? {
                match self.lx.cur.clone() {
                    Tok::Name(x) => {
                        names.push(x);
                        self.next_token()?;
                    }
                    _ => return Err(LexError(format!("expected loop variable at line {}", self.lx.line))),
                }
            }
            self.expect_name("in")?;
            let iter_fns = self.exprlist()?;
            self.lx.expect_name("do")?;
            // layout: base: [iter, state, control], loop vars at base+3..
            let base: usize;
            let var_base: usize;
            if iter_fns.len() == 1 && iter_fns[0].call_pc.is_some() {
                // `for ... in f(...)`: call must produce all results (C=0)
                let e = iter_fns[0];
                let pc = e.call_pc.unwrap();
                let ins = { let code = unsafe { &(*self.proto()).code }; code[pc] };
                let call_a = crate::opcode::a(ins);
                let call_b = crate::opcode::b(ins);
                let newins = encode(Op::Call, call_a, call_b, 0);
                self.code_set(pc, newins);
                base = e.reg;
                self.reserve(base + 3 + names.len());
                var_base = base + 3;
            } else {
                base = self.cur_func().freereg;
                self.reserve(base + 3 + names.len());
                for i in 0..3 {
                    if i < iter_fns.len() {
                        let r = self.materialize(iter_fns[i])?;
                        self.emit_abc(Op::Move, base + i, r, 0);
                    } else {
                        self.emit_abc(Op::LoadNil, base + i, 0, 0);
                    }
                }
                var_base = base + 3;
            }
            let saved_locals = self.cur_func().locals.len();
            for (i, n) in names.iter().enumerate() {
                self.cur_func().locals.push((n.clone(), var_base + i));
            }
            let loop_start = unsafe { (*self.proto()).code.len() };
            // TForCall: call iterator(state, control) -> var_base.., control updated
            self.emit_abc(Op::TForCall, base, var_base, names.len());
            // exit if first var nil: TEST var_base 0 -> skip Jmp to test? Use: if nil jump end
            self.emit_abc(Op::Test, var_base, 0, 0); // if falsy(truthy!=C) pc++ skip next
            let jexit = self.emit_abc(Op::Jmp, 0, 0, 0);
            let saved_breaks = std::mem::take(&mut self.break_sites);
            self.block()?;
            let breaks = std::mem::take(&mut self.break_sites);
            self.break_sites = saved_breaks;
            let jback = self.emit_abc(Op::Jmp, 0, 0, 0);
            unsafe {
                self.code_set(jback, encode_sbx(Op::Jmp, 0, loop_start as i32 - jback as i32 - 1));
            }
            let end_pc = unsafe { (*self.proto()).code.len() };
            unsafe {
                self.code_set(jexit, encode_sbx(Op::Jmp, 0, end_pc as i32 - jexit as i32 - 1));
                for b in breaks {
                    self.code_set(b, encode_sbx(Op::Jmp, 0, end_pc as i32 - b as i32 - 1));
                }
            }
            self.cur_func().locals.truncate(saved_locals);
            self.cur_func().freereg = base;
            self.expect_name("end")?;
            Ok(())
        }
    }

    fn funcdef_stmt(&mut self) -> Result<(), LexError> {
        // target: Name ('.' Name)* (':' Name)?  then function body
        let name = match self.lx.cur.clone() {
            Tok::Name(x) => x,
            _ => return Err(LexError(format!("expected function name at line {}", self.lx.line))),
        };
        self.next_token()?;
        // resolve base value + path
        // build expression chain: _G[name] or local/upval with .field / :field
        let mut cur = self.name_expr(name)?;
        let mut is_method = false;
        loop {
            if self.lx.accept_sym(".")? {
                let fname = match self.lx.cur.clone() {
                    Tok::Name(x) => x,
                    _ => return Err(LexError("expected field name".into())),
                };
                self.next_token()?;
                let cr = self.materialize(cur)?;
                let r = self.alloc_reg();
                let k = self.const_str(fname.as_bytes());
                self.emit_abc(Op::GetTableRK, r, cr, k_index(k));
                cur = simple_reg(r);
                continue;
            }
            if self.lx.accept_sym(":")? {
                is_method = true;
                let fname = match self.lx.cur.clone() {
                    Tok::Name(x) => x,
                    _ => return Err(LexError("expected method name".into())),
                };
                self.next_token()?;
                let cr = self.materialize(cur)?;
                let k = self.const_str(fname.as_bytes());
                let body = self.function_body_with_self(is_method)?;
                let br = self.materialize(body)?;
                self.emit_abc(Op::SetTableRK, cr, k_index(k), br);
                return Ok(());
            }
            break;
        }
        let body = self.function_body_with_self(is_method)?;
        self.assign_to(cur, body)?;
        Ok(())
    }

    fn function_body_with_self(&mut self, _method: bool) -> Result<ExprRes, LexError> {
        // method sugar: insert implicit 'self' param. Our function_body parses
        // params from '('; prepend by handling here: rewrite is complex, so we
        // instead parse normally and if method, the body parser must have a
        // 'self' local at reg 0. Implement by pushing a fake param: simplest
        // is to call function_body, which reads '(' ...; we intercept by
        // temporarily injecting: we cannot easily. Alternative: parse params
        // ourselves here (duplicate logic) when method.
        if !_method {
            return self.function_body(self.lx.line);
        }
        // method: expect '(' params ')'
        self.lx.expect_sym("(")?;
        let mut params: Vec<String> = vec!["self".to_string()];
        let mut is_vararg = false;
        loop {
            if self.lx.is_sym(")") { break; }
            if self.lx.is_sym("...") { is_vararg = true; self.next_token()?; break; }
            match self.lx.cur.clone() {
                Tok::Name(n) => { params.push(n); self.next_token()?; }
                _ => return Err(LexError(format!("expected parameter at line {}", self.lx.line))),
            }
            if !self.lx.accept_sym(",")? { break; }
        }
        self.lx.expect_sym(")")?;
        let child_proto = self.st.new_proto();
        let mut fb = FuncBuilderState {
            proto: child_proto, locals: Vec::new(), upvals: Vec::new(),
            n_locals: 0, scope_depth: 0, is_vararg,
            param_count: params.len() - 1, freereg: 0,
        };
        for p in &params {
            let r = fb.freereg; fb.freereg += 1;
            fb.locals.push((p.clone(), r));
        }
        unsafe {
            (*child_proto).param_count = params.len();
            (*child_proto).is_vararg = is_vararg;
            (*child_proto).max_stack = params.len().max(1);
        }
        self.funcs.push(fb);
        let res = self.block();
        if res.is_ok() {
            if let Err(e) = self.expect_name("end") {
                self.funcs.pop();
                return Err(e);
            }
        }
        let done = self.funcs.pop().unwrap();
        if let Err(e) = res { return Err(e); }
        unsafe {
            (*child_proto).lastlinedefined = self.lx.line;
            for (n, from_local, idx) in &done.upvals {
                (*child_proto).upvals_info.push(UpValInfo { name: n.clone(), from_local: *from_local, index: *idx });
            }
        }
        unsafe {
            (*child_proto).code.push(encode(Op::LoadNil, 0, 0, 0));
            (*child_proto).code.push(encode(Op::Return, 0, 1, 0));
        }
        let idx = unsafe {
            let p = self.proto();
            (*p).protos.push(child_proto);
            (*p).protos.len() - 1
        };
        let r = self.alloc_reg();
        self.emit_abc(Op::Closure, r, idx & 0x1ff, (idx >> 9) & 0x1ff);
        for (_n, from_local, idx) in &done.upvals {
            let (b, c) = if *from_local { (1usize, *idx) } else { (0usize, *idx) };
            self.emit_abc(if *from_local { Op::Move } else { Op::GetUpVal }, 0, b, c);
        }
        Ok(simple_reg(r))
    }

    fn assign_to(&mut self, tgt: ExprRes, val: ExprRes) -> Result<(), LexError> {
        match tgt.kind {
            ValKind::Reg => {
                let vr = self.materialize(val)?;
                if vr != tgt.reg {
                    self.emit_abc(Op::Move, tgt.reg, vr, 0);
                }
            }
            ValKind::UpVal(u) => {
                let vr = self.materialize(val)?;
                self.emit_abc(Op::SetUpVal, vr, u, 0);
            }
            ValKind::Global(_) => {
                let vr = self.materialize(val)?;
                self.emit_abc(Op::SetGlobal, vr, tgt.constidx, 0);
            }
            ValKind::TableIdx(base_reg, key_rk) => {
                if let Some(gp) = tgt.get_pc {
                    let code = unsafe { &(*self.proto()).code };
                    if gp < code.len() && opcode(code[gp]) == Op::GetTableRK {
                        let res_reg = a(code[gp]);
                        self.code_set(gp, encode(Op::Move, res_reg, res_reg, 0));
                    }
                }
                let vr = self.materialize(val)?;
                let vk = self.rk_of(val)?;
                self.emit_abc(Op::SetTableRK, base_reg, key_rk, vk);
                let _ = vr;
            }
            _ => {}
        }
        Ok(())
    }

    fn materialize(&mut self, e: ExprRes) -> Result<usize, LexError> {
        match e.kind {
            ValKind::Reg | ValKind::Const(_) | ValKind::TableIdx(_, _) => {
                Ok(e.reg)
            }
            ValKind::UpVal(u) => {
                let r = self.alloc_reg();
                self.emit_abc(Op::GetUpVal, r, u, 0);
                Ok(r)
            }
            ValKind::Global(_) => {
                let r = self.alloc_reg();
                self.emit_abc(Op::GetGlobal, r, e.constidx, 0);
                Ok(r)
            }
        }
    }

    /// If `e` is a call or vararg expression, patch its result count.
    /// `want = Some(n)` requests n results; `None` requests all results
    /// (multret: Call C=0 / Vararg B=0). Returns the base register where
    /// results are written.
    fn expand_multi(&mut self, e: ExprRes, want: Option<usize>) -> usize {
        if let Some(pc) = e.call_pc {
            let p = self.proto();
            unsafe {
                let cp = (*p).code.as_mut_ptr().add(pc);
                let mut ins = *cp;
                let op = ins & 0x3f;
                if op == Op::Call as u32 {
                    let c = match want { None => 0u32, Some(n) => ((n + 1) & 0x1ff) as u32 };
                    ins = (ins & !(0x1ffu32 << 23)) | (c << 23);
                    *cp = ins;
                } else if op == Op::Vararg as u32 {
                    let bb = match want { None => 0u32, Some(n) => (n & 0x1ff) as u32 };
                    ins = (ins & !(0x1ffu32 << 14)) | (bb << 14);
                    *cp = ins;
                }
            }
        }
        e.reg
    }

    fn materialize_contig(&mut self, vals: Vec<ExprRes>) -> Result<usize, LexError> {
        if vals.is_empty() {
            return Ok(0);
        }
        let n = vals.len();
        let base = self.alloc_reg();
        self.reserve(base + n);
        for (i, v) in vals.iter().enumerate() {
            let r = self.materialize(*v)?;
            if r != base + i {
                self.emit_abc(Op::Move, base + i, r, 0);
            }
        }
        Ok(base)
    }

    fn exprlist(&mut self) -> Result<Vec<ExprRes>, LexError> {
        let mut out: Vec<ExprRes> = Vec::new();
        loop {
            out.push(self.expr(0)?);
            if !self.lx.accept_sym(",")? {
                break;
            }
        }
        Ok(out)
    }

    fn next_token(&mut self) -> Result<(), LexError> {
        self.lx.next_token()
    }
}

// leaked helper to satisfy borrow in ExprRes construction
fn lhs_owned_base(e: ExprRes) -> usize {
    let _ = e;
    0
}
fn leak(s: &str) -> &'static str {
    match s {
        "<" => "<", ">" => ">", "<=" => "<=", ">=" => ">=", "~=" => "~=", "==" => "==",
        "+" => "+", "-" => "-", "*" => "*", "/" => "/", "%" => "%",
        _ => "?",
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum ValKind {
    Reg,
    Const(usize),
    UpVal(usize),
    Global(()),
    TableIdx(usize, usize),
}

#[derive(Clone, Copy, Debug)]
pub struct ExprRes {
    pub reg: usize,
    pub owned_from: Option<usize>,
    pub kind: ValKind,
    pub upidx: usize,
    pub constidx: usize,
    /// PC of the emitted Call instruction when this expression is a call
    /// expression whose result count can be widened to multret (C=0).
    pub call_pc: Option<usize>,
    /// For table-index lvalues: PC of the speculative GetTableRK emitted by
    /// suffix_chain (can be turned into a no-op for assignments).
    pub get_pc: Option<usize>,
    /// PC of the single instruction that produces this expression's value,
    /// when it can be redirected into a destination register (e.g. local
    /// declaration coalescing).
    pub write_pc: Option<usize>,
}

fn simple_reg(r: usize) -> ExprRes {
    ExprRes { reg: r, owned_from: None, kind: ValKind::Reg, upidx: 0, constidx: 0, call_pc: None, get_pc: None, write_pc: None }
}

fn simple_const(idx: usize, r: usize) -> ExprRes {
    ExprRes { reg: r, owned_from: None, kind: ValKind::Const(idx), upidx: 0, constidx: idx, call_pc: None, get_pc: None, write_pc: None }
}

// break sites are stored on Parser (patched by loop handlers)

pub fn compile_chunk(st: &mut State, src: &[u8], _chunkname: &str) -> Result<*mut Proto, LexError> {
    let proto = st.new_proto();
    let mut p = Parser::new(st, src);
    p.funcs.push(FuncBuilderState {
        proto,
        locals: Vec::new(),
        upvals: Vec::new(),
        n_locals: 0,
        scope_depth: 0,
        is_vararg: true,
        param_count: 0,
        freereg: 0,
    });
    p.block()?;
    if !matches!(p.lx.cur, Tok::Eof) {
        return Err(LexError(format!("'<eof>' expected near {:?} at line {}", p.lx.cur, p.lx.line)));
    }
    // implicit return of vars? PUC chunk returns nothing.
    p.emit_abc(Op::LoadNil, 0, 0, 0);
    p.emit_abc(Op::Return, 0, 1, 0);
    unsafe {
        (*proto).max_stack = (*proto).max_stack.max(1);
        (*proto).is_vararg = true;
    }
    Ok(proto)
}
