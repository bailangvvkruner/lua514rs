//! Heap objects: tables, strings, closures, protos, upvalues, userdata,
//! threads. All GC-tracked objects share a `GcHeader` at the start of the
//! allocation so the collector can walk a single intrusive list.
//!
//! Lifetime model: the whole VM runs inside one `State`; objects are
//! allocated with `Box::into_raw` (leaked into the raw-pointer world) and
//! freed by the mark-sweep collector. Rust ownership never crosses the
//! LuaValue boundary — all access is through raw pointers, which is exactly
//! why the interpreter dispatch can be a tight match with no borrow checks
//! in the hot loop.

use crate::value::*;
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};

#[repr(C)]
pub struct GcHeader {
    /// Table: canonical hash-layout fingerprint (shape_id with flags).
    /// Other objects: unused.
    pub aux: u64,
    /// Stable index into State.gc_objs (mark bitmap slot).
    pub slot: u32,
    pub kind: GcKind,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum GcKind {
    Table = 0,
    Str = 1,
    Closure = 2,  // Lua closure
    CClosure = 3, // C closure (Rust fn pointer)
    Proto = 4,
    UpVal = 5,
    UserData = 6,
    Thread = 7,
    StringTableDummy = 8,
}

/// One hash slot sentinel. EMPTY != any valid NaN-boxed value.
pub const EMPTY: Value = u64::MAX;
pub const DELETED: Value = u64::MAX - 1;

#[repr(C)]
pub struct Table {
    pub header: GcHeader,
    /// Two inline array slots (array_ptr points here while array_cap == 2).
    pub inline_arr: [Value; 2],
    /// Dense array part: indices 1..=arr_len at arr_ptr.
    /// Layout is load-bearing: JIT reads ptr@32, len@40, cap@64,
    /// metatable@48, zero_val@56, hash_count@72, hash_keys ptr@88/len@96,
    /// hash_vals ptr@112/len@120, shape@0.
    pub arr_ptr: *mut Value,
    pub arr_len: usize,
    /// metatable (NIL when none)
    pub metatable: Value,
    /// Dense slot for numeric key 0 (0.0 / -0.0); NIL when absent.
    pub zero_val: Value,
    pub arr_cap: usize,
    pub hash_count: u32,
    pub hash_tombstones: u32,
    /// hash part: open addressing, power-of-two length, linear probing.
    pub hash_keys: Vec<Value>,
    pub hash_vals: Vec<Value>,
}

const SHAPE_FLAG: u64 = 1u64 << 63;
const META_FLAG: u64 = 1u64 << 62;
const SHAPE_BITS: u64 = !(SHAPE_FLAG | META_FLAG);

#[inline]
fn shape_mask(h: u64) -> u64 {
    let m = h & SHAPE_BITS;
    if m == 0 { 1 } else { m }
}

#[inline]
fn shape_mix(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    x
}

#[inline]
fn shape_contrib(slot: usize, key: Value) -> u64 {
    shape_mix((slot as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ shape_mix(key)) & SHAPE_BITS
}

#[inline]
fn shape_layout_hash(keys: &[Value]) -> u64 {
    let mut h = 0x243f_6a88_85a3_08d3u64 ^ ((keys.len() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
    for (i, &k) in keys.iter().enumerate() {
        h ^= shape_contrib(i, k);
    }
    shape_mask(shape_mix(h))
}

impl Table {
    pub fn new(mut h: GcHeader) -> Table {
        h.aux = shape_layout_hash(&[]);
        Table {
            header: h,
            inline_arr: [NIL; 2],
            arr_ptr: std::ptr::null_mut(),
            arr_len: 0,
            metatable: NIL,
            zero_val: NIL,
            arr_cap: 0,
            hash_count: 0,
            hash_tombstones: 0,
            hash_keys: Vec::new(),
            hash_vals: Vec::new(),
        }
    }

    #[inline(always)]
    fn inline_array_ptr(&mut self) -> *mut Value {
        &mut self.inline_arr as *mut [Value; 2] as *mut Value
    }

    #[inline(always)]
    pub fn array_init_inline(&mut self) {
        self.arr_ptr = self.inline_array_ptr();
        self.arr_cap = 2;
        self.arr_len = 0;
    }

    #[inline(always)]
    pub fn array_len(&self) -> usize { self.arr_len }
    #[inline(always)]
    pub fn array_is_empty(&self) -> bool { self.arr_len == 0 }
    #[inline(always)]
    pub fn array_capacity(&self) -> usize { self.arr_cap }
    #[inline(always)]
    pub fn array_ptr(&self) -> *const Value { self.arr_ptr }
    #[inline(always)]
    pub fn array_mut_ptr(&mut self) -> *mut Value { self.arr_ptr }
    #[inline(always)]
    pub fn array_as_slice(&self) -> &[Value] {
        if self.arr_len == 0 { &[] } else { unsafe { std::slice::from_raw_parts(self.arr_ptr, self.arr_len) } }
    }
    #[inline(always)]
    pub fn array_as_mut_slice(&mut self) -> &mut [Value] {
        if self.arr_len == 0 { &mut [] } else { unsafe { std::slice::from_raw_parts_mut(self.arr_ptr, self.arr_len) } }
    }
    #[inline(always)]
    pub fn array_clear(&mut self) { self.arr_len = 0; }

    fn array_grow(&mut self, min_cap: usize) {
        let new_cap = if self.arr_cap == 0 { 4 } else { (self.arr_cap * 2).max(min_cap) };
        let new_layout = std::alloc::Layout::array::<Value>(new_cap).unwrap();
        let new_ptr = unsafe { std::alloc::alloc(new_layout) as *mut Value };
        if new_ptr.is_null() { std::alloc::handle_alloc_error(new_layout); }
        if self.arr_len > 0 {
            unsafe { std::ptr::copy_nonoverlapping(self.arr_ptr, new_ptr, self.arr_len); }
        }
        let inline = self.inline_array_ptr();
        if self.arr_ptr != inline && self.arr_cap > 0 {
            let old_layout = std::alloc::Layout::array::<Value>(self.arr_cap).unwrap();
            unsafe { std::alloc::dealloc(self.arr_ptr as *mut u8, old_layout); }
        }
        self.arr_ptr = new_ptr;
        self.arr_cap = new_cap;
    }

    #[inline]
    pub fn array_resize(&mut self, new_len: usize, val: Value) {
        if new_len > self.arr_cap {
            let need = new_len.max((self.arr_cap * 2).max(4));
            self.array_grow(need);
        }
        if new_len > self.arr_len {
            unsafe {
                let mut i = self.arr_len;
                while i < new_len { *self.arr_ptr.add(i) = val; i += 1; }
            }
        }
        self.arr_len = new_len;
    }

    #[inline]
    pub fn array_push(&mut self, val: Value) {
        if self.arr_len == self.arr_cap { self.array_grow(self.arr_len + 1); }
        unsafe { *self.arr_ptr.add(self.arr_len) = val; }
        self.arr_len += 1;
    }

    pub fn array_replace_vec(&mut self, mut v: Vec<Value>) {
        let inline = self.inline_array_ptr();
        if self.arr_ptr != inline && self.arr_cap > 0 {
            let old_layout = std::alloc::Layout::array::<Value>(self.arr_cap).unwrap();
            unsafe { std::alloc::dealloc(self.arr_ptr as *mut u8, old_layout); }
        }
        let cap = v.capacity();
        let len = v.len();
        if cap == 0 {
            self.array_init_inline();
            return;
        }
        self.arr_ptr = v.as_mut_ptr();
        self.arr_cap = cap;
        self.arr_len = len;
        std::mem::forget(v);
    }

    #[inline]
    pub fn array_reset_if_large(&mut self, limit: usize) {
        let inline = self.inline_array_ptr();
        if self.arr_ptr == inline {
            self.arr_len = 0;
            return;
        }
        if self.arr_cap > limit || self.arr_cap == 0 {
            if self.arr_cap > 0 {
                let old_layout = std::alloc::Layout::array::<Value>(self.arr_cap).unwrap();
                unsafe { std::alloc::dealloc(self.arr_ptr as *mut u8, old_layout); }
            }
            self.array_init_inline();
        } else {
            self.arr_len = 0;
        }
    }

    #[inline]
    pub fn set_zero(&mut self, val: Value) {
        if val != NIL && as_number(val).is_none() {
            self.header.aux |= SHAPE_FLAG;
        }
        self.zero_val = val;
    }

    #[inline]
    pub fn reset_hash_shape(&mut self) {
        self.header.aux = shape_layout_hash(&[]);
        if self.metatable != NIL { self.header.aux |= META_FLAG; }
    }

    #[inline]
    fn refresh_shape_flag(&mut self) {
        let flags = self.header.aux & SHAPE_FLAG;
        self.header.aux = (self.header.aux & SHAPE_BITS) | flags;
        if self.header.aux & SHAPE_BITS == 0 { self.header.aux |= 1; }
        if self.metatable != NIL { self.header.aux |= META_FLAG; }
    }

    #[inline]
    pub fn set_metatable(&mut self, mt: Value) {
        self.metatable = mt;
        self.refresh_shape_flag();
    }

    #[inline]
    pub fn hash_len(&self) -> usize {
        self.hash_keys.len()
    }

    #[inline]
    pub fn hash_mask(&self) -> usize {
        self.hash_keys.len() - 1
    }

    #[inline]
    pub fn hash_find(&self, key: Value) -> usize {
        let mask = self.hash_mask() as u64;
        let mut i = (key_hash(key) & mask) as usize;
        loop {
            let k = self.hash_keys[i];
            if k == EMPTY {
                return usize::MAX;
            }
            if k != DELETED && key_eq(k, key) {
                return i;
            }
            i = (i + 1) & self.hash_mask();
        }
    }

    #[inline]
    pub fn hash_get(&self, key: Value) -> Option<Value> {
        if self.hash_keys.is_empty() {
            return None;
        }
        let i = self.hash_find(key);
        if i == usize::MAX {
            None
        } else {
            Some(self.hash_vals[i])
        }
    }

    pub fn hash_set(&mut self, key: Value, val: Value) -> bool {
        if val == NIL {
            self.hash_remove(key);
            return false;
        }
        let val_is_num = as_number(val).is_some();
        if !val_is_num { self.header.aux |= SHAPE_FLAG; }
        if self.hash_keys.is_empty() {
            self.hash_resize(8);
        }
        let mask = self.hash_mask() as u64;
        let mut i = (key_hash(key) & mask) as usize;
        let mut first_tomb = usize::MAX;
        loop {
            let k = self.hash_keys[i];
            if k == EMPTY {
                let slot = if first_tomb != usize::MAX { first_tomb } else { i };
                let old = self.hash_keys[slot];
                self.hash_keys[slot] = key;
                self.hash_vals[slot] = val;
                self.hash_count += 1;
                if first_tomb != usize::MAX {
                    self.hash_tombstones -= 1;
                }
                self.header.aux ^= shape_contrib(slot, old) ^ shape_contrib(slot, key);
                self.refresh_shape_flag();
                return true;
            }
            if k == DELETED {
                if first_tomb == usize::MAX {
                    first_tomb = i;
                }
            } else if key_eq(k, key) {
                self.hash_vals[i] = val;
                if !val_is_num {
                    self.refresh_shape_flag();
                }
                return false;
            }
            i = (i + 1) & self.hash_mask();
        }
    }

    pub fn hash_remove(&mut self, key: Value) -> Option<Value> {
        if self.hash_keys.is_empty() {
            return None;
        }
        let i = self.hash_find(key);
        if i == usize::MAX {
            return None;
        }
        let v = self.hash_vals[i];
        let old = self.hash_keys[i];
        self.hash_keys[i] = DELETED;
        self.hash_vals[i] = NIL;
        self.hash_count -= 1;
        self.hash_tombstones += 1;
        self.header.aux ^= shape_contrib(i, old) ^ shape_contrib(i, DELETED);
        self.refresh_shape_flag();
        Some(v)
    }

    pub fn hash_resize(&mut self, new_len: usize) {
        let new_len = new_len.next_power_of_two().max(8);
        let mut nk = vec![EMPTY; new_len];
        let mut nv = vec![NIL; new_len];
        let mask = new_len - 1;
        for i in 0..self.hash_keys.len() {
            let k = self.hash_keys[i];
            if k == EMPTY || k == DELETED {
                continue;
            }
            let mut j = (key_hash(k) & mask as u64) as usize;
            while nk[j] != EMPTY {
                j = (j + 1) & mask;
            }
            nk[j] = k;
            nv[j] = self.hash_vals[i];
        }
        let nonnum = self.header.aux & SHAPE_FLAG;
        self.header.aux = shape_layout_hash(&nk) | nonnum;
        if self.metatable != NIL { self.header.aux |= META_FLAG; }
        self.hash_keys = nk;
        self.hash_vals = nv;
        self.hash_tombstones = 0;
    }

    #[inline]
    pub fn array_get(&self, i: i64) -> Option<Value> {
        if i >= 1 && (i as usize) <= self.arr_len {
            Some(self.array_as_slice()[(i - 1) as usize])
        } else {
            None
        }
    }

    pub fn array_set(&mut self, i: i64, val: Value) -> bool {
        if i < 1 {
            return false;
        }
        let idx = (i - 1) as usize;
        if idx < self.arr_len {
            self.array_as_mut_slice()[idx] = val;
            return true;
        }
        if idx < self.arr_len * 4 + 64 {
            self.array_resize(idx + 1, NIL);
            self.array_as_mut_slice()[idx] = val;
            return true;
        }
        false
    }

    pub fn check_hash_load(&mut self) {
        let len = self.hash_keys.len();
        if len == 0 {
            return;
        }
        if (self.hash_count as usize + self.hash_tombstones as usize) * 2 > len {
            let need = ((self.hash_count as usize) * 2).next_power_of_two().max(8);
            self.hash_resize(need.max(len));
        }
    }
}

/// Interned string object. Bytes follow the header struct in the same
/// allocation (flexible tail).
#[repr(C)]
pub struct LuaString {
    pub header: GcHeader,
    pub len: u32,
    pub hash: u32,
}

impl LuaString {
    #[inline]
    pub fn bytes(&self) -> &[u8] {
        let p = (self as *const LuaString as usize + std::mem::size_of::<LuaString>()) as *const u8;
        unsafe { std::slice::from_raw_parts(p, self.len as usize) }
    }
    #[inline]
    pub fn as_str_lossy(&self) -> String {
        String::from_utf8_lossy(self.bytes()).into_owned()
    }
    #[inline]
    pub fn data_ptr(&self) -> *const u8 {
        (self as *const LuaString as usize + std::mem::size_of::<LuaString>()) as *const u8
    }
}

#[repr(C)]
pub struct UpVal {
    pub header: GcHeader,
    /// Open: points into a thread stack slot. Closed: points at `closed_value`.
    pub value_ptr: *mut Value,
    pub closed_value: Value,
    /// next open upvalue in the owning thread's open list (newest first)
    pub next_open: *mut UpVal,
    /// owning thread (for stack-grow fixup disambiguation)
    pub thread: *mut Thread,
}

#[repr(C)]
pub struct LuaClosure {
    pub header: GcHeader,
    pub proto: *mut Proto,
    pub upvals: Vec<*mut UpVal>,
    /// function environment (_G by default; NIL means "use _G")
    pub env: Value,
}

pub type CFunction = unsafe extern "C" fn(*mut crate::state::State) -> i32;

/// CClosure.special: 0 = normal. Reserved for VM-intercepted functions
/// (pcall/xpcall are implemented as ordinary C closures in our design,
/// calling back into the VM through the API, so special stays 0 for now).
#[repr(C)]
pub struct CClosure {
    pub header: GcHeader,
    pub f: CFunction,
    pub upvals: Vec<Value>,
    pub env: Value,
    pub special: u32,
    /// identity tag for stdlib functions the VM must recognize structurally
    /// (e.g. coroutine.resume/yield need thread-token logic; they are plain
    /// C closures that call into vm helpers, so this stays 0).
    pub tag: u32,
}

#[derive(Clone, Debug)]
pub struct UpValInfo {
    pub name: String,
    pub from_local: bool,
    pub index: usize,
}

#[repr(C)]
pub struct Proto {
    pub header: GcHeader,
    pub code: Vec<crate::opcode::Instr>,
    pub constants: Vec<Value>,
    /// nested function protos (Closure B indexes into this)
    pub protos: Vec<*mut Proto>,
    pub upvals_info: Vec<UpValInfo>,
    /// per-instruction source lines (parallel to code)
    pub lines: Vec<i32>,
    pub param_count: usize,
    pub is_vararg: bool,
    pub max_stack: usize,
    pub linedefined: i32,
    pub lastlinedefined: i32,
    /// source string value (chunk name), NIL when synthetic
    pub source: Value,
    pub name_hint: Value,
    // JIT bookkeeping (interpreter only touches hot_counter/heat lightly)
    pub hot_counter: u32,
    pub jit_state: JitState,
    pub heat: Vec<u32>,
    /// compiled native function pointer (0 when not yet compiled)
    pub jit_fn: usize,
    pub jit_clean: bool,
    pub has_closure: bool,
    /// fast-entry pointer (specialized internal ABI, skips SysV saves)
    pub jit_fn_fast: usize,
    /// per-proto RW cache block for inline call sites
    pub jit_cache: usize,
    /// specialized pure-numeric leaf ABI pointer (0 if unavailable)
    pub jit_numeric: usize,
    /// unguarded entry of the numeric leaf (args statically known numbers)
    pub jit_numeric_raw: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum JitState {
    Cold = 0,
    Warm = 1,
    Compiling = 2,
    Hot = 3,
    Blacklisted = 4,
}

impl Proto {
    pub fn new(h: GcHeader) -> Proto {
        Proto {
            header: h,
            code: Vec::new(),
            constants: Vec::new(),
            protos: Vec::new(),
            upvals_info: Vec::new(),
            lines: Vec::new(),
            param_count: 0,
            is_vararg: false,
            max_stack: 0,
            linedefined: 0,
            lastlinedefined: 0,
            source: NIL,
            name_hint: NIL,
            hot_counter: 0,
            jit_state: JitState::Cold,
            heat: Vec::new(),
            jit_fn: 0,
            jit_clean: false,
            has_closure: false,
            jit_fn_fast: 0,
            jit_cache: 0,
            jit_numeric: 0,
            jit_numeric_raw: 0,
        }
    }
}

#[repr(C)]
pub struct UserData {
    pub header: GcHeader,
    pub env: Value, // metatable (NIL if none)
    pub len: usize,
    // payload bytes follow
}

impl UserData {
    #[inline]
    pub fn data(&self) -> *mut u8 {
        (self as *const UserData as usize + std::mem::size_of::<UserData>()) as *mut u8
    }
    #[inline]
    pub fn data_mut(&self) -> *mut u8 {
        (self as *const UserData as usize + std::mem::size_of::<UserData>()) as *mut u8
    }
}

/// Coroutine synchronization shared state. Execution is token-serialized:
/// exactly one thread (resumer or coroutine) runs Lua at any moment; the
/// Mutex/Condvar pair provides the happens-before edge at hand-off.
pub struct CoSync {
    pub shared: Mutex<CoShared>,
    pub to_co: Condvar,
    pub to_resumer: Condvar,
}

pub struct CoShared {
    pub state: CoState,
    /// values moving across the boundary (args on resume, results on yield)
    pub transfer: Vec<Value>,
    /// error object when the coroutine died with an error
    pub err: Option<Value>,
    pub func: Value,
    pub started: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CoState {
    Created,
    Running,
    Yielded,
    Dead,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ThreadStatus {
    Suspended,
    Running,
    Normal,
    Dead,
}

/// Debug frame info maintained by the interpreter for debug.getinfo/traceback.
#[repr(C)]
pub struct FrameInfo {
    pub proto: *mut Proto,
    pub closure: Value,
    pub pc_ptr: *mut usize,
    pub func_slot: usize,
    pub base: usize,
    pub is_c: bool,
    pub cfunc_name: Value,
}

#[repr(C)]
pub struct Thread {
    pub header: GcHeader,
    pub stack: Vec<Value>,
    pub status: ThreadStatus,
    pub err_handler: Value,
    pub env: Value,
    pub sync: Arc<CoSync>,
    /// head of open-upvalue list (newest first)
    pub open_head: *mut UpVal,
    pub dbg_frames: Vec<FrameInfo>,
    /// set while this thread is the running coroutine (for yield checks)
    pub is_coroutine: bool,
    /// values the resumer passed to the most recent resume (consumed by yield)
    pub resume_args: Vec<Value>,
    /// error handler for xpcall-style protection at thread level (NIL if none)
    pub thread_err_handler: Value,
}

impl Thread {
    pub fn new(h: GcHeader) -> Thread {
        Thread {
            header: h,
            stack: Vec::with_capacity(256),
            status: ThreadStatus::Suspended,
            err_handler: NIL,
            env: NIL,
            sync: Arc::new(CoSync {
                shared: Mutex::new(CoShared {
                    state: CoState::Created,
                    transfer: Vec::new(),
                    err: None,
                    func: NIL,
                    started: false,
                }),
                to_co: Condvar::new(),
                to_resumer: Condvar::new(),
            }),
            open_head: std::ptr::null_mut(),
            dbg_frames: Vec::new(),
            is_coroutine: false,
            resume_args: Vec::new(),
            thread_err_handler: NIL,
        }
    }
}

pub type StringIntern = HashMap<Vec<u8>, *mut LuaString>;
