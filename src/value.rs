//! NaN-boxed Lua values.
//!
//! Layout of the 64-bit word:
//!   * untagged doubles: the raw IEEE-754 bits (fast path: one mask test)
//!   * tagged values: exponent all-ones + quiet bit set (0x7ff8...), tag in
//!     bits 48..51 (sign bit is the top bit of the tag field):
//!       tag 0  : canonical NaN number
//!       tag 1  : nil
//!       tag 2  : false
//!       tag 3  : true
//!       tag 4  : table      (pointer in bits 0..48, object tag in 48..51)
//!       tag 5  : string
//!       tag 6  : function (Lua closure or C closure, distinguished by object)
//!       tag 7  : userdata
//!       tag 8  : thread (coroutine)
//!       tag 9..15 : reserved (decode as NaN number, for safety when a
//!                   hardware NaN payload lands in the tagged space)
//! Pointers live in the low 48 bits; Linux x86-64 heap/mmap pointers fit.

pub type Value = u64;

pub const NIL: Value = tagged(1, 0);
pub const FALSE: Value = tagged(2, 0);
pub const TRUE: Value = tagged(3, 0);
pub const NAN_NUM: Value = 0x7ff8_0000_0000_0000;

const QNAN_MASK: u64 = 0x7ff8_0000_0000_0000;
const TAG_MASK: u64 = 0x000f_0000_0000_0000;
/// Low 47 bits hold object pointers (Linux x86-64 user addresses are < 2^47).
/// Bit 47 is reserved to distinguish TAG_THREAD from TAG_USERDATA in the
/// 0x7fff high-16 slot.
const PTR_MASK: u64 = 0x0000_7fff_ffff_ffff;

pub const TAG_NAN: u64 = 0;
pub const TAG_NIL: u64 = 1;
pub const TAG_FALSE: u64 = 2;
pub const TAG_TRUE: u64 = 3;
pub const TAG_TABLE: u64 = 4;
pub const TAG_STRING: u64 = 5;
pub const TAG_FUNCTION: u64 = 6;
pub const TAG_USERDATA: u64 = 7;
pub const TAG_THREAD: u64 = 8;

#[inline(always)]
pub const fn tagged(tag: u64, payload: u64) -> Value {
    if tag == TAG_THREAD {
        // 0x7fff plus bit 47 marks thread; userdata uses 0x7fff with bit 47 clear.
        0x7fff_8000_0000_0000 | (payload & PTR_MASK)
    } else {
        QNAN_MASK | (tag << 48) | (payload & PTR_MASK)
    }
}

#[inline(always)]
pub fn is_tagged(v: Value) -> bool {
    // Tags live only in the positive quiet-NaN high-16 slots 0x7ff9..0x7fff.
    // Raw arithmetic NaNs (0x7ff8 positive canonical, 0xfff8 negative
    // indefinite, or any negative NaN) are numbers, so JIT stores need no
    // NaN canonicalization.
    let hi = v >> 48;
    hi >= 0x7ff9 && hi <= 0x7fff
}

#[inline(always)]
pub fn tagged_s(tag: u64, payload: u64) -> Value {
    tagged(tag, payload)
}

#[inline(always)]
pub fn tag_of(v: Value) -> u64 {
    let hi = v >> 48;
    if hi < 0x7ff9 || hi > 0x7fff {
        return 255;
    }
    if hi == 0x7fff && ((v >> 47) & 1) != 0 {
        return TAG_THREAD;
    }
    hi - 0x7ff8
}

#[inline(always)]
pub fn payload(v: Value) -> u64 {
    v & PTR_MASK
}

#[inline(always)]
pub fn make_number(x: f64) -> Value {
    if x.is_nan() {
        return NAN_NUM;
    }
    x.to_bits()
}

#[inline(always)]
pub fn make_int(i: i64) -> Value {
    make_number(i as f64)
}

#[inline(always)]
pub fn as_number(v: Value) -> Option<f64> {
    if !is_tagged(v) {
        Some(f64::from_bits(v))
    } else {
        None
    }
}

#[inline(always)]
pub fn is_number(v: Value) -> bool {
    !is_tagged(v)
}

#[inline(always)]
pub fn is_zero_number(v: Value) -> bool {
    !is_tagged(v) && f64::from_bits(v) == 0.0
}

#[inline(always)]
pub fn as_bool(v: Value) -> bool {
    v != NIL && v != FALSE
}

#[inline(always)]
pub fn make_table(p: *mut u8) -> Value {
    tagged_s(TAG_TABLE, p as u64)
}
#[inline(always)]
pub fn make_string(p: *mut u8) -> Value {
    tagged_s(TAG_STRING, p as u64)
}
#[inline(always)]
pub fn make_function(p: *mut u8) -> Value {
    tagged_s(TAG_FUNCTION, p as u64)
}
#[inline(always)]
pub fn make_userdata(p: *mut u8) -> Value {
    tagged_s(TAG_USERDATA, p as u64)
}
#[inline(always)]
pub fn make_thread(p: *mut u8) -> Value {
    tagged_s(TAG_THREAD, p as u64)
}

#[inline(always)]
pub fn obj_ptr<T>(v: Value) -> *mut T {
    (payload(v) as usize) as *mut T
}

pub fn type_name(v: Value) -> &'static str {
    match tag_of(v) {
        255 | TAG_NAN => "number",
        TAG_NIL => "nil",
        TAG_FALSE | TAG_TRUE => "boolean",
        TAG_TABLE => "table",
        TAG_STRING => "string",
        TAG_FUNCTION => "function",
        TAG_USERDATA => "userdata",
        TAG_THREAD => "thread",
        _ => "number",
    }
}

/// Lua value equality (==). Numbers compare as f64 (NaN != NaN, -0.0 == 0.0).
/// Strings/objects compare by identity. Different primitive types are unequal.
#[inline(always)]
pub fn value_eq(a: Value, b: Value) -> bool {
    if is_number(a) && is_number(b) {
        return as_number(a).unwrap() == as_number(b).unwrap();
    }
    a == b
}

/// Raw equality for table keys: numbers that are integral hash/compare as
/// integers; -0.0 and 0.0 are the same key; NaN keys are illegal (checked by
/// callers) and fall back to bit equality here.
#[inline(always)]
pub fn key_eq(a: Value, b: Value) -> bool {
    if a == b {
        return true;
    }
    if is_number(a) && is_number(b) {
        let (x, y) = (as_number(a).unwrap(), as_number(b).unwrap());
        x == y
    } else {
        false
    }
}

#[inline(always)]
pub fn key_hash(v: Value) -> u64 {
    if is_number(v) {
        let x = as_number(v).unwrap();
        if x == 0.0 {
            return 0x9e3779b97f4a7c15;
        }
        if x.fract() == 0.0 && x.abs() < 9.007_199_254_740_992e15 {
            // integral double: hash the integer value (2^53 exact range)
            let i = x as i64;
            let mut h = i as u64;
            h ^= h >> 33;
            h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
            h ^= h >> 33;
            return h;
        }
        let mut h = x.to_bits();
        h ^= h >> 33;
        h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
        h ^= h >> 33;
        return h;
    }
    // pointers and small tags: mix the whole word
    let mut h = v;
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 33;
    h
}

#[inline]
pub fn is_integer_number(v: Value) -> Option<i64> {
    let x = as_number(v)?;
    if x.fract() == 0.0 && x >= -9.007_199_254_740_992e15 && x <= 9.007_199_254_740_992e15 {
        Some(x as i64)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn basics() {
        assert_eq!(tag_of(make_number(1.5)), 255);
        assert_eq!(as_number(make_number(-0.0)).unwrap(), 0.0);
        assert!(make_number(f64::NAN) == NAN_NUM);
        assert!(value_eq(NAN_NUM, NAN_NUM) == false);
        assert_eq!(type_name(NIL), "nil");
        assert_eq!(type_name(TRUE), "boolean");
        assert_eq!(tag_of(make_table(0x1234 as *mut u8)), TAG_TABLE);
        assert_eq!(tag_of(make_thread(0x1234 as *mut u8)), TAG_THREAD);
        assert_eq!(payload(make_string(0x7f00_0000_1000 as *mut u8)), 0x7f00_0000_1000);
    }
}
