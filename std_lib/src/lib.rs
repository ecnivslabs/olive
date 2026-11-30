#![allow(clippy::not_unsafe_ptr_arg_deref)]
#![allow(clippy::manual_c_str_literals)]
#![allow(clippy::missing_safety_doc)]
#![allow(clippy::missing_transmute_annotations)]
pub mod enum_obj;
pub mod list;
pub mod obj;
pub mod set;
pub mod string;
pub mod struct_obj;
pub mod time;

pub use enum_obj::*;
pub use list::*;
pub use obj::*;
pub use set::*;
pub use string::*;
pub use struct_obj::*;
pub use time::*;

use rustc_hash::{FxHashMap as HashMap, FxHashSet};
extern crate libc;
use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};

pub mod aio;
pub mod aio_sync;
pub mod boxed;
pub mod bytes;
pub mod compress;
pub mod copy_typed;
pub mod crypto;
pub mod datetime;
pub mod debug;
pub mod drop_registry;
pub mod encoding;
pub mod eq_typed;
pub mod format;
pub mod free_typed;
pub mod hash_typed;
mod index_any;
pub mod io;
pub use index_any::*;
pub mod json;
pub mod logging;
pub mod math;
pub mod net;
pub mod os;
pub mod panic;
pub mod process;
pub mod python;
pub mod random;
pub mod regex;
pub mod requests;
pub mod result;
pub mod shadow_stack;
pub mod slab;
pub mod strbuf;
pub mod string_slab;
pub mod struct_box;
pub mod struct_share;
pub mod sys;
pub mod sys_signal;
pub mod unerase;
pub mod uuid;
pub mod websocket;
pub mod yaml;

pub(crate) const KIND_LIST: i64 = 1;
// List whose elements are inline Any-tagged (TAG_INT/BOOL/NULL or heap ptr); list proxy
// uses olive_any_to_py for elements instead of the raw olive_to_py path.
pub(crate) const KIND_ANY_LIST: i64 = 15;
pub(crate) const KIND_OBJ: i64 = 2;
pub(crate) const KIND_ENUM: i64 = 3;
pub(crate) const KIND_SET: i64 = 4;
pub(crate) const KIND_BYTES: i64 = 6;
pub(crate) const KIND_PYOBJECT: i64 = 7;
pub(crate) const KIND_ITER: i64 = 8;
pub(crate) const KIND_FLOAT: i64 = 11;
pub(crate) const KIND_INT: i64 = 14;
pub(crate) const KIND_U64: i64 = 18;

/// Whether `val` points at a live runtime object, including a PyObject
/// handle: every kind, pyobjects included, lives in a `GenSlab` now. Sound
/// for arbitrary words.
pub fn is_active_object(val: i64) -> bool {
    slab::ptr_is_slab_body(val)
}

#[inline]
pub(crate) fn is_kind(val: i64, expected: i64) -> bool {
    if !is_active_object(val) {
        return false;
    }
    if expected == KIND_PYOBJECT {
        return python::python_coerce::is_arena_ptr(val as usize);
    }
    let actual = unsafe { *(val as *const i64) };
    if expected == KIND_LIST | KIND_ANY_LIST {
        return (actual == KIND_LIST || actual == KIND_ANY_LIST) && list::owns_list(val);
    }
    if actual != expected {
        return false;
    }
    match expected {
        KIND_LIST | KIND_ANY_LIST => list::owns_list(val),
        KIND_SET => set::owns_set(val),
        KIND_OBJ => obj::owns_obj(val),
        KIND_ENUM => enum_obj::owns_enum(val),
        KIND_BYTES => bytes::owns_bytes(val),
        KIND_FLOAT | KIND_INT | KIND_U64 => boxed::owns_boxed(val),
        result::KIND_RESULT => result::owns_result(val),
        KIND_PYOBJECT => python::python_coerce::is_arena_ptr(val as usize),
        KIND_ITER => list::owns_iter(val),
        struct_box::KIND_STRUCT_BOX => struct_box::owns_struct_box(val),
        struct_obj::KIND_FATPTR => struct_obj::owns_fatptr(val),
        _ => false,
    }
}

#[repr(C)]
pub struct StableVec {
    pub kind: i64,
    pub ptr: *mut i64,
    pub cap: usize,
    pub len: usize,
}

#[derive(Clone, Copy)]
pub struct OliveStringKey(pub i64);

/// How a dict/set key word is identified. A scalar is hashed and compared by
/// its value; a boxed scalar is never matched by its heap address. A given
/// dict/set's key type is fixed and never mixes a concrete scalar (always
/// raw) with `Any` (always tagged/boxed by `box_into_any` before it gets
/// here), so classifying every non-pointer, non-string word as one uniform
/// raw class is injective within any single container -- no separate inline
/// tag check needed, and (see `classify_key`) an inline `Any` tag bit
/// pattern is bit-identical to a valid raw concrete int of the same value,
/// which a tag check cannot tell apart.
#[derive(Debug)]
enum KeyClass {
    Str(&'static [u8]),
    Number(NumericKey),
    Scalar(i64, i64),
    Raw(i64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum NumericKey {
    Int(i128),
    Float(u64),
    Null,
}

fn numeric_from_float(value: f64) -> NumericKey {
    if value == 0.0 {
        return NumericKey::Int(0);
    }
    if value.is_finite()
        && value.fract() == 0.0
        && value >= i128::MIN as f64
        && value < i128::MAX as f64
    {
        return NumericKey::Int(value as i128);
    }
    NumericKey::Float(value.to_bits())
}

pub(crate) fn numeric_key_from_word(word: i64) -> Option<NumericKey> {
    match word & boxed::TAG_MASK {
        boxed::TAG_INT | boxed::TAG_BOOL => return Some(NumericKey::Int((word >> 3) as i128)),
        boxed::TAG_NULL => return Some(NumericKey::Null),
        _ => {}
    }
    if !is_active_object(word) {
        return None;
    }
    let kind = unsafe { *(word as *const i64) };
    if matches!(kind, KIND_INT | KIND_U64 | KIND_FLOAT) && is_kind(word, kind) {
        let b = unsafe { &*(word as *const boxed::OliveBoxed) };
        return canonical_numeric(kind, b.bits);
    }
    None
}

fn canonical_numeric(kind: i64, bits: i64) -> Option<NumericKey> {
    match kind {
        KIND_INT => Some(NumericKey::Int(bits as i128)),
        KIND_U64 => Some(NumericKey::Int(bits as u64 as i128)),
        KIND_FLOAT => Some(numeric_from_float(f64::from_bits(bits as u64))),
        _ => None,
    }
}

/// The descriptor-less fallback key classifier for string words: a live heap
/// or literal string, or an interned char. Sound for arbitrary words because
/// the heap path requires slab membership plus liveness plus ownership.
/// A forged odd int fails validation and hashes as a scalar.
pub(crate) fn is_tagged_str_key(v: i64) -> bool {
    crate::string::is_live_str_word(v)
}

/// Whether `obj_store` must take an owned copy of a heuristically-string
/// key. Unlike `key_word_is_str`, this never dereferences: a raw odd int
/// above the string-tag floor is bit-identical to a tagged string pointer,
/// and copying it would read the raw bits as string bytes and abort. Only
/// a word that provably points at a live heap string is copied. Literals
/// (heap bit clear) store directly; they live forever, so no copy can
/// dangle. Untagged words store directly as before.
pub(crate) fn store_key_needs_owned_copy(v: i64) -> bool {
    let descriptor = hash_typed::active_key_descriptor();
    if descriptor != 0 {
        let descriptor = crate::string_slab::str_body(descriptor) as *const u8;
        let mut pos = 0usize;
        let mut tag = unsafe { *descriptor };
        if tag == format::D_DICT || tag == format::D_SET {
            pos = 1;
            tag = unsafe { *descriptor.add(pos) };
        }
        loop {
            match tag {
                format::D_BACKREF => {
                    let hi = unsafe { *descriptor.add(pos + 1) } as usize;
                    let lo = unsafe { *descriptor.add(pos + 2) } as usize;
                    pos = (hi << 8) | lo;
                    tag = unsafe { *descriptor.add(pos) };
                }
                format::D_NULLABLE => {
                    pos += 1;
                    tag = unsafe { *descriptor.add(pos) };
                }
                format::D_STR | format::D_ANY => {
                    if v & 1 == 0 || v & crate::string_slab::STR_HEAP == 0 {
                        return false;
                    }
                    return crate::slab::slab_membership(crate::string_slab::str_body(v)).is_some();
                }
                _ => return false,
            }
        }
    }
    if v & 1 == 0 {
        return false;
    }
    if v & crate::string_slab::STR_HEAP == 0 {
        return false;
    }
    crate::slab::slab_membership(crate::string_slab::str_body(v)).is_some()
}

/// Releases one generic owned word: a tagged heap string, or any live heap
/// object through kind dispatch. Raw scalars and immediates are no-ops.
/// Shared by every container teardown and orphan-ownership path so the
/// classification lives in exactly one place.
#[inline]
pub(crate) fn free_any_word(val: i64) {
    if is_tagged_str_key(val) {
        olive_free_str(val);
    } else if is_active_object(val) {
        olive_free_any(val);
    }
}

fn classify_typed_key(v: i64, desc: *const u8, pos: usize) -> Option<KeyClass> {
    let tag = unsafe { *desc.add(pos) };
    match tag {
        format::D_STR => {
            if is_tagged_str_key(v) || crate::string::is_interned_char(v) {
                Some(KeyClass::Str(olive_str_to_bytes(v)))
            } else {
                Some(KeyClass::Raw(v))
            }
        }
        format::D_INT
        | format::D_U64
        | format::D_FLOAT
        | format::D_F32
        | format::D_BOOL
        | format::D_NULL => {
            if is_active_object(v) {
                let kind = unsafe { *(v as *const i64) };
                if matches!(kind, KIND_INT | KIND_U64 | KIND_FLOAT) && is_kind(v, kind) {
                    let b = unsafe { &*(v as *const boxed::OliveBoxed) };
                    if let Some(key) = canonical_numeric(kind, b.bits) {
                        return Some(KeyClass::Number(key));
                    }
                }
            }
            let numeric = if tag == format::D_FLOAT {
                numeric_from_float(f64::from_bits(v as u64))
            } else if tag == format::D_F32 {
                numeric_from_float(f32::from_bits(v as u32) as f64)
            } else if tag == format::D_NULL {
                NumericKey::Null
            } else {
                NumericKey::Int(v as i128)
            };
            Some(KeyClass::Number(numeric))
        }
        format::D_NULLABLE => {
            if v == 0 {
                Some(KeyClass::Number(NumericKey::Null))
            } else {
                classify_typed_key(v, desc, pos + 1)
            }
        }
        format::D_BACKREF => {
            let hi = unsafe { *desc.add(pos + 1) } as usize;
            let lo = unsafe { *desc.add(pos + 2) } as usize;
            classify_typed_key(v, desc, (hi << 8) | lo)
        }
        _ => None,
    }
}

fn classify_key(v: i64) -> KeyClass {
    // A `_typed` dict/set op installs its container's key descriptor (a
    // typed `update` installs the `Dict(K, V)` descriptor, whose second
    // byte is the key's). The descriptor is the authority on the key's
    // class: a raw odd int above the string-tag floor is bit-identical to
    // a tagged string pointer, and the magnitude heuristic below cannot
    // tell the two apart -- it would misread the int as a string and
    // dereference its raw bits. `D_ANY`-keyed containers normalize their
    // words into inline tags and stay on the heuristic, which is exactly
    // why a concrete key type must go through a `_typed` op.
    let desc = hash_typed::active_key_descriptor();
    if desc != 0 {
        let base = crate::string_slab::str_body(desc) as *const u8;
        let first = unsafe { *base };
        let key_pos = if first == format::D_DICT || first == format::D_SET {
            1
        } else {
            0
        };
        if let Some(class) = classify_typed_key(v, base, key_pos) {
            return class;
        }
    }
    match v & boxed::TAG_MASK {
        boxed::TAG_INT | boxed::TAG_BOOL => {
            return KeyClass::Number(NumericKey::Int((v >> 3) as i128));
        }
        boxed::TAG_NULL => return KeyClass::Number(NumericKey::Null),
        _ => {}
    }
    if is_tagged_str_key(v) {
        // Bytes, not `&str`: keys hash and compare exactly as `olive_str_eq`
        // does, without an O(n) revalidation of already-valid UTF-8 and
        // without collapsing a byte-fragment key from `s[i]` to empty.
        return KeyClass::Str(olive_str_to_bytes(v));
    }
    // Untagged interned chars (`s[i]`) hash by their one-character content,
    // matching the heap-string spelling of the same text. This is
    // classification only: ownership still treats them as static (the
    // magnitude heuristic keeps them out of string frees).
    if crate::string::is_interned_char(v) {
        return KeyClass::Str(olive_str_to_bytes(v));
    }
    if is_active_object(v) {
        let kind = unsafe { *(v as *const i64) };
        if matches!(kind, KIND_INT | KIND_U64 | KIND_FLOAT) && crate::is_kind(v, kind) {
            let b = unsafe { &*(v as *const boxed::OliveBoxed) };
            if let Some(key) = canonical_numeric(kind, b.bits) {
                return KeyClass::Number(key);
            }
        }
        if kind == KIND_PYOBJECT && crate::is_kind(v, kind) {
            let object = unsafe { &*(v as *const python::python_coerce::OlivePyObject) };
            return KeyClass::Scalar(KIND_PYOBJECT, object.py_ptr as i64);
        }
        return KeyClass::Raw(v);
    }
    // A bare non-pointer word: a raw scalar (concrete int/bool/`None`, or an
    // `Any`-tagged inline int). Equal words share one hash and compare equal;
    // distinct words stay distinct. Words that look like tagged strings but
    // are not must never reach here untyped (see `coerce_to_hashable`, which
    // boxes int and float keys entering `Any` slots).
    KeyClass::Scalar(KIND_INT, v)
}

fn bytes_key(value: i64) -> Option<&'static [u8]> {
    if !is_kind(value, KIND_BYTES) {
        return None;
    }
    Some(unsafe { &*(value as *const bytes::OliveBytes) }.as_slice())
}

impl PartialEq for OliveStringKey {
    fn eq(&self, other: &Self) -> bool {
        if self.0 == other.0 {
            return true;
        }
        if let (Some(a), Some(b)) = (bytes_key(self.0), bytes_key(other.0)) {
            return a == b;
        }
        match (classify_key(self.0), classify_key(other.0)) {
            (KeyClass::Str(a), KeyClass::Str(b)) => a == b,
            (KeyClass::Number(a), KeyClass::Number(b)) => a == b,
            (KeyClass::Scalar(ka, va), KeyClass::Scalar(kb, vb)) => ka == kb && va == vb,
            // A struct/enum key under an active typed dict/set op compares
            // structurally, the same rule `==` derives. With no static key
            // type (an untyped `Any` container or an `Any`-descriptor set op),
            // boxes, enums, sequences, sets, and dicts carry their own shape,
            // so equal values still match there; any other pair of distinct
            // pointers already failed above. Typed containers skip those
            // checks.
            (KeyClass::Raw(a), KeyClass::Raw(b)) => {
                let desc = crate::hash_typed::active_key_descriptor();
                if crate::hash_typed::is_untyped_desc(desc) {
                    if let Some(eq) = crate::eq_typed::eq_box_keys(a, b) {
                        return eq;
                    }
                    if let Some(eq) = crate::eq_typed::eq_enum_keys(a, b) {
                        return eq;
                    }
                    if let Some(eq) =
                        crate::eq_typed::eq_seq_keys(a, b, &mut rustc_hash::FxHashSet::default())
                    {
                        return eq;
                    }
                    if let Some(eq) =
                        crate::eq_typed::eq_set_keys(a, b, &mut rustc_hash::FxHashSet::default())
                    {
                        return eq;
                    }
                    if let Some(eq) =
                        crate::eq_typed::eq_dict_keys(a, b, &mut rustc_hash::FxHashSet::default())
                    {
                        return eq;
                    }
                    return false;
                }
                crate::eq_typed::eq_key(a, b, desc)
            }
            _ => false,
        }
    }
}
impl Eq for OliveStringKey {}
impl std::hash::Hash for OliveStringKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        if let Some(value) = bytes_key(self.0) {
            value.hash(state);
            return;
        }
        match classify_key(self.0) {
            KeyClass::Str(s) => s.hash(state),
            KeyClass::Number(key) => key.hash(state),
            KeyClass::Scalar(kind, bits) => {
                kind.hash(state);
                bits.hash(state);
            }
            KeyClass::Raw(v) => crate::hash_typed::hash_key(v).hash(state),
        }
    }
}

#[repr(C)]
pub struct OliveObj {
    pub kind: i64,
    pub fields: HashMap<OliveStringKey, i64>,
}

#[repr(C)]
pub struct OliveEnum {
    pub kind: i64,
    pub type_id: i64,
    pub tag: i64,
    pub payload_ptr: *mut i64,
    pub payload_len: usize,
    /// Raw pointer to the enum's `D_ENUM` descriptor bytes (the same string
    /// the compiler threads through typed frees). Lets the untyped `Any`
    /// free walk payload words precisely instead of guessing by kind. A
    /// raw struct payload's header is a field count, not a kind tag, so a
    /// kind dispatch would misread it. Zero when the constructor had no
    /// descriptor (debugger-built values, unit tests): the free then falls
    /// back to releasing storage alone, the pre-descriptor behavior.
    pub desc: i64,
}

#[repr(C)]
pub struct OliveHashSet {
    pub kind: i64,
    pub ptr: *mut i64,
    pub cap: usize,
    pub len: usize,
    pub inner: *mut FxHashSet<OliveStringKey>,
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_alloc(size: i64) -> *mut u8 {
    let layout = std::alloc::Layout::from_size_align(size as usize, 8).unwrap();
    unsafe { std::alloc::alloc(layout) }
}

/// C struct construction needs zeroed storage: padding bytes reach C verbatim
/// when a struct is passed by value, and `olive_alloc`'s chunk memory is
/// deliberately uninitialized.
#[unsafe(no_mangle)]
pub extern "C" fn olive_calloc(size: i64) -> *mut u8 {
    let layout = std::alloc::Layout::from_size_align(size as usize, 8).unwrap();
    unsafe { std::alloc::alloc_zeroed(layout) }
}

/// Address of the thread-local `errno`, or null on platforms without one.
fn errno_location() -> *mut i32 {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    unsafe {
        libc::__errno_location()
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    unsafe {
        libc::__error()
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "openbsd",
        target_os = "netbsd"
    )))]
    std::ptr::null_mut()
}

thread_local! {
    /// `errno` captured the instant the most recent FFI call returned. Reading
    /// `errno` directly is unsafe in Olive because the runtime may allocate
    /// (boxing a result, building a string) between the FFI call and the user's
    /// `ffi_errno()` read, and `malloc` clobbers `errno`. The compiler emits a
    /// snapshot immediately after every FFI call so the value is preserved.
    static FFI_ERRNO_SNAPSHOT: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
}

/// Captures `errno` into the snapshot. Emitted by codegen right after a foreign
/// call, before any runtime allocation can overwrite `errno`.
#[unsafe(no_mangle)]
pub extern "C" fn olive_ffi_snapshot_errno() {
    let loc = errno_location();
    if !loc.is_null() {
        let v = unsafe { *loc };
        FFI_ERRNO_SNAPSHOT.with(|c| c.set(v));
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_ffi_errno() -> i64 {
    FFI_ERRNO_SNAPSHOT.with(|c| c.get()) as i64
}

/// Resets both the live `errno` and the snapshot to 0 so the value read after a
/// failing FFI call is known to belong to that call and not a stale value.
#[unsafe(no_mangle)]
pub extern "C" fn olive_ffi_clear_errno() {
    let loc = errno_location();
    if !loc.is_null() {
        unsafe { *loc = 0 };
    }
    FFI_ERRNO_SNAPSHOT.with(|c| c.set(0));
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_ffi_errmsg(fn_name: i64, errno: i64) -> i64 {
    let name = crate::olive_str_from_ptr(fn_name);
    let msg = if errno == 0 {
        format!("{name}: call failed")
    } else {
        let desc = std::io::Error::from_raw_os_error(errno as i32).to_string();
        format!("{name}: {desc}")
    };
    crate::olive_str_internal(&msg)
}

/// Validates an Olive `str` about to cross a fixed C boundary as `char*`.
/// Returns the body address. A null word passes through as null (optional
/// string). A string with an interior NUL faults instead of truncating at
/// the C side, which would silently pass a prefix of the real argument.
#[unsafe(no_mangle)]
pub extern "C" fn olive_ffi_str_arg(tagged: i64) -> i64 {
    if tagged == 0 {
        return 0;
    }
    let bytes = crate::olive_str_to_bytes(tagged);
    if bytes.contains(&0) {
        crate::panic::abort(
            "FFI str argument contains an embedded NUL byte, which C would truncate",
            None,
        );
    }
    crate::string_slab::str_body(tagged)
}

/// Wraps a C `char*` return as an owned Olive `str`. A null return becomes
/// `0` instead of a tagged null body, which would fault on the first read.
#[unsafe(no_mangle)]
pub extern "C" fn olive_ffi_str_ret(ptr: i64) -> i64 {
    if ptr == 0 {
        return 0;
    }
    unsafe {
        let bytes = std::ffi::CStr::from_ptr(ptr as *const std::os::raw::c_char).to_bytes();
        crate::string_slab::str_alloc(bytes)
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_free_c_struct(ptr: *mut u8, size: i64) {
    if !ptr.is_null() {
        let layout = std::alloc::Layout::from_size_align(size as usize, 8).unwrap();
        unsafe { std::alloc::dealloc(ptr, layout) }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_vararg_call(
    fn_ptr: i64,
    n_fixed: i64,
    n_total: i64,
    arg_types: *const i64,
    arg_vals: *const i64,
) -> i64 {
    olive_vararg_call_ex(fn_ptr, n_fixed, n_total, arg_types, arg_vals, 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_vararg_call_ex(
    fn_ptr: i64,
    n_fixed: i64,
    n_total: i64,
    arg_types: *const i64,
    arg_vals: *const i64,
    ret_type: i64,
) -> i64 {
    use libffi::middle::{Cif, CodePtr, Type, arg, ret};
    assert!(
        fn_ptr != 0,
        "FFI vararg call through a null function pointer"
    );
    assert!(
        n_total >= 0,
        "FFI vararg call with negative arity {n_total}"
    );
    let n = n_total as usize;
    assert!(
        n == 0 || !arg_types.is_null(),
        "FFI vararg call with a null type vector"
    );
    assert!(
        n == 0 || !arg_vals.is_null(),
        "FFI vararg call with a null argument vector"
    );

    let type_code = |code: i64| -> Type {
        match code {
            1 => Type::f64(),
            2 => Type::f32(),
            3 => Type::i32(),
            4 => Type::i16(),
            5 => Type::i8(),
            6 => Type::pointer(),
            7 => Type::void(),
            _ => Type::i64(),
        }
    };
    let types: Vec<Type> = (0..n)
        .map(|i| type_code(unsafe { *arg_types.add(i) }))
        .collect();
    let result_type = type_code(ret_type);
    let nf = (n_fixed as usize).max(1).min(n);
    let cache_key: u64 = {
        let mut key = (fn_ptr as u64).wrapping_mul(0x9e3779b97f4a7c15)
            ^ (nf as u64)
            ^ (n as u64).rotate_left(17);
        for i in 0..n {
            key ^= unsafe { *arg_types.add(i) as u64 }.wrapping_mul(0x100000001b3);
            key = key.rotate_left(7);
        }
        key ^ (ret_type as u64).wrapping_mul(0x517cc1b727220a95)
    };
    thread_local! {
        static VARARG_EX_CACHE: std::cell::RefCell<HashMap<u64, *mut Cif>> =
            std::cell::RefCell::new(HashMap::default());
    }
    let cif_ptr = VARARG_EX_CACHE.with(|cell| {
        if let Some(&ptr) = cell.borrow().get(&cache_key) {
            return ptr;
        }
        let cif = Cif::new_variadic(types, nf, result_type);
        let ptr = Box::into_raw(Box::new(cif));
        cell.borrow_mut().insert(cache_key, ptr);
        ptr
    });

    let mut ints = vec![0i64; n];
    let mut int32s = vec![0i32; n];
    let mut int16s = vec![0i16; n];
    let mut int8s = vec![0i8; n];
    let mut floats = vec![0.0f64; n];
    let mut float_bits = vec![0u32; n];
    let mut pointers = vec![std::ptr::null_mut::<c_void>(); n];
    for i in 0..n {
        let code = unsafe { *arg_types.add(i) };
        let value = unsafe { *arg_vals.add(i) };
        match code {
            1 => floats[i] = f64::from_bits(value as u64),
            2 => float_bits[i] = value as u32,
            3 => int32s[i] = value as i32,
            4 => int16s[i] = value as i16,
            5 => int8s[i] = value as i8,
            6 => pointers[i] = value as usize as *mut c_void,
            _ => ints[i] = value,
        }
    }
    let args: Vec<_> = (0..n)
        .map(|i| {
            let code = unsafe { *arg_types.add(i) };
            match code {
                1 => arg(&floats[i]),
                2 => arg(&float_bits[i]),
                3 => arg(&int32s[i]),
                4 => arg(&int16s[i]),
                5 => arg(&int8s[i]),
                6 => arg(&pointers[i]),
                _ => arg(&ints[i]),
            }
        })
        .collect();
    let cp = CodePtr(fn_ptr as *mut _);
    unsafe {
        match ret_type {
            1 => {
                let mut out = 0.0f64;
                (*cif_ptr).call_return_into(cp, &args, ret(&mut out));
                out.to_bits() as i64
            }
            2 => {
                let mut out = 0.0f32;
                (*cif_ptr).call_return_into(cp, &args, ret(&mut out));
                out.to_bits() as i64
            }
            3 => {
                let mut out = 0i32;
                (*cif_ptr).call_return_into(cp, &args, ret(&mut out));
                out as i64
            }
            4 => {
                let mut out = 0i16;
                (*cif_ptr).call_return_into(cp, &args, ret(&mut out));
                out as i64
            }
            5 => {
                let mut out = 0i8;
                (*cif_ptr).call_return_into(cp, &args, ret(&mut out));
                out as i64
            }
            6 => {
                let mut out = std::ptr::null_mut::<c_void>();
                (*cif_ptr).call_return_into(cp, &args, ret(&mut out));
                out as i64
            }
            7 => {
                (*cif_ptr).call_return_into(cp, &args, libffi::middle::Ret::void());
                0
            }
            _ => {
                let mut out = 0i64;
                (*cif_ptr).call_return_into(cp, &args, ret(&mut out));
                out
            }
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_print_bool(val: i64) -> i64 {
    if val == 0 {
        println!("False");
    } else {
        println!("True");
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_print(val: i64) -> i64 {
    println!("{}", val);
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_print_u64(val: i64) -> i64 {
    println!("{}", val as u64);
    0
}

/// Formats a float the way Python's `repr` does: a finite value with no
/// fractional or exponent part still shows a trailing `.0` so it reads as a
/// float, not an int.
pub(crate) fn fmt_float(val: f64) -> String {
    if val.is_nan() {
        return "nan".to_string();
    }
    if val.is_infinite() {
        return if val < 0.0 { "-inf" } else { "inf" }.to_string();
    }
    let s = format!("{val}");
    if s.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
        format!("{s}.0")
    } else {
        s
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_print_float(val: f64) -> i64 {
    println!("{}", fmt_float(val));
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_print_str(val: i64) -> i64 {
    if val == 0 {
        println!("None");
    } else {
        println!("{}", olive_str_from_ptr(val));
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_print_py(val: i64) -> i64 {
    if val == 0 {
        println!("None");
        return 0;
    }
    let str_ptr = python::olive_py_to_str(val as python::PyObject);
    if str_ptr != 0 {
        println!("{}", olive_str_from_ptr(str_ptr));
        olive_free_str(str_ptr);
    } else {
        println!("<PyObject>");
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_print_list(ptr: i64) -> i64 {
    println!("{}", format_list(ptr));
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_print_list_float(ptr: i64) -> i64 {
    if ptr == 0 {
        println!("[]");
        return 0;
    }
    let v = unsafe { &*(ptr as *const StableVec) };
    let parts: Vec<String> = (0..v.len)
        .map(|i| {
            let bits = unsafe { *v.ptr.add(i) };
            fmt_float(f64::from_bits(bits as u64))
        })
        .collect();
    println!("[{}]", parts.join(", "));
    0
}

fn format_list(ptr: i64) -> String {
    if ptr == 0 {
        return "[]".to_string();
    }
    let v = unsafe { &*(ptr as *const StableVec) };
    let mut parts = Vec::with_capacity(v.len);
    for i in 0..v.len {
        let elem = unsafe { *v.ptr.add(i) };
        parts.push(format_list_elem(elem));
    }
    format!("[{}]", parts.join(", "))
}

fn looks_like_float(val: i64) -> bool {
    let f = f64::from_bits(val as u64);
    if f.is_nan() || f.is_infinite() || f.is_subnormal() {
        return false;
    }
    let abs_f = f.abs();
    abs_f > 1e-100 && abs_f < 1e100
}

pub(crate) fn format_list_elem(val: i64) -> String {
    match val & boxed::TAG_MASK {
        boxed::TAG_INT => return format!("{}", val >> 3),
        boxed::TAG_BOOL => return if val >> 3 != 0 { "True" } else { "False" }.to_string(),
        boxed::TAG_NULL => return "None".to_string(),
        _ => {}
    }
    if crate::string::is_live_str_word(val) {
        return format!("\"{}\"", olive_str_from_ptr(val));
    }
    if is_active_object(val) {
        let kind = unsafe { *(val as *const i64) };
        match kind {
            KIND_FLOAT if crate::is_kind(val, kind) => {
                let b = unsafe { &*(val as *const boxed::OliveBoxed) };
                return fmt_float(f64::from_bits(b.bits as u64));
            }
            KIND_INT if crate::is_kind(val, kind) => {
                let b = unsafe { &*(val as *const boxed::OliveBoxed) };
                return format!("{}", b.bits);
            }
            KIND_U64 if crate::is_kind(val, kind) => {
                let b = unsafe { &*(val as *const boxed::OliveBoxed) };
                return format!("{}", b.bits as u64);
            }
            KIND_LIST | KIND_ANY_LIST
                if crate::is_kind(val, crate::KIND_LIST | crate::KIND_ANY_LIST) =>
            {
                return format_list(val);
            }
            KIND_SET if crate::is_kind(val, kind) => {
                let s = unsafe { &*(val as *const OliveHashSet) };
                let mut parts = Vec::with_capacity(s.len);
                for i in 0..s.len {
                    let elem = unsafe { *s.ptr.add(i) };
                    parts.push(format_list_elem(elem));
                }
                return format!("{{{}}}", parts.join(", "));
            }
            KIND_OBJ if crate::is_kind(val, kind) => {
                let m = unsafe { &*(val as *const OliveObj) };
                let mut parts = Vec::with_capacity(m.fields.len());
                for (k, &v) in &m.fields {
                    let k_str = if is_tagged_str_key(k.0) || crate::string::is_interned_char(k.0) {
                        format!("'{}'", olive_str_as_str(k.0).unwrap_or(""))
                    } else {
                        format_list_elem(k.0)
                    };
                    parts.push(format!("{}: {}", k_str, format_list_elem(v)));
                }
                return format!("{{{}}}", parts.join(", "));
            }
            KIND_PYOBJECT if crate::is_kind(val, kind) => {
                let str_ptr = python::olive_py_to_str(val as python::PyObject);
                if str_ptr != 0 {
                    let s = olive_str_from_ptr(str_ptr);
                    olive_free_str(str_ptr);
                    return s;
                }
                return "<PyObject>".to_string();
            }
            KIND_BYTES if crate::is_kind(val, kind) => return bytes::format_bytes(val),
            KIND_ENUM if crate::is_kind(val, kind) => {
                let e = unsafe { &*(val as *const OliveEnum) };
                if e.desc != 0 && unsafe { *(e.desc as *const u8) } == crate::format::D_ENUM {
                    return format::format_desc(val, e.desc);
                }
                let mut parts = Vec::with_capacity(e.payload_len);
                for i in 0..e.payload_len {
                    let pval = unsafe { *e.payload_ptr.add(i) };
                    parts.push(format_list_elem(pval));
                }
                return format!("Enum(tag={}, payload=[{}])", e.tag, parts.join(", "));
            }
            crate::result::KIND_RESULT if crate::is_kind(val, kind) => {
                let res = unsafe { &*(val as *const crate::result::OliveResult) };
                if res.tag == 1 {
                    return format!("Ok({})", format_list_elem(res.payload));
                } else {
                    return format!("Err({})", format_list_elem(res.payload));
                }
            }
            struct_box::KIND_STRUCT_BOX if crate::is_kind(val, kind) => {
                let b = unsafe { &*(val as *const struct_box::OliveStructBox) };
                return format::format_desc(b.ptr, b.desc);
            }
            _ => {}
        }
    }
    if looks_like_float(val) {
        fmt_float(f64::from_bits(val as u64))
    } else {
        format!("{}", val)
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_print_any(val: i64) -> i64 {
    println!("{}", format_list_elem(val));
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_write_any(val: i64) -> i64 {
    print!("{}", format_list_elem(val));
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_write_char(c: i64) -> i64 {
    print!("{}", char::from_u32(c as u32).unwrap_or('?'));
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_write_nl() -> i64 {
    println!();
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_write_int(val: i64) -> i64 {
    print!("{}", val);
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_write_u64(val: i64) -> i64 {
    print!("{}", val as u64);
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_write_bool(val: i64) -> i64 {
    if val == 0 {
        print!("False");
    } else {
        print!("True");
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_write_float(val: f64) -> i64 {
    print!("{}", fmt_float(val));
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_write_str(val: i64) -> i64 {
    if val == 0 {
        print!("None");
    } else {
        print!("{}", olive_str_from_ptr(val));
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_print_obj(ptr: i64) -> i64 {
    if ptr == 0 {
        println!("{{}}");
        return 0;
    }
    let kind = unsafe { *(ptr as *const i64) };
    if kind == crate::result::KIND_RESULT {
        let res = unsafe { &*(ptr as *const crate::result::OliveResult) };
        if res.tag == 1 {
            println!("Ok({})", format_list_elem(res.payload));
        } else {
            println!("Err({})", format_list_elem(res.payload));
        }
        return 0;
    }
    let m = unsafe { &*(ptr as *const OliveObj) };
    print!("{{");
    for (i, (k, &v)) in m.fields.iter().enumerate() {
        if i > 0 {
            print!(", ");
        }
        let k_str = olive_str_as_str(k.0).unwrap_or("");
        print!("'{}': {}", k_str, format_list_elem(v));
    }
    println!("}}");
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_str(val: i64) -> i64 {
    olive_str_internal(&val.to_string())
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_str_u64(val: i64) -> i64 {
    olive_str_internal(&(val as u64).to_string())
}

/// `str()` of an `Any`: renders the value's content (boxed float/bool, string,
/// container), strings unquoted.
#[unsafe(no_mangle)]
pub extern "C" fn olive_none_to_str(_val: i64) -> i64 {
    olive_str_internal("None")
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_bool_to_str(val: i64) -> i64 {
    olive_str_internal(if val != 0 { "True" } else { "False" })
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_any_to_str(val: i64) -> i64 {
    match val & boxed::TAG_MASK {
        boxed::TAG_INT => return olive_str_internal(&format!("{}", val >> 3)),
        boxed::TAG_BOOL => {
            return olive_str_internal(if val >> 3 != 0 { "True" } else { "False" });
        }
        boxed::TAG_NULL => return olive_str_internal("None"),
        _ => {}
    }
    if crate::string::is_live_str_word(val) {
        return olive_str_internal(&olive_str_from_ptr(val));
    }
    if is_active_object(val) {
        let kind = unsafe { *(val as *const i64) };
        match kind {
            KIND_FLOAT if crate::is_kind(val, kind) => {
                let b = unsafe { &*(val as *const boxed::OliveBoxed) };
                return olive_str_internal(&fmt_float(f64::from_bits(b.bits as u64)));
            }
            KIND_INT if crate::is_kind(val, kind) => {
                let b = unsafe { &*(val as *const boxed::OliveBoxed) };
                return olive_str_internal(&format!("{}", b.bits));
            }
            KIND_U64 if crate::is_kind(val, kind) => {
                let b = unsafe { &*(val as *const boxed::OliveBoxed) };
                return olive_str_internal(&format!("{}", b.bits as u64));
            }
            KIND_PYOBJECT if crate::is_kind(val, kind) => {
                let p = python::olive_py_to_str(val as python::PyObject);
                return if p != 0 {
                    p
                } else {
                    olive_str_internal("<PyObject>")
                };
            }
            KIND_LIST
            | KIND_ANY_LIST
            | KIND_OBJ
            | KIND_ENUM
            | KIND_SET
            | struct_box::KIND_STRUCT_BOX
                if crate::is_kind(val, kind) =>
            {
                return olive_str_internal(&format_list_elem(val));
            }
            _ => {}
        }
    }
    olive_str_internal(&val.to_string())
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_int(val: i64) -> i64 {
    if crate::string::is_live_str_word(val) {
        return olive_str_to_int(val);
    }
    if is_active_object(val) {
        let kind = unsafe { *(val as *const i64) };
        if kind == KIND_PYOBJECT && crate::is_kind(val, kind) {
            return python::olive_py_to_int(val as python::PyObject);
        }
        // A heap aggregate has no integer value: reading the pointer raw
        // leaks addresses as numbers (and shifts under generics, where the
        // static type cannot name the shape). Fault like a bad string does.
        let msg = olive_str_internal(&format!(
            "int() argument must be an integer, got '{}' (for fallible parsing use .to_int())",
            olive_str_from_ptr(olive_typeof_str(val))
        ));
        olive_panic(msg);
    }
    val
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_float(val: i64) -> f64 {
    if is_active_object(val) {
        // Same rule as `olive_int`: a heap word is not a number. Raw small
        // words (ints, bools, `None`) and tagged strings are not slab
        // objects and keep the legacy path below.
        let msg = olive_str_internal(&format!(
            "float() argument must be a number, got '{}' (for fallible parsing use .to_float())",
            olive_str_from_ptr(olive_typeof_str(val))
        ));
        olive_panic(msg);
        #[allow(unreachable_code)]
        0.0
    } else {
        val as f64
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_bool(val: i64) -> i64 {
    if val != 0 { 1 } else { 0 }
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_bool_from_float(val: f64) -> i64 {
    if val != 0.0 { 1 } else { 0 }
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_float_to_str(val: f64) -> i64 {
    olive_str_internal(&fmt_float(val))
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_float_to_int(val: f64) -> i64 {
    val as i64
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_int_to_float(val: i64) -> f64 {
    val as f64
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_str_to_int(ptr: i64) -> i64 {
    let s = olive_str_from_ptr(ptr);
    s.trim().parse::<i64>().unwrap_or_else(|_| {
        let msg = olive_str_internal(&format!(
            "int() argument must be an integer, got '{}' (for fallible parsing use .to_int())",
            s
        ));
        olive_panic(msg)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_str_to_float(ptr: i64) -> f64 {
    let s = olive_str_from_ptr(ptr);
    s.trim().parse::<f64>().unwrap_or_else(|_| {
        let msg = olive_str_internal(&format!(
            "float() argument must be a number, got '{}' (for fallible parsing use .to_float())",
            s
        ));
        olive_panic(msg);
        #[allow(unreachable_code)]
        0.0
    })
}

/// `str.to_int() -> int | None` (E7.1): same grammar as `int()`
/// (`olive_str_to_int` above), but yields a tagged `int | None` word so a
/// parsed 0 stays distinct from the parse-failure None.
#[unsafe(no_mangle)]
pub extern "C" fn olive_str_to_int_opt(ptr: i64) -> i64 {
    let s = olive_str_from_ptr(ptr);
    match s.trim().parse::<i64>() {
        Ok(v) => boxed::olive_box_int(v),
        Err(_) => boxed::TAG_NULL,
    }
}

/// `str.to_float() -> float | None` (E7.1): same grammar as `float()`
/// (`olive_str_to_float` above), but yields a tagged `float | None` word so
/// a parsed 0.0 stays distinct from the parse-failure None.
#[unsafe(no_mangle)]
pub extern "C" fn olive_str_to_float_opt(ptr: i64) -> i64 {
    let s = olive_str_from_ptr(ptr);
    match s.trim().parse::<f64>() {
        Ok(v) => boxed::olive_box_float(v),
        Err(_) => boxed::TAG_NULL,
    }
}

/// `+` on operands whose static type is `Any`: dispatch on the runtime kind so
/// strings concatenate, floats and ints add, and lists join, rather than blindly
/// adding the two words as integers. Every scalar reaching here is boxed (the
/// compiler boxes a concrete operand before an `Any` op), so a bare low-bit
/// pointer is unambiguously a string. The integer result is reboxed because the
/// expression's static type is `Any`.
#[unsafe(no_mangle)]
pub extern "C" fn olive_any_add(a: i64, b: i64) -> i64 {
    if any_is_str(a) || any_is_str(b) {
        return olive_str_concat(a, b);
    }
    if any_is_float(a) || any_is_float(b) {
        return boxed::olive_box_float(boxed::olive_unbox_float(a) + boxed::olive_unbox_float(b));
    }
    if any_is_list(a) && any_is_list(b) {
        return crate::list::olive_list_concat(a, b);
    }
    // wrapping_add, not `+`: plain `+` panics on overflow in debug builds.
    boxed::olive_box_int(boxed::olive_unbox_int(a).wrapping_add(boxed::olive_unbox_int(b)))
}

/// A call site's kind-history byte, one of:
/// - `0..ANY_SITE_SAMPLE_WINDOW`: still sampling, N calls observed so far, all
///   two plain (non-str/float/list) ints -- keep recording.
/// - `ANY_SITE_SAMPLE_WINDOW`: graduated all-int -- `ANY_SITE_SAMPLE_WINDOW`
///   consecutive calls were all plain ints, stop touching this cell.
/// - `ANY_SITE_MIXED`: at least one call had a non-int operand -- terminal,
///   never specializable.
///
/// Recording unconditionally on every call measured at ~58% overhead on an
/// Any-add-only microbenchmark (3M-iteration loop, release build) -- pure cost
/// for a call this project's whole point is to make cheap. A fixed sample
/// window bounds that cost to a handful of calls per site instead of the
/// entire program lifetime (the same tradeoff inline-cache/feedback-vector
/// designs make: a few observations are enough to trust monomorphic
/// behavior, further verification isn't worth its own cost).
// Swept 4/8/32 on a monomorphic no-retier workload; 8 measured fastest in
// both runs (see benchmark/results/tier_sweep.md) though the effect size
// doesn't cleanly attribute to the recording mechanism itself -- kept as
// the empirically-best of the tested candidates either way.
const ANY_SITE_SAMPLE_WINDOW: u8 = 8;
const ANY_SITE_MIXED: u8 = 254;

fn is_plain_int_any(v: i64) -> bool {
    !any_is_str(v) && !any_is_float(v) && !any_is_list(v)
}

/// Delegates to the underlying dispatcher, plus recording whether both
/// operands were plain ints into `site_history` for specialization.
macro_rules! any_profiled {
    ($name:ident, $inner:ident) => {
        #[unsafe(no_mangle)]
        pub extern "C" fn $name(a: i64, b: i64, site_history: *mut u8) -> i64 {
            if !site_history.is_null() {
                let cur = unsafe { *site_history };
                if cur < ANY_SITE_SAMPLE_WINDOW {
                    let both_int = is_plain_int_any(a) && is_plain_int_any(b);
                    let next = if both_int { cur + 1 } else { ANY_SITE_MIXED };
                    unsafe {
                        *site_history = next;
                    }
                }
            }
            $inner(a, b)
        }
    };
}
any_profiled!(olive_any_add_profiled, olive_any_add);

fn any_is_str(v: i64) -> bool {
    crate::string::is_live_str_word(v)
}

fn any_is_float(v: i64) -> bool {
    is_kind(v, KIND_FLOAT)
}

fn any_is_u64(v: i64) -> bool {
    is_kind(v, KIND_U64)
}

fn any_is_list(v: i64) -> bool {
    is_kind(v, KIND_LIST | KIND_ANY_LIST)
}

/// Arithmetic on `Any` operands: a float on either side promotes to float,
/// otherwise both are integers and the result is reboxed as an `Any` int.
/// Wrapping on the int path -- plain `-`/`*` panic on overflow in debug builds.
macro_rules! any_arith {
    ($name:ident, $op:tt, $wrapping:ident) => {
        #[unsafe(no_mangle)]
        pub extern "C" fn $name(a: i64, b: i64) -> i64 {
            if any_is_float(a) || any_is_float(b) {
                boxed::olive_box_float(boxed::olive_unbox_float(a) $op boxed::olive_unbox_float(b))
            } else {
                boxed::olive_box_int(boxed::olive_unbox_int(a).$wrapping(boxed::olive_unbox_int(b)))
            }
        }
    };
}
any_arith!(olive_any_sub, -, wrapping_sub);
any_arith!(olive_any_mul, *, wrapping_mul);
any_profiled!(olive_any_sub_profiled, olive_any_sub);
any_profiled!(olive_any_mul_profiled, olive_any_mul);

#[unsafe(no_mangle)]
pub extern "C" fn olive_any_div(a: i64, b: i64) -> i64 {
    if any_is_float(a) || any_is_float(b) {
        boxed::olive_box_float(boxed::olive_unbox_float(a) / boxed::olive_unbox_float(b))
    } else {
        let d = boxed::olive_unbox_int(b);
        boxed::olive_box_int(if d == 0 {
            0
        } else {
            // i64::MIN / -1 is a hardware trap (SIGFPE); wrapping_div avoids it.
            boxed::olive_unbox_int(a).wrapping_div(d)
        })
    }
}
any_profiled!(olive_any_div_profiled, olive_any_div);

#[unsafe(no_mangle)]
pub extern "C" fn olive_any_mod(a: i64, b: i64) -> i64 {
    if any_is_float(a) || any_is_float(b) {
        boxed::olive_box_float(boxed::olive_unbox_float(a) % boxed::olive_unbox_float(b))
    } else {
        let d = boxed::olive_unbox_int(b);
        boxed::olive_box_int(if d == 0 {
            0
        } else {
            // Same i64::MIN / -1 trap as olive_any_div.
            boxed::olive_unbox_int(a).wrapping_rem(d)
        })
    }
}
any_profiled!(olive_any_mod_profiled, olive_any_mod);

/// Comparison on `Any` operands: two strings compare lexicographically, a float
/// on either side compares as float, otherwise as integers. The boolean result
/// is a concrete `Bool`, so it stays a bare word.
macro_rules! any_cmp {
    ($name:ident, $op:tt) => {
        #[unsafe(no_mangle)]
        pub extern "C" fn $name(a: i64, b: i64) -> i64 {
            let r = if any_is_str(a) && any_is_str(b) {
                olive_str_from_ptr(a) $op olive_str_from_ptr(b)
            } else if any_is_float(a) || any_is_float(b) {
                boxed::olive_unbox_float(a) $op boxed::olive_unbox_float(b)
            } else if any_is_u64(a) || any_is_u64(b) {
                (boxed::olive_unbox_int(a) as u64) $op (boxed::olive_unbox_int(b) as u64)
            } else {
                boxed::olive_unbox_int(a) $op boxed::olive_unbox_int(b)
            };
            r as i64
        }
    };
}
any_cmp!(olive_any_lt, <);
any_cmp!(olive_any_le, <=);
any_cmp!(olive_any_gt, >);
any_cmp!(olive_any_ge, >=);
any_cmp!(olive_any_eq, ==);
any_cmp!(olive_any_ne, !=);
any_profiled!(olive_any_lt_profiled, olive_any_lt);
any_profiled!(olive_any_le_profiled, olive_any_le);
any_profiled!(olive_any_gt_profiled, olive_any_gt);
any_profiled!(olive_any_ge_profiled, olive_any_ge);
any_profiled!(olive_any_eq_profiled, olive_any_eq);
any_profiled!(olive_any_ne_profiled, olive_any_ne);

/// Heap kind of a word that is not a numeric scalar box, if any. Used to keep
/// strict equality from raw-comparing container or struct words as numbers.
fn any_heap_object_kind(v: i64) -> Option<i64> {
    if v & boxed::TAG_MASK != 0 || !is_active_object(v) {
        return None;
    }
    let k = unsafe { *(v as *const i64) };
    (k != KIND_FLOAT && k != KIND_INT && k != KIND_U64).then_some(k)
}

/// Kind-respecting equality for tag-encoded union words. None only equals
/// None, a string only equals an equal string, structs compare by field
/// content through their descriptor, other heap members by identity, and
/// numerics by value with float promotion. A string never parses as a
/// number here.
#[unsafe(no_mangle)]
pub extern "C" fn olive_any_eq_strict(a: i64, b: i64) -> i64 {
    if a == boxed::TAG_NULL || b == boxed::TAG_NULL {
        return (a == b) as i64;
    }
    let a_str = any_is_str(a);
    let b_str = any_is_str(b);
    if a_str || b_str {
        if a_str && b_str {
            return olive_str_eq(a, b);
        }
        return 0;
    }
    let a_obj = any_heap_object_kind(a);
    let b_obj = any_heap_object_kind(b);
    if a_obj.is_some() || b_obj.is_some() {
        return match (a_obj, b_obj) {
            (Some(ka), Some(kb)) if ka == kb => {
                if ka == struct_box::KIND_STRUCT_BOX {
                    let (ba, bb) = unsafe {
                        (
                            &*(a as *const struct_box::OliveStructBox),
                            &*(b as *const struct_box::OliveStructBox),
                        )
                    };
                    if !format::desc_eq(ba.desc, bb.desc) {
                        return 0;
                    }
                    eq_typed::olive_eq_typed(ba.ptr, bb.ptr, ba.desc)
                } else {
                    (a == b) as i64
                }
            }
            _ => 0,
        };
    }
    if any_is_float(a) || any_is_float(b) {
        return (boxed::olive_unbox_float(a) == boxed::olive_unbox_float(b)) as i64;
    }
    (boxed::olive_unbox_int(a) == boxed::olive_unbox_int(b)) as i64
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_any_ne_strict(a: i64, b: i64) -> i64 {
    (olive_any_eq_strict(a, b) == 0) as i64
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_str_concat(l: i64, r: i64) -> i64 {
    let l_is_heap = string_slab::str_is_heap(l) && string_slab::str_body(l) != 0;
    let l_bytes = string::olive_str_to_bytes_with(l, Some(l_is_heap));
    let r_bytes = olive_str_to_bytes(r);
    string_slab::str_alloc_two(l_bytes, r_bytes)
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_str_concat_move(l: i64, r: i64) -> i64 {
    let l_is_heap = string_slab::str_is_heap(l) && string_slab::str_body(l) != 0;
    let l_bytes = string::olive_str_to_bytes_with(l, Some(l_is_heap));
    let r_bytes = olive_str_to_bytes(r);
    if let Some(res) = string_slab::str_concat_inplace_with(l, l_bytes, r_bytes, Some(l_is_heap)) {
        return res;
    }
    let res = string_slab::str_alloc_two(l_bytes, r_bytes);
    string_slab::str_free(l);
    res
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_str_eq(l: i64, r: i64) -> i64 {
    if l == r {
        return 1;
    }
    if l == 0 || r == 0 {
        return 0;
    }
    let l_bytes = olive_str_to_bytes(l);
    let r_bytes = olive_str_to_bytes(r);
    if l_bytes == r_bytes { 1 } else { 0 }
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_copy(ptr: i64) -> i64 {
    olive_str_internal(&olive_str_from_ptr(ptr))
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_copy_float(val: f64) -> f64 {
    val
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_list_append(list_ptr: i64, val: i64) {
    if list_ptr == 0 {
        // `append` takes ownership; with nowhere to store it the value is
        // released instead of stranded.
        free_any_word(val);
        return;
    }
    unsafe {
        let s = &mut *(list_ptr as *mut StableVec);
        let mut v = Vec::from_raw_parts(s.ptr, s.len, s.cap);
        v.push(val);
        s.ptr = v.as_mut_ptr();
        s.cap = v.capacity();
        s.len = v.len();
        std::mem::forget(v);
    }
}

// Generic Any comparison uses a magnitude-based string check. Restrict its
// fallback to words that cannot be raw odd integers before it can dereference.
#[inline]
fn is_numeric_membership_word(v: i64) -> bool {
    match v & boxed::TAG_MASK {
        boxed::TAG_INT | boxed::TAG_BOOL | boxed::TAG_NULL => return true,
        _ => {}
    }
    if is_active_object(v) {
        let kind = unsafe { *(v as *const i64) };
        return matches!(kind, KIND_INT | KIND_U64 | KIND_FLOAT) && is_kind(v, kind);
    }
    !is_tagged_str_key(v) && !crate::string::is_interned_char(v)
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_in_list(val: i64, list_ptr: i64) -> i64 {
    if list_ptr == 0 {
        return 0;
    }
    let kind = unsafe { *(list_ptr as *const i64) };
    if kind == KIND_SET {
        let s = unsafe { &*(list_ptr as *const OliveHashSet) };
        return if unsafe { (*s.inner).contains(&OliveStringKey(val)) } {
            1
        } else {
            0
        };
    }
    let s = unsafe { &*(list_ptr as *const StableVec) };
    let needle = OliveStringKey(val);
    for i in 0..s.len {
        let element = unsafe { *s.ptr.add(i) };
        let numeric_hit = kind == crate::KIND_ANY_LIST
            && is_numeric_membership_word(element)
            && is_numeric_membership_word(val)
            && crate::olive_any_eq(element, val) != 0;
        if OliveStringKey(element) == needle || numeric_hit {
            return 1;
        }
    }
    0
}
#[unsafe(no_mangle)]
pub extern "C" fn olive_free_str(ptr: i64) {
    string_slab::str_free(ptr);
}

/// Integer exponentiation with the same checked arithmetic as every other
/// integer operator: a negative exponent has no integer result, and any
/// intermediate product that outgrows `i64` faults instead of wrapping
/// (release builds previously wrapped silently while debug builds aborted
/// in the core library, so the two pipelines disagreed).
#[unsafe(no_mangle)]
pub extern "C" fn olive_pow(base: i64, exp: i64, loc: i64) -> i64 {
    if exp < 0 {
        crate::panic::olive_overflow_fail(9, base, exp, loc);
    }
    let mut acc: i64 = 1;
    let mut b = base;
    let mut e = exp as u64;
    while e > 0 {
        if e & 1 == 1 {
            acc = acc
                .checked_mul(b)
                .unwrap_or_else(|| crate::panic::olive_overflow_fail(8, base, exp, loc));
        }
        e >>= 1;
        if e > 0 {
            b = b
                .checked_mul(b)
                .unwrap_or_else(|| crate::panic::olive_overflow_fail(8, base, exp, loc));
        }
    }
    acc
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_pow_float(base: f64, exp: f64) -> f64 {
    base.powf(exp)
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_free_any(ptr: i64) {
    if ptr == 0 {
        return;
    }
    if ptr & 1 != 0 {
        olive_free_str(ptr);
        return;
    }
    // An inline immediate (`TAG_INT`/`TAG_BOOL`/`TAG_NULL`) owns nothing; only
    // 8-aligned heap pointers carry a kind header.
    if ptr & boxed::TAG_MASK != 0 {
        return;
    }
    if ptr < 0x1000 || !slab::ptr_is_slab_body(ptr) {
        return;
    }
    let kind = unsafe { *(ptr as *const i64) };
    match kind {
        KIND_LIST | KIND_ANY_LIST if list::owns_list(ptr) => olive_free_list(ptr),
        KIND_SET if set::owns_set(ptr) => set::olive_free_set(ptr),
        KIND_OBJ if obj::owns_obj(ptr) => olive_free_obj(ptr),
        KIND_ENUM if enum_obj::owns_enum(ptr) => olive_free_enum(ptr),
        KIND_BYTES if bytes::owns_bytes(ptr) => bytes::olive_buf_free(ptr),
        KIND_FLOAT | KIND_INT | KIND_U64 if boxed::owns_boxed(ptr) => boxed::olive_free_boxed(ptr),
        crate::result::KIND_RESULT if result::owns_result(ptr) => {
            crate::result::olive_free_result(ptr)
        }
        KIND_PYOBJECT if python::python_coerce::is_arena_ptr(ptr as usize) => {
            python::olive_py_decref(ptr as *mut std::os::raw::c_void)
        }
        KIND_ITER if list::owns_iter(ptr) => olive_free_iter(ptr),
        struct_box::KIND_STRUCT_BOX if struct_box::owns_struct_box(ptr) => {
            struct_box::free_struct_box(ptr)
        }
        struct_obj::KIND_FATPTR if struct_obj::owns_fatptr(ptr) => {
            struct_obj::olive_free_fatptr(ptr)
        }
        _ => {}
    }
}

/// Drop for a raw-sentinel union with 2+ non-`None` members (`int |
/// SomeStruct`, no `Any` involved): unlike a real `Any`, the scalar member's
/// bits are never tagged, so `olive_free_any`'s inline-tag heuristic can
/// mistake a plain value for a pointer (e.g. `255 * 65536` is 8-aligned and
/// above the guard threshold) and dereference garbage. Gate on the
/// allocator's own live-object table (and the same magnitude-guarded string
/// check `is_tagged_str_key` uses elsewhere) instead of bit-pattern guessing.
#[unsafe(no_mangle)]
pub extern "C" fn olive_free_union_member(ptr: i64) {
    if is_tagged_str_key(ptr) {
        olive_free_str(ptr);
        return;
    }
    if !is_active_object(ptr) {
        return;
    }
    let kind = unsafe { *(ptr as *const i64) };
    match kind {
        KIND_LIST | KIND_ANY_LIST if list::owns_list(ptr) => olive_free_list(ptr),
        KIND_SET if set::owns_set(ptr) => set::olive_free_set(ptr),
        KIND_OBJ if obj::owns_obj(ptr) => olive_free_obj(ptr),
        KIND_ENUM if enum_obj::owns_enum(ptr) => olive_free_enum(ptr),
        KIND_BYTES if bytes::owns_bytes(ptr) => bytes::olive_buf_free(ptr),
        KIND_FLOAT | KIND_INT | KIND_U64 if boxed::owns_boxed(ptr) => boxed::olive_free_boxed(ptr),
        crate::result::KIND_RESULT if result::owns_result(ptr) => {
            crate::result::olive_free_result(ptr)
        }
        KIND_PYOBJECT if python::python_coerce::is_arena_ptr(ptr as usize) => {
            python::olive_py_decref(ptr as *mut std::os::raw::c_void)
        }
        KIND_ITER if list::owns_iter(ptr) => olive_free_iter(ptr),
        struct_box::KIND_STRUCT_BOX if struct_box::owns_struct_box(ptr) => {
            struct_box::free_struct_box(ptr)
        }
        struct_obj::KIND_FATPTR if struct_obj::owns_fatptr(ptr) => {
            struct_obj::olive_free_fatptr(ptr)
        }
        _ => {}
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_panic(msg: i64) -> i64 {
    let text = if msg == 0 {
        "panic".to_string()
    } else {
        olive_str_from_ptr(msg)
    };
    panic::abort(&text, None)
}

/// Runs every registered `atexit` hook exactly once, in registration order.
/// Shared by the normal exit path and every panic path so resources are
/// released before the process tears down. The list is drained before any
/// hook runs: a fault raised inside a hook re-enters `abort_with`, which must
/// find an empty list rather than run the earlier hooks again.
pub(crate) fn run_exit_hooks() {
    let Some(hooks) = EXIT_HOOKS.get() else {
        return;
    };
    let Ok(mut list) = hooks.lock() else {
        return;
    };
    if list.is_empty() {
        return;
    }
    let pending = std::mem::take(&mut *list);
    drop(list);
    for fn_ptr in pending {
        let f: extern "C" fn() = unsafe { std::mem::transmute(fn_ptr as usize) };
        f();
    }
}

static EXIT_HOOKS: OnceLock<Mutex<Vec<i64>>> = OnceLock::new();

fn exit_hooks() -> &'static Mutex<Vec<i64>> {
    EXIT_HOOKS.get_or_init(|| Mutex::new(Vec::new()))
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_atexit(fn_ptr: i64) {
    if fn_ptr != 0
        && let Ok(mut list) = exit_hooks().lock()
    {
        list.push(fn_ptr);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_run_exit_hooks() {
    run_exit_hooks();
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_is_null(val: i64) -> i64 {
    (val == 0 || val == boxed::TAG_NULL) as i64
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_is_str(val: i64) -> i64 {
    crate::string::is_live_str_word(val) as i64
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_is_bytes(val: i64) -> i64 {
    if val == 0 || !slab::ptr_is_slab_body(val) || !bytes::owns_bytes(val) {
        return 0;
    }
    (unsafe { *(val as *const i64) } == KIND_BYTES) as i64
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_typeof_str(val: i64) -> i64 {
    if crate::string::is_live_str_word(val) {
        return olive_str_internal("str");
    }
    match val & boxed::TAG_MASK {
        boxed::TAG_INT => return olive_str_internal("int"),
        boxed::TAG_BOOL => return olive_str_internal("bool"),
        boxed::TAG_NULL => return olive_str_internal("None"),
        _ => {}
    }
    if !is_active_object(val) {
        return olive_str_internal("int");
    }
    let kind = unsafe { *(val as *const i64) };
    if kind == struct_box::KIND_STRUCT_BOX && struct_box::owns_struct_box(val) {
        let b = unsafe { &*(val as *const struct_box::OliveStructBox) };
        return olive_str_internal(&format::desc_struct_name(b.desc));
    }
    let name = match kind {
        KIND_LIST | KIND_ANY_LIST if list::owns_list(val) => "list",
        KIND_OBJ if obj::owns_obj(val) => "dict",
        KIND_ENUM if enum_obj::owns_enum(val) => "enum",
        KIND_SET if set::owns_set(val) => "set",
        KIND_BYTES if bytes::owns_bytes(val) => "bytes",
        KIND_FLOAT | KIND_INT | KIND_U64 if boxed::owns_boxed(val) => match kind {
            KIND_FLOAT => "float",
            KIND_U64 => "u64",
            _ => "int",
        },
        KIND_PYOBJECT if python::python_coerce::is_arena_ptr(val as usize) => "PyObject",
        _ => "int",
    };
    olive_str_internal(name)
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_time_format(ts: f64, fmt: i64) -> i64 {
    let (year, month, day, h, m, s) = unix_to_ymd_hms(ts as i64);
    let fmt_str = if fmt == 0 {
        "%Y-%m-%dT%H:%M:%S".to_string()
    } else {
        olive_str_from_ptr(fmt)
    };
    let mut out = String::with_capacity(fmt_str.len() + 8);
    let mut chars = fmt_str.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '%' {
            match chars.next() {
                Some('Y') => out.push_str(&format!("{:04}", year)),
                Some('m') => out.push_str(&format!("{:02}", month)),
                Some('d') => out.push_str(&format!("{:02}", day)),
                Some('H') => out.push_str(&format!("{:02}", h)),
                Some('M') => out.push_str(&format!("{:02}", m)),
                Some('S') => out.push_str(&format!("{:02}", s)),
                Some('%') => out.push('%'),
                Some(x) => {
                    out.push('%');
                    out.push(x);
                }
                None => out.push('%'),
            }
        } else {
            out.push(c);
        }
    }
    olive_str_internal(&out)
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_cache_has(cache_ptr: i64, key: i64) -> i64 {
    if cache_ptr == 0 {
        return 0;
    }
    let cache = unsafe { &*(cache_ptr as *const HashMap<i64, i64>) };
    if cache.contains_key(&key) { 1 } else { 0 }
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_cache_get(cache_ptr: i64, key: i64) -> i64 {
    if cache_ptr == 0 {
        return 0;
    }
    let cache = unsafe { &*(cache_ptr as *const HashMap<i64, i64>) };
    *cache.get(&key).unwrap_or(&0)
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_cache_set(cache_ptr: i64, key: i64, val: i64) -> i64 {
    if cache_ptr == 0 {
        return 0;
    }
    let cache = unsafe { &mut *(cache_ptr as *mut HashMap<i64, i64>) };
    cache.insert(key, val);
    cache_ptr
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_memo_get(name_ptr: i64, is_tuple: i64) -> i64 {
    static GLOBAL_CACHES: OnceLock<Mutex<HashMap<String, i64>>> = OnceLock::new();
    static GLOBAL_CACHES_TUPLE: OnceLock<Mutex<HashMap<String, i64>>> = OnceLock::new();

    let name = olive_str_from_ptr(name_ptr);
    if is_tuple == 0 {
        let mut caches = GLOBAL_CACHES
            .get_or_init(|| Mutex::new(HashMap::default()))
            .lock()
            .unwrap();
        if let Some(&c) = caches.get(&name) {
            c
        } else {
            let new_cache = Box::into_raw(Box::new(HashMap::<i64, i64>::default())) as i64;
            caches.insert(name, new_cache);
            new_cache
        }
    } else {
        let mut caches = GLOBAL_CACHES_TUPLE
            .get_or_init(|| Mutex::new(HashMap::default()))
            .lock()
            .unwrap();
        if let Some(&c) = caches.get(&name) {
            c
        } else {
            let new_cache = Box::into_raw(Box::new(HashMap::<Vec<i64>, i64>::default())) as i64;
            caches.insert(name, new_cache);
            new_cache
        }
    }
}

fn read_tuple(ptr: i64) -> Vec<i64> {
    unsafe {
        let p = ptr as *const i64;
        let len = *p as usize;
        let mut v = Vec::with_capacity(len);
        for i in 0..len {
            v.push(*(p.add(i + 1)));
        }
        v
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_cache_has_tuple(cache_ptr: i64, key_ptr: i64) -> i64 {
    if cache_ptr == 0 {
        return 0;
    }
    let cache = unsafe { &*(cache_ptr as *const HashMap<Vec<i64>, i64>) };
    let v = read_tuple(key_ptr);
    if cache.contains_key(&v) { 1 } else { 0 }
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_cache_get_tuple(cache_ptr: i64, key_ptr: i64) -> i64 {
    if cache_ptr == 0 {
        return 0;
    }
    let cache = unsafe { &*(cache_ptr as *const HashMap<Vec<i64>, i64>) };
    let v = read_tuple(key_ptr);
    *cache.get(&v).unwrap_or(&0)
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_cache_set_tuple(cache_ptr: i64, key_ptr: i64, val: i64) -> i64 {
    if cache_ptr == 0 {
        return 0;
    }
    let cache = unsafe { &mut *(cache_ptr as *mut HashMap<Vec<i64>, i64>) };
    let v = read_tuple(key_ptr);
    cache.insert(v, val);
    cache_ptr
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod free_confusion_tests;
