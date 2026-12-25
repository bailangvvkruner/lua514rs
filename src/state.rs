//! VM state: GC heap, string interning, global registry, and the C-like
//! API surface used by stdlib/main.
//!
//! GC: mark-sweep over a single intrusive list. Roots: registry table,
//! interned strings, main thread stack/frames, current coroutine,
//! closure environments, explicit root stack, error object, hook fn.
//! Sweep frees dead objects and prunes the intern table with a live-string
//! set captured *before* the marked flags are cleared.
//!
//! __gc finalizers: per Lua 5.1.4 semantics, errors during finalization are
//! NOT propagated (they are silently dropped, matching PUC behavior being
//! swallowed at the C boundary — note LuaJIT differs here, and our target is
//! 5.1.4). Finalizers run in a protected call during collection; objects are
//! resurrected for one extra cycle if their finalizer keeps them alive,
//! exactly like PUC (tobefnz → atomic separation).

use crate::object::*;
use crate::value::*;
use std::collections::{HashMap, HashSet};

pub struct State {
    pub gc_objs: Vec<*mut u8>,
    pub gc_free_slots: Vec<u32>,
    pub gc_kinds: Vec<u8>,
    pub gc_count: usize,
    pub gc_next_collect: usize,
    pub gc_enabled: bool,

    pub interned: HashMap<Vec<u8>, *mut LuaString>,

    pub registry: *mut Table,
    pub globals: *mut Table,

    pub main_thread: *mut Thread,
    pub current: *mut Thread,

    pub roots: Vec<Value>,
    pub mt_userdata: Value,
    pub mt_thread: Value,
    pub last_error: Value,

    pub hook_count: i64,
    pub hook_fn: Value,
    pub hook_mask: u32,
    pub hook_countdown: i64,

    pub alloc_counter: u64,

    /// userdatas whose __gc has not run yet, parallel to fin_list
    pub to_be_finalized: Vec<Value>,
    pub finalized_once: HashSet<usize>,

    /// active C closure value (for api upvalue access); reserved[0]
    pub reserved: [Value; 1],
    /// re-entrancy guard for the collector (finalizers allocate)
    pub in_gc: bool,
    pub gc_pending: bool,
    /// finalizer errors dropped here (kept for debug.??; PUC drops them)
    pub gc_error_sink: Value,
    /// Freelist of dead tables kept alive for reuse (array buffers retained
    /// up to a modest cap) so allocation-heavy programs avoid malloc/free churn.
    pub table_pool: Vec<*mut Table>,
    pub userdata_count: usize,
    pub nogc: bool,
}

#[inline(always)]
fn push_ref(work: &mut Vec<Value>, v: Value) {
    // Object tags occupy high-16 slots 0x7ffc..=0x7fff only.
    let hi = v >> 48;
    if hi.wrapping_sub(0x7ffc) <= 3 {
        work.push(v);
    }
}

fn header(kind: GcKind) -> GcHeader {
    GcHeader { aux: 0, slot: 0, kind }
}

#[inline(always)]
fn slot_of_ptr(p: *mut u8) -> usize {
    unsafe { (*(p as *mut GcHeader)).slot as usize }
}

#[inline(always)]
fn is_marked(p: *mut u8, marks: &[u64]) -> bool {
    let slot = slot_of_ptr(p);
    let w = slot >> 6;
    w < marks.len() && (marks[w] & (1u64 << (slot & 63))) != 0
}

#[inline(always)]
fn set_mark(p: *mut u8, marks: &mut [u64]) {
    let slot = slot_of_ptr(p);
    let w = slot >> 6;
    if w < marks.len() { marks[w] |= 1u64 << (slot & 63); }
}

#[inline(always)]
unsafe fn mark_new(p: *mut u8, marks: &mut [u64]) -> bool {
    let slot = (*(p as *mut GcHeader)).slot as usize;
    let w = slot >> 6;
    if w >= marks.len() { return false; }
    let bit = 1u64 << (slot & 63);
    if (marks[w] & bit) != 0 { false } else { marks[w] |= bit; true }
}

impl State {
    pub fn new() -> State {
        let mut st = State {
            gc_objs: Vec::new(),
            gc_free_slots: Vec::new(),
            gc_kinds: Vec::new(),
            gc_count: 0,
            gc_next_collect: 1024,
            gc_enabled: true,
            interned: HashMap::new(),
            registry: std::ptr::null_mut(),
            globals: std::ptr::null_mut(),
            main_thread: std::ptr::null_mut(),
            current: std::ptr::null_mut(),
            roots: Vec::new(),
            mt_userdata: NIL,
            mt_thread: NIL,
            last_error: NIL,
            hook_count: 0,
            hook_fn: NIL,
            hook_mask: 0,
            hook_countdown: 0,
            alloc_counter: 0,
            to_be_finalized: Vec::new(),
            finalized_once: HashSet::new(),
            reserved: [NIL],
            in_gc: false,
            gc_pending: false,
            gc_error_sink: NIL,
            table_pool: Vec::new(),
            userdata_count: 0,
            nogc: std::env::var_os("LUA514RS_NOGC").is_some(),
        };
        let reg = st.new_table_raw();
        st.registry = reg;
        let g = st.new_table_raw();
        st.globals = g;
        let th = st.new_thread_raw();
        st.main_thread = th;
        st.current = th;
        unsafe { (*th).status = ThreadStatus::Running; }
        st
    }

    #[inline(always)]
    fn gc_link(&mut self, obj: *mut u8) {
        let slot = if let Some(s) = self.gc_free_slots.pop() {
            self.gc_objs[s as usize] = obj;
            s
        } else {
            let s = self.gc_objs.len() as u32;
            self.gc_objs.push(obj);
            self.gc_kinds.push(0);
            s
        };
        let h = obj as *mut GcHeader;
        unsafe {
            (*h).slot = slot;
            self.gc_kinds[slot as usize] = (*h).kind as u8;
        }
        self.gc_count += 1;
        self.alloc_counter += 1;
        if !self.nogc && self.gc_enabled && !self.in_gc && self.gc_count > self.gc_next_collect {
            self.gc_pending = true;
        }
    }

    // ---------- allocation ----------
    #[inline(always)]
    pub fn new_table_raw(&mut self) -> *mut Table {
        let p = if let Some(p) = self.table_pool.pop() {
            unsafe {
                let t = &mut *p;
                t.header = header(GcKind::Table);
                t.array_reset_if_large(128);
                t.hash_keys.clear();
                t.hash_vals.clear();
                t.hash_count = 0;
                t.hash_tombstones = 0;
                t.metatable = NIL;
                t.zero_val = NIL;
                t.reset_hash_shape();
                if t.hash_keys.capacity() > 128 { t.hash_keys = Vec::new(); }
                if t.hash_vals.capacity() > 128 { t.hash_vals = Vec::new(); }
            }
            p
        } else {
            let p = Box::into_raw(Box::new(Table::new(header(GcKind::Table))));
            unsafe { (*p).array_init_inline(); }
            p
        };
        self.gc_link(p as *mut u8);
        p
    }

    #[inline(always)]
    pub fn new_table(&mut self) -> Value {
        make_table(self.new_table_raw() as *mut u8)
    }

    pub fn new_string(&mut self, bytes: &[u8]) -> Value {
        if let Some(s) = self.interned.get(bytes) {
            // Verify the entry is still a live object. Strings in the
            // intern table are roots (always marked), so the pointer is valid.
            return make_string(*s as *mut u8);
        }
        let len = bytes.len();
        let total = std::mem::size_of::<LuaString>() + len;
        let layout = std::alloc::Layout::from_size_align(total, 8).unwrap();
        let raw = unsafe { std::alloc::alloc(layout) } as *mut LuaString;
        assert!(!raw.is_null(), "out of memory (string alloc)");
        unsafe {
            std::ptr::write(&mut (*raw).header, header(GcKind::Str));
            (*raw).len = len as u32;
            let mut h: u32 = 5381;
            for &b in bytes {
                h = h.wrapping_mul(33) ^ (b as u32);
            }
            (*raw).hash = h;
            let dst = (*raw).data_ptr() as *mut u8;
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, len);
        }
        self.gc_link(raw as *mut u8);
        self.interned.insert(bytes.to_vec(), raw);
        make_string(raw as *mut u8)
    }

    #[inline]
    pub fn str_bytes(&self, v: Value) -> &[u8] {
        let s = obj_ptr::<LuaString>(v);
        unsafe { (*s).bytes() }
    }

    pub fn new_proto(&mut self) -> *mut Proto {
        let p = Box::into_raw(Box::new(Proto::new(header(GcKind::Proto)))) as *mut Proto;
        self.gc_link(p as *mut u8);
        p
    }

    pub fn new_lua_closure(&mut self, proto: *mut Proto) -> Value {
        self.new_lua_closure_env(proto, NIL)
    }

    pub fn new_lua_closure_env(&mut self, proto: *mut Proto, env: Value) -> Value {
        let n = unsafe { (*proto).upvals_info.len() };
        let mut ups = Vec::with_capacity(n);
        for _ in 0..n {
            ups.push(std::ptr::null_mut());
        }
        let p = Box::into_raw(Box::new(LuaClosure {
            header: header(GcKind::Closure),
            proto,
            upvals: ups,
            env,
        })) as *mut LuaClosure;
        self.gc_link(p as *mut u8);
        make_function(p as *mut u8)
    }

    /// Allocate a Lua closure with an explicit upvalue pointer list.
    pub fn new_lua_closure_ups(&mut self, proto: *mut Proto, ups: Vec<*mut UpVal>, env: Value) -> Value {
        let p = Box::into_raw(Box::new(LuaClosure {
            header: header(GcKind::Closure),
            proto,
            upvals: ups,
            env,
        })) as *mut LuaClosure;
        self.gc_link(p as *mut u8);
        make_function(p as *mut u8)
    }

    pub fn new_c_closure(&mut self, f: CFunction, upvals: Vec<Value>) -> Value {
        let p = Box::into_raw(Box::new(CClosure {
            header: header(GcKind::CClosure),
            f,
            upvals,
            env: NIL,
            special: 0,
            tag: 0,
        })) as *mut CClosure;
        self.gc_link(p as *mut u8);
        make_function(p as *mut u8)
    }

    pub fn new_upval(&mut self, ptr: *mut Value, thread: *mut Thread) -> *mut UpVal {
        let uv = Box::into_raw(Box::new(UpVal {
            header: header(GcKind::UpVal),
            value_ptr: ptr,
            closed_value: NIL,
            next_open: std::ptr::null_mut(),
            thread,
        })) as *mut UpVal;
        self.gc_link(uv as *mut u8);
        uv
    }

    pub fn new_userdata(&mut self, len: usize) -> Value {
        let total = std::mem::size_of::<UserData>() + len;
        let layout = std::alloc::Layout::from_size_align(total, 8).unwrap();
        let raw = unsafe { std::alloc::alloc(layout) } as *mut UserData;
        assert!(!raw.is_null(), "out of memory (userdata alloc)");
        unsafe {
            std::ptr::write(&mut (*raw).header, header(GcKind::UserData));
            (*raw).env = NIL;
            (*raw).len = len;
            std::ptr::write_bytes((*raw).data_mut(), 0, len);
        }
        self.gc_link(raw as *mut u8);
        self.userdata_count += 1;
        make_userdata(raw as *mut u8)
    }

    pub fn new_thread_raw(&mut self) -> *mut Thread {
        let p = Box::into_raw(Box::new(Thread::new(header(GcKind::Thread)))) as *mut Thread;
        self.gc_link(p as *mut u8);
        p
    }

    pub fn new_thread(&mut self) -> Value {
        make_thread(self.new_thread_raw() as *mut u8)
    }

    // ---------- roots ----------
    pub fn push_root(&mut self, v: Value) {
        self.roots.push(v);
    }
    pub fn pop_root(&mut self) {
        self.roots.pop();
    }

    // ---------- GC ----------
    pub fn collect_garbage(&mut self) {
        let tr = std::env::var("LUA514RS_GCTRACE").is_ok();
        if tr {
            let th = self.current;
            unsafe {
                eprintln!("GC BEFORE count={} current={:?} stackptr={:?} len={} s1={:?}", self.gc_count, self.current, (*th).stack.as_ptr(), (*th).stack.len(), *(*th).stack.as_ptr().add(1));
            }
        }
        self.collect_garbage_inner();
        if tr {
            let th = self.current;
            unsafe {
                eprintln!("GC AFTER  count={} current={:?} stackptr={:?} len={} s1={:?}", self.gc_count, self.current, (*th).stack.as_ptr(), (*th).stack.len(), *(*th).stack.as_ptr().add(1));
            }
        }
    }

    fn collect_garbage_inner(&mut self) {
        if self.in_gc {
            return;
        }
        self.in_gc = true;
        self.gc_pending = false;
        let mut marks = vec![0u64; (self.gc_objs.len() + 63) / 64];
        // 1) mark
        let mut work: Vec<Value> = Vec::new();
        let mut uv_roots: Vec<*mut UpVal> = Vec::new();
        work.push(make_table(self.registry as *mut u8));
        work.push(make_table(self.globals as *mut u8));
        work.push(make_thread(self.main_thread as *mut u8));
        work.push(make_thread(self.current as *mut u8));
        work.push(self.mt_userdata);
        work.push(self.mt_thread);
        work.push(self.last_error);
        work.push(self.hook_fn);
        work.push(self.gc_error_sink);
        for &r in &self.roots {
            work.push(r);
        }
        for &v in &self.to_be_finalized {
            work.push(v);
        }
        // open upvalues are reachable via threads (open_head chains), but
        // also copy them explicitly since a stack slot may be mid-realloc.
        while let Some(v) = work.pop() {
            mark_value(v, &mut work, &mut uv_roots, &mut marks);
        }
        let mut uvi = 0usize;
        while uvi < uv_roots.len() {
            let uv = uv_roots[uvi];
            uvi += 1;
            if unsafe { mark_new(uv as *mut u8, &mut marks) } {
                let val = unsafe { *(*uv).value_ptr };
                work.push(val);
                while let Some(v) = work.pop() {
                    mark_value(v, &mut work, &mut uv_roots, &mut marks);
                }
            }
        }
        // 2) separate finalizable userdata (PUC-style): unmarked userdata with
        //    __gc in metatable whose finalizer hasn't run → move to
        //    to_be_finalized and mark them (resurrection for one cycle).
        let mut new_finalize: Vec<Value> = Vec::new();
        if self.userdata_count > 0 {
            let n_objs = self.gc_objs.len();
            let mut ui = 0usize;
            while ui < n_objs {
                let cur = self.gc_objs[ui];
                ui += 1;
                if cur.is_null() { continue; }
                let h = cur as *mut GcHeader;
                if !is_marked(cur, &marks) && unsafe { (*h).kind } == GcKind::UserData {
                    let uv = make_userdata(cur);
                    let ptr = cur as usize;
                    if !self.finalized_once.contains(&ptr) {
                        let mt = unsafe { (*(cur as *mut UserData)).env };
                        if mt != NIL {
                            let gc_fn = self.table_get_raw(mt, "__gc");
                            if gc_fn != NIL && !is_number(gc_fn) && tag_of(gc_fn) == TAG_FUNCTION {
                                // keep alive this cycle
                                set_mark(cur, &mut marks);
                                // trace its env refs
                                let mut w2: Vec<Value> = vec![mt];
                                while let Some(x) = w2.pop() {
                                    mark_value(x, &mut w2, &mut uv_roots, &mut marks);
                                }
                                new_finalize.push(uv);
                            }
                        }
                    }
                }
            }
        }
        // 2b) intern table acts as weak references: drop unmarked strings
        //     before sweep clears mark bits.
        {
            let marks_ref = &marks;
            self.interned.retain(|_, s| is_marked(*s as *mut u8, marks_ref));
        }
        // 3) sweep: walk dense mark bits; live objects are not touched.
        let n_objs = self.gc_objs.len();
        let mut dead_total = 0usize;
        for wi in 0..marks.len() {
            let base = wi * 64;
            if base >= n_objs { break; }
            let valid = (n_objs - base).min(64);
            let mut dead = !marks[wi];
            if valid < 64 { dead &= (1u64 << valid) - 1; }
            dead_total += dead.count_ones() as usize;
        }
        self.table_pool.reserve(dead_total);
        self.gc_free_slots.reserve(dead_total);
        let mut dead_count = 0usize;
        for wi in 0..marks.len() {
            let base = wi * 64;
            if base >= n_objs { break; }
            let valid = (n_objs - base).min(64);
            let mut dead = !marks[wi];
            if valid < 64 { dead &= (1u64 << valid) - 1; }
            while dead != 0 {
                let b = dead.trailing_zeros() as usize;
                dead &= dead - 1;
                let slot = base + b;
                let cur = unsafe { *self.gc_objs.get_unchecked(slot) };
                if cur.is_null() { continue; }
                let kind = self.gc_kinds[slot];
                unsafe { *self.gc_objs.get_unchecked_mut(slot) = std::ptr::null_mut(); }
                if kind == GcKind::Table as u8 {
                    self.table_pool.push(cur as *mut Table);
                } else {
                    self.free_object(cur);
                }
                self.gc_free_slots.push(slot as u32);
                dead_count += 1;
            }
        }
        self.gc_count -= dead_count;
        self.gc_next_collect = (self.gc_count * 8).max(65536);
        // 4) run finalizers (protected; errors swallowed)
        for v in new_finalize {
            let ptr = payload(v) as usize;
            self.finalized_once.insert(ptr);
            self.call_finalizer(v);
        }
        self.in_gc = false;
    }

    fn call_finalizer(&mut self, ud: Value) {
        let mt = unsafe { (*(obj_ptr::<UserData>(ud))).env };
        if mt == NIL {
            return;
        }
        let gc_fn = self.table_get_raw(mt, "__gc");
        if gc_fn == NIL || tag_of(gc_fn) != TAG_FUNCTION {
            return;
        }
        self.to_be_finalized.push(ud);
        let r = crate::vm::protected_call(self, gc_fn, vec![ud]);
        // pop the temporary root
        self.to_be_finalized.pop();
        if r.is_err() {
            let e = self.last_error;
            self.gc_error_sink = e;
            self.last_error = NIL;
        }
    }

    pub fn table_get_raw(&self, tbl: Value, key: &str) -> Value {
        if tag_of(tbl) != TAG_TABLE {
            return NIL;
        }
        let t = obj_ptr::<Table>(tbl);
        // string keys are interned in state — but here we have no &mut;
        // the caller guarantees the key string object exists in the intern
        // table; we look it up by hash through a lookup that needs &self.
        // Our interning key is Vec<u8>; find pointer by scanning is O(n) —
        // acceptable for the rare __gc path. (Hot paths use the Value-key
        // overload below.)
        let _ = t;
        let kb = key.as_bytes();
        if let Some(&s) = self.interned.get(kb) {
            let kv = make_string(s as *mut u8);
            let tab = obj_ptr::<Table>(tbl);
            return unsafe { (*tab).hash_get(kv) }.unwrap_or(NIL);
        }
        NIL
    }

}

#[inline(always)]
fn mark_value(v: Value, work: &mut Vec<Value>, uv_roots: &mut Vec<*mut UpVal>, marks: &mut [u64]) {
    mark_child(v, work, uv_roots, 0, marks);
}

#[inline(always)]
fn mark_child(v: Value, work: &mut Vec<Value>, uv_roots: &mut Vec<*mut UpVal>, depth: u32, marks: &mut [u64]) {
    let hi = v >> 48;
    if hi.wrapping_sub(0x7ffc) <= 3 {
        let p = payload(v) as *mut u8;
        if !p.is_null() {
            unsafe { mark_ptr(p, work, uv_roots, depth, marks); }
        }
    }
}

#[inline]
unsafe fn mark_ptr(p: *mut u8, work: &mut Vec<Value>, uv_roots: &mut Vec<*mut UpVal>, depth: u32, marks: &mut [u64]) {
    let h = p as *mut GcHeader;
    if !mark_new(p, marks) {
        return;
    }
    match (*h).kind {
        GcKind::Table => {
            let tab = &*(p as *mut Table);
            if depth < 32 {
                let nd = depth + 1;
                mark_child(tab.metatable, work, uv_roots, nd, marks);
                mark_child(tab.zero_val, work, uv_roots, nd, marks);
                let arr = tab.array_as_slice();
                if !arr.is_empty() {
                    for &x in arr.iter().rev() {
                        mark_child(x, work, uv_roots, nd, marks);
                    }
                }
                let hk = &tab.hash_keys;
                if !hk.is_empty() {
                    for i in 0..hk.len() {
                        let k = hk[i];
                        if k != EMPTY && k != DELETED {
                            mark_child(k, work, uv_roots, nd, marks);
                            mark_child(tab.hash_vals[i], work, uv_roots, nd, marks);
                        }
                    }
                }
            } else {
                push_ref(work, tab.metatable);
                push_ref(work, tab.zero_val);
                for &x in tab.array_as_slice().iter().rev() {
                    push_ref(work, x);
                }
                for i in 0..tab.hash_keys.len() {
                    let k = tab.hash_keys[i];
                    if k != EMPTY && k != DELETED {
                        push_ref(work, k);
                        push_ref(work, tab.hash_vals[i]);
                    }
                }
            }
        }
            GcKind::Str => {}
            GcKind::Closure => {
                let c = p as *mut LuaClosure;
                unsafe {
                    work.push((*c).env);
                    for &u in (*c).upvals.iter() {
                        uv_roots.push(u);
                        if mark_new(u as *mut u8, marks) {
                            work.push(*(*u).value_ptr);
                        }
                    }
                    if !(*c).proto.is_null() {
                        let proto = (*c).proto;
                        if mark_new(proto as *mut u8, marks) {
                            work.push((*proto).source);
                            work.push((*proto).name_hint);
                            for &k in (*proto).constants.iter() {
                                work.push(k);
                            }
                            for &pp in (*proto).protos.iter() {
                                work.push(make_function(pp as *mut u8));
                            }
                        }
                    }
                }
            }
            GcKind::CClosure => {
                let c = p as *mut CClosure;
                unsafe {
                    work.push((*c).env);
                    for &x in (*c).upvals.iter() {
                        work.push(x);
                    }
                }
            }
            GcKind::Proto => {
                let pr = p as *mut Proto;
                unsafe {
                    work.push((*pr).source);
                    work.push((*pr).name_hint);
                    for &k in (*pr).constants.iter() {
                        work.push(k);
                    }
                    for &pp in (*pr).protos.iter() {
                        work.push(make_function(pp as *mut u8));
                    }
                }
            }
            GcKind::UpVal => {
                let u = p as *mut UpVal;
                unsafe {
                    work.push(*(*u).value_ptr);
                }
            }
            GcKind::UserData => {
                let u = p as *mut UserData;
                unsafe {
                    work.push((*u).env);
                }
            }
            GcKind::Thread => {
                let th = p as *mut Thread;
                unsafe {
                    work.push((*th).err_handler);
                    work.push((*th).thread_err_handler);
                    work.push((*th).env);
                    for &x in (*th).stack.iter() {
                        work.push(x);
                    }
                    // open upvalues chain
                    let mut uv = (*th).open_head;
                    while !uv.is_null() {
                        uv_roots.push(uv);
                        if mark_new(uv as *mut u8, marks) {
                            work.push(*(*uv).value_ptr);
                        }
                        uv = (*uv).next_open;
                    }
                    let _ = uv_roots;
                }
            }
            GcKind::StringTableDummy => {}
    }
}

impl State {
    fn free_object(&mut self, p: *mut u8) {
        let h = p as *mut GcHeader;
        match unsafe { (*h).kind } {
            GcKind::Table => {
                let t = unsafe { &mut *(p as *mut Table) };
                t.array_reset_if_large(128);
                if t.hash_keys.capacity() > 128 { t.hash_keys = Vec::new(); }
                if t.hash_vals.capacity() > 128 { t.hash_vals = Vec::new(); }
                self.table_pool.push(p as *mut Table);
            }
            GcKind::Str => {
                let s = p as *mut LuaString;
                let total = std::mem::size_of::<LuaString>() + unsafe { (*s).len } as usize;
                let layout = std::alloc::Layout::from_size_align(total, 8).unwrap();
                unsafe { std::alloc::dealloc(p as *mut u8, layout); }
            }
            GcKind::Closure => {
                drop(unsafe { Box::from_raw(p as *mut LuaClosure) });
            }
            GcKind::CClosure => {
                drop(unsafe { Box::from_raw(p as *mut CClosure) });
            }
            GcKind::Proto => {
                drop(unsafe { Box::from_raw(p as *mut Proto) });
            }
            GcKind::UpVal => {
                drop(unsafe { Box::from_raw(p as *mut UpVal) });
            }
            GcKind::UserData => {
                let u = p as *mut UserData;
                let total = std::mem::size_of::<UserData>() + unsafe { (*u).len };
                let layout = std::alloc::Layout::from_size_align(total, 8).unwrap();
                unsafe { std::alloc::dealloc(p as *mut u8, layout); }
                self.userdata_count = self.userdata_count.saturating_sub(1);
            }
            GcKind::Thread => {
                drop(unsafe { Box::from_raw(p as *mut Thread) });
            }
            GcKind::StringTableDummy => {}
        }
    }

    // ---------- debug hook plumbing (used by vm) ----------
    pub fn hook_active(&self) -> bool {
        self.hook_mask != 0 && self.hook_fn != NIL
    }
}

impl Default for State {
    fn default() -> State {
        State::new()
    }
}

fn living_contains(set: &HashSet<usize>, v: usize) -> bool {
    set.contains(&v)
}
