//! Scalar representation inside an `Any` slot. A bare `i64` is ambiguous once
//! its static type is erased: a large odd int is bit-identical to a low-bit
//! tagged string pointer. Heap objects are 8-aligned (low 3 bits clear) and
//! strings carry bit 0, which leaves three low-bit patterns free for inline
//! immediates that need no allocation:
//!
//! * `TAG_INT`  (`& 7 == 2`): a 61-bit signed integer in the high bits.
//! * `TAG_BOOL` (`& 7 == 4`): `0` or `1` in the high bits.
//! * `TAG_NULL` (`& 7 == 6`): the sole `null` word, exactly `TAG_NULL`.
//!
//! An int outside the 61-bit range falls back to a heap `OliveBoxed` (`KIND_INT`)
//! and a float always uses one (`KIND_FLOAT`), since neither fits beside a tag.
//! Only these heap forms and ordinary pointers are tracked; an immediate is a
//! plain register value with no lifetime.

use crate::slab::GenSlab;
use crate::{KIND_FLOAT, KIND_INT, KIND_U64, is_active_object, olive_str_from_ptr};
use std::cell::UnsafeCell;

thread_local! {
    static BOXED_SLAB: UnsafeCell<GenSlab> =
        const { UnsafeCell::new(GenSlab::new(std::mem::size_of::<OliveBoxed>())) };
}

fn with_boxed_slab<T>(f: impl FnOnce(&mut GenSlab) -> T) -> T {
    unsafe {
        let active = crate::slab::ACTIVE_SLABS.get();
        if !active.is_null() {
            f(&mut (*active).boxed)
        } else {
            BOXED_SLAB.with(|sl| f(&mut *sl.get()))
        }
    }
}

pub(crate) fn owns_boxed(v: i64) -> bool {
    unsafe {
        let active = crate::slab::ACTIVE_SLABS.get();
        if !active.is_null() {
            if (*active).boxed.owns_addr(v as usize) {
                return true;
            }
            let source = crate::slab::SOURCE_SLABS.get();
            if !source.is_null() && (*source).boxed.owns_addr(v as usize) {
                return true;
            }
            if BOXED_SLAB.with(|sl| (*sl.get()).owns_addr(v as usize)) {
                return true;
            }
            return !crate::slab::active_slab_is_global()
                && crate::slab::global_boxed_owns_addr(v as usize);
        }
        BOXED_SLAB.with(|sl| (*sl.get()).owns_addr(v as usize))
            || crate::slab::global_boxed_owns_addr(v as usize)
    }
}

/// Low-bit tag selecting an inline immediate. Heap pointers use `0`, strings
/// use bit `0`; these three are the remaining even, non-zero patterns.
pub const TAG_INT: i64 = 2;
pub const TAG_BOOL: i64 = 4;
pub const TAG_NULL: i64 = 6;
pub const TAG_MASK: i64 = 7;

/// Inclusive bounds of an inline `TAG_INT` payload (61-bit signed). Anything
/// wider is heap-boxed so no value is silently truncated.
const INT_MIN: i64 = -(1 << 60);
const INT_MAX: i64 = (1 << 60) - 1;

/// A scalar too wide to inline. `bits` is the integer (`KIND_INT`) or the float
/// bit pattern (`KIND_FLOAT`).
#[repr(C)]
pub struct OliveBoxed {
    pub kind: i64,
    pub bits: i64,
}

fn heap_box(kind: i64, bits: i64) -> i64 {
    with_boxed_slab(|sl| {
        let (body, _) = sl.alloc();
        unsafe {
            std::ptr::write(body as *mut OliveBoxed, OliveBoxed { kind, bits });
        }
        body as i64
    })
}

/// Encodes an integer for an `Any` slot: inline when it fits 61 bits, otherwise
/// a heap `KIND_INT` box.
#[unsafe(no_mangle)]
pub extern "C" fn olive_box_int(i: i64) -> i64 {
    if (INT_MIN..=INT_MAX).contains(&i) {
        (i << 3) | TAG_INT
    } else {
        heap_box(KIND_INT, i)
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_box_float(f: f64) -> i64 {
    heap_box(KIND_FLOAT, f.to_bits() as i64)
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_box_u64(value: i64) -> i64 {
    heap_box(KIND_U64, value)
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_box_bool(b: i64) -> i64 {
    (((b != 0) as i64) << 3) | TAG_BOOL
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_box_null() -> i64 {
    TAG_NULL
}

/// Whether an `Any` is `null`.
#[unsafe(no_mangle)]
pub extern "C" fn olive_any_is_null(v: i64) -> i64 {
    (v == TAG_NULL) as i64
}

/// Whether a tag-encoded union's current value is a boxed struct (as
/// opposed to an inline scalar, a boxed str, or the null sentinel). Mirrors
/// `olive_free_any`'s own guards so it is safe to call on any member of the
/// union without first knowing which one is live. Lets a `Struct | T` drop
/// site (`lower_drop_hooks`) tell whether to run the struct's `__drop__`
/// before falling through to the ordinary free.
#[unsafe(no_mangle)]
pub extern "C" fn olive_any_is_struct_box(v: i64) -> i64 {
    if v == 0
        || v & 1 != 0
        || v & TAG_MASK != 0
        || v < 0x1000
        || !crate::slab::ptr_is_slab_body(v)
        || !crate::struct_box::owns_struct_box(v)
    {
        return 0;
    }
    let kind = unsafe { *(v as *const i64) };
    (kind == crate::struct_box::KIND_STRUCT_BOX) as i64
}

/// `float()` of an `Any`: unbox, parse a string, or widen an integer.
#[unsafe(no_mangle)]
pub extern "C" fn olive_unbox_float(v: i64) -> f64 {
    unbox_float_impl(v, false)
}

/// Checked twin used by the `float()` builtin on `Any`/tagged-union
/// arguments: a heap aggregate has no numeric value, so fault like a bad
/// string instead of reading the pointer as bits. The raw twin stays
/// pass-through for white-box handle reads (async generation tests).
#[unsafe(no_mangle)]
pub extern "C" fn olive_unbox_float_checked(v: i64) -> f64 {
    unbox_float_impl(v, true)
}

fn unbox_float_impl(v: i64, checked: bool) -> f64 {
    match v & TAG_MASK {
        TAG_INT | TAG_BOOL => return (v >> 3) as f64,
        TAG_NULL => return 0.0,
        _ => {}
    }
    if let Some(b) = as_boxed(v) {
        return match b.kind {
            KIND_FLOAT => f64::from_bits(b.bits as u64),
            KIND_U64 => (b.bits as u64) as f64,
            _ => b.bits as f64,
        };
    }
    if is_str(v) {
        return olive_str_from_ptr(v).trim().parse::<f64>().unwrap_or(0.0);
    }
    if is_pyobject(v) {
        return crate::python::olive_py_to_float(v as *mut std::os::raw::c_void);
    }
    if checked && is_active_object(v) {
        let msg = crate::olive_str_internal(&format!(
            "float() argument must be a number, got '{}' (for fallible parsing use .to_float())",
            olive_str_from_ptr(crate::olive_typeof_str(v))
        ));
        crate::olive_panic(msg);
        #[allow(unreachable_code)]
        0.0
    } else {
        v as f64
    }
}

/// `int()` of an `Any`: unbox (float truncates), parse a string, or pass an
/// integer through.
#[unsafe(no_mangle)]
pub extern "C" fn olive_unbox_int(v: i64) -> i64 {
    unbox_int_impl(v, false)
}

/// Checked twin used by the `int()` builtin on `Any`/tagged-union
/// arguments: a heap aggregate has no integer value, so fault like a bad
/// string instead of leaking the pointer as a number. The raw twin stays
/// pass-through for white-box handle reads (async generation tests).
#[unsafe(no_mangle)]
pub extern "C" fn olive_unbox_int_checked(v: i64) -> i64 {
    unbox_int_impl(v, true)
}

fn unbox_int_impl(v: i64, checked: bool) -> i64 {
    match v & TAG_MASK {
        TAG_INT | TAG_BOOL => return v >> 3,
        TAG_NULL => return 0,
        _ => {}
    }
    if let Some(b) = as_boxed(v) {
        return match b.kind {
            KIND_FLOAT => f64::from_bits(b.bits as u64) as i64,
            _ => b.bits,
        };
    }
    if is_str(v) {
        return olive_str_from_ptr(v).trim().parse::<i64>().unwrap_or(0);
    }
    if is_pyobject(v) {
        return crate::python::olive_py_to_int(v as *mut std::os::raw::c_void);
    }
    if checked && is_active_object(v) {
        let msg = crate::olive_str_internal(&format!(
            "int() argument must be an integer, got '{}' (for fallible parsing use .to_int())",
            olive_str_from_ptr(crate::olive_typeof_str(v))
        ));
        crate::olive_panic(msg)
    } else {
        v
    }
}

/// Tagged Olive string pointer, not a raw scalar.
fn is_str(v: i64) -> bool {
    crate::string::is_live_str_word(v)
}

/// True when an Any slot holds a Python object handle that must be unwrapped
/// before reading as a number.
fn is_pyobject(v: i64) -> bool {
    crate::is_kind(v, crate::KIND_PYOBJECT)
}

/// Truthiness of an `Any`: by value for an inline scalar or boxed float,
/// non-empty for strings, present otherwise. `null` and `0` are false.
#[unsafe(no_mangle)]
pub extern "C" fn olive_any_truthy(v: i64) -> i64 {
    match v & TAG_MASK {
        TAG_INT | TAG_BOOL => return (v >> 3 != 0) as i64,
        TAG_NULL => return 0,
        _ => {}
    }
    if v == 0 {
        return 0;
    }
    if let Some(b) = as_boxed(v) {
        let t = match b.kind {
            KIND_FLOAT => f64::from_bits(b.bits as u64) != 0.0,
            _ => b.bits != 0,
        };
        return t as i64;
    }
    if is_str(v) {
        return (!olive_str_from_ptr(v).is_empty()) as i64;
    }
    1
}

/// Frees a heap scalar from `heap_box`; inline immediates own nothing.
/// Triple-checked like every other free entry: membership, box ownership,
/// then liveness, all before the kind word is read. The check plus the slot
/// free run under the single arena lock on the global path.
pub fn olive_free_boxed(ptr: i64) {
    if ptr == 0 || ptr & TAG_MASK != 0 {
        return;
    }
    let Some(is_global) = crate::slab::slab_membership(ptr) else {
        return;
    };
    if is_global && !crate::slab::in_escape_arena() {
        crate::slab::with_escape_arena(|| free_boxed_inner(ptr));
    } else {
        free_boxed_inner(ptr);
    }
}

/// Triple-checked body: ownership then liveness, both before the kind word
/// is read. A raw struct slot whose field count collides with a scalar kind
/// is rejected by the owns check before its header is touched.
fn free_boxed_inner(ptr: i64) {
    if !crate::slab::check_owned_live(ptr, owns_boxed) {
        return;
    }
    if !matches!(
        unsafe { *(ptr as *const i64) },
        KIND_FLOAT | KIND_INT | KIND_U64
    ) {
        return;
    }
    free_boxed_local(ptr);
}

fn free_boxed_local(ptr: i64) {
    unsafe {
        crate::slab::free_slot_with_owner(
            ptr as usize,
            |set| &raw mut (*set).boxed,
            || BOXED_SLAB.with(|sl| sl.get()),
        );
    }
}

/// Borrows `v` as a heap-boxed scalar if it is one.
fn as_boxed(v: i64) -> Option<&'static OliveBoxed> {
    if !is_active_object(v) {
        return None;
    }
    let kind = unsafe { *(v as *const i64) };
    if !matches!(kind, KIND_FLOAT | KIND_INT | KIND_U64) || !crate::is_kind(v, kind) {
        return None;
    }
    Some(unsafe { &*(v as *const OliveBoxed) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_int_roundtrip() {
        for i in [0, 1, -1, 42, -42, 1 << 40, -(1 << 40), INT_MAX, INT_MIN] {
            let p = olive_box_int(i);
            assert_eq!(p & TAG_MASK, TAG_INT, "{i} should be inline");
            assert_eq!(olive_unbox_int(p), i);
            assert_eq!(olive_unbox_float(p), i as f64);
            assert_eq!(olive_any_is_null(p), 0);
        }
    }

    #[test]
    fn big_int_falls_back_to_heap() {
        let big = INT_MAX + 1;
        let p = olive_box_int(big);
        assert_eq!(p & TAG_MASK, 0, "out-of-range int should be heap-boxed");
        assert_eq!(olive_unbox_int(p), big);
        olive_free_boxed(p);
    }

    #[test]
    fn large_odd_int_is_never_a_string() {
        // The bug inline tagging exists to kill: a large odd int read as a
        // tagged string pointer. As an immediate it carries `TAG_INT`, so its
        // low bit is clear and the string heuristic can never match it.
        let big = 200_000_001;
        let p = olive_box_int(big);
        assert_eq!(p & 1, 0);
        assert_eq!(olive_unbox_int(p), big);
    }

    #[test]
    fn box_unbox_float_roundtrip() {
        let p = olive_box_float(2.5);
        assert_eq!(olive_unbox_float(p), 2.5);
        olive_free_boxed(p);
    }

    #[test]
    fn box_unbox_bool_roundtrip() {
        let t = olive_box_bool(1);
        let f = olive_box_bool(0);
        assert_eq!(t & TAG_MASK, TAG_BOOL);
        assert_eq!(olive_unbox_int(t), 1);
        assert_eq!(olive_unbox_int(f), 0);
        assert_eq!(olive_any_truthy(t), 1);
        assert_eq!(olive_any_truthy(f), 0);
    }

    #[test]
    fn raw_sixteen_field_struct_is_not_a_struct_box() {
        let raw = crate::struct_obj::olive_struct_alloc(16);
        assert_eq!(olive_any_is_struct_box(raw), 0);
        crate::struct_obj::olive_free_struct(raw);
    }

    #[test]
    fn null_is_distinct_from_int_zero() {
        let n = olive_box_null();
        let z = olive_box_int(0);
        assert_eq!(olive_any_is_null(n), 1);
        assert_eq!(olive_any_is_null(z), 0);
        assert_eq!(olive_any_is_null(0), 0, "bare 0 is the integer zero");
        assert_eq!(olive_any_truthy(n), 0, "null is falsy");
        assert_eq!(olive_any_truthy(z), 0, "zero is falsy");
    }
}
