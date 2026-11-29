use crate::slab::GenSlab;
use crate::{KIND_BYTES, olive_str_from_ptr, olive_str_internal};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::cell::UnsafeCell;
use std::os::raw::c_void;

#[cfg(test)]
mod lifecycle_tests;

thread_local! {
    static BYTES_SLAB: UnsafeCell<GenSlab> =
        const { UnsafeCell::new(GenSlab::with_cleanup(std::mem::size_of::<OliveBytes>(), release_bytes_storage)) };
}

fn with_bytes_slab<T>(f: impl FnOnce(&mut GenSlab) -> T) -> T {
    let active = crate::slab::ACTIVE_SLABS.get();
    if active.is_null() {
        BYTES_SLAB.with(|sl| f(unsafe { &mut *sl.get() }))
    } else {
        f(unsafe { &mut (*active).bytes })
    }
}

pub(crate) fn owns_bytes(v: i64) -> bool {
    unsafe {
        let active = crate::slab::ACTIVE_SLABS.get();
        if !active.is_null() {
            if (*active).bytes.owns_addr(v as usize) {
                return true;
            }
            let source = crate::slab::SOURCE_SLABS.get();
            if !source.is_null() && (*source).bytes.owns_addr(v as usize) {
                return true;
            }
            if BYTES_SLAB.with(|sl| (*sl.get()).owns_addr(v as usize)) {
                return true;
            }
            return !crate::slab::active_slab_is_global()
                && crate::slab::global_bytes_owns_addr(v as usize);
        }
        BYTES_SLAB.with(|sl| (*sl.get()).owns_addr(v as usize))
            || crate::slab::global_bytes_owns_addr(v as usize)
    }
}

#[repr(C)]
pub struct OliveBytes {
    pub kind: i64,
    pub ptr: *mut u8,
    pub len: i64,
    pub cap: i64,
    /// Non-null: `ptr` borrows this owned `PyBytes`; buffer is read-only.
    pub py: *mut c_void,
    /// Native backing already crossed to Python once; next crossing promotes.
    pub exported: i64,
}

impl Drop for OliveBytes {
    fn drop(&mut self) {
        self.release_storage();
    }
}

pub(crate) unsafe fn release_bytes_storage(body: *mut u8) {
    unsafe { &mut *(body as *mut OliveBytes) }.release_storage();
}

impl OliveBytes {
    fn release_storage(&mut self) {
        let ptr = std::mem::replace(&mut self.ptr, std::ptr::null_mut());
        let len = std::mem::take(&mut self.len);
        let cap = std::mem::take(&mut self.cap);
        let py = std::mem::replace(&mut self.py, std::ptr::null_mut());
        if !py.is_null() {
            crate::python::olive_py_backing_release(py);
        } else if !ptr.is_null() {
            drop(unsafe { Vec::from_raw_parts(ptr, len as usize, cap as usize) });
        }
    }

    /// Copies a Python-backed buffer into a native `Vec` and drops the
    /// backing reference. No-op for native backing. Every mutation path
    /// must run this first: the `PyBytes` payload is shared and immutable.
    pub fn realize(&mut self) {
        if self.py.is_null() {
            return;
        }
        let data = self.as_slice().to_vec();
        self.set_vec(data);
    }

    /// Replaces the internal buffer with the given `Vec<u8>`.
    ///
    /// # Examples
    ///
    /// ```
    /// # use olive_std::bytes::OliveBytes;
    /// let mut b = OliveBytes::empty();
    /// b.set_vec(vec![10, 20, 30]);
    /// assert_eq!(b.len, 3);
    /// ```
    pub fn set_vec(&mut self, mut v: Vec<u8>) {
        self.release_storage();
        self.ptr = v.as_mut_ptr();
        self.len = v.len() as i64;
        self.cap = v.capacity() as i64;
        std::mem::forget(v);
    }

    /// Fresh native-backed value with no buffer.
    pub const fn empty() -> Self {
        OliveBytes {
            kind: KIND_BYTES,
            ptr: std::ptr::null_mut(),
            len: 0,
            cap: 0,
            py: std::ptr::null_mut(),
            exported: 0,
        }
    }

    /// # Safety
    /// Caller must own the buffer; the fields are cleared so a later
    /// `set_vec` or drop sees a consistent state.
    ///
    /// # Examples
    ///
    /// ```
    /// # use olive_std::bytes::OliveBytes;
    /// let mut b = OliveBytes::empty();
    /// b.set_vec(vec![1, 2, 3]);
    /// unsafe {
    ///     let v = b.take_vec();
    ///     assert_eq!(v, vec![1, 2, 3]);
    ///     assert_eq!(b.len, 0);
    /// }
    /// ```
    pub unsafe fn take_vec(&mut self) -> Vec<u8> {
        self.realize();
        if self.ptr.is_null() {
            return Vec::new();
        }
        let v = unsafe { Vec::from_raw_parts(self.ptr, self.len as usize, self.cap as usize) };
        self.ptr = std::ptr::null_mut();
        self.len = 0;
        self.cap = 0;
        v
    }

    /// Returns a shared reference to the byte contents.
    ///
    /// # Examples
    ///
    /// ```
    /// # use olive_std::bytes::OliveBytes;
    /// let mut b = OliveBytes::empty();
    /// b.set_vec(vec![10, 20, 30]);
    /// assert_eq!(b.as_slice(), &[10, 20, 30]);
    /// ```
    pub fn as_slice(&self) -> &[u8] {
        if self.ptr.is_null() {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(self.ptr, self.len as usize) }
        }
    }

    /// Returns a mutable reference to the byte contents.
    ///
    /// # Examples
    ///
    /// ```
    /// # use olive_std::bytes::OliveBytes;
    /// let mut b = OliveBytes::empty();
    /// b.set_vec(vec![1, 2, 3]);
    /// b.as_mut_slice()[1] = 42;
    /// assert_eq!(b.as_slice(), &[1, 42, 3]);
    /// ```
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        self.realize();
        if self.ptr.is_null() {
            &mut []
        } else {
            unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len as usize) }
        }
    }

    /// Provides mutable access to the internal `Vec<u8>` via a closure.
    ///
    /// # Examples
    ///
    /// ```
    /// # use olive_std::bytes::OliveBytes;
    /// let mut b = OliveBytes::empty();
    /// b.set_vec(vec![1, 2, 3]);
    /// let len = b.with_vec(|v| v.len());
    /// assert_eq!(len, 3);
    /// ```
    pub fn with_vec<R>(&mut self, f: impl FnOnce(&mut Vec<u8>) -> R) -> R {
        let mut v = unsafe { self.take_vec() };
        let r = f(&mut v);
        self.set_vec(v);
        r
    }

    #[inline]
    /// Appends bytes to the internal buffer.
    ///
    /// # Examples
    ///
    /// ```
    /// # use olive_std::bytes::OliveBytes;
    /// let mut b = OliveBytes::empty();
    /// b.set_vec(vec![1, 2]);
    /// b.append(&[3, 4]);
    /// assert_eq!(b.as_slice(), &[1, 2, 3, 4]);
    /// ```
    pub fn append(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.realize();
        let n = data.len() as i64;
        if n <= self.cap - self.len {
            unsafe {
                std::ptr::copy_nonoverlapping(
                    data.as_ptr(),
                    self.ptr.add(self.len as usize),
                    data.len(),
                );
            }
            self.len += n;
        } else {
            self.with_vec(|v| v.extend_from_slice(data));
        }
    }
}

/// Creates a new heap-allocated `OliveBytes` wrapping the given `Vec<u8>`.
///
/// # Examples
///
/// ```
/// use olive_std::bytes::new_buf;
/// let ptr = new_buf(vec![10, 20, 30]);
/// assert!(ptr != 0);
/// ```
pub fn new_buf(data: Vec<u8>) -> i64 {
    let mut b = OliveBytes::empty();
    b.set_vec(data);
    alloc_slot(b)
}

/// Wraps an owned `PyBytes` reference, materializing native storage in task
/// and escape arenas. Caller transfers a strong reference taken under the
/// GIL; `ptr`/`len` must come from that same object's byte storage.
pub fn new_buf_py_backed(py: *mut c_void, ptr: *mut u8, len: i64) -> i64 {
    let mut bytes = OliveBytes {
        kind: KIND_BYTES,
        ptr,
        len,
        cap: 0,
        py,
        exported: 0,
    };
    if !crate::slab::ACTIVE_SLABS.get().is_null() {
        bytes.realize();
    }
    alloc_slot(bytes)
}

/// Ordinary copies share immutable Python backing through a fresh reference.
/// Task and escaping copies use native storage so a worker needs no source
/// interpreter or GIL to access or release the bytes.
pub fn clone_buf(src: i64) -> i64 {
    let b = unsafe { &*(src as *const OliveBytes) };
    if b.py.is_null() || !crate::slab::ACTIVE_SLABS.get().is_null() {
        new_buf(b.as_slice().to_vec())
    } else {
        crate::python::olive_py_backing_incref(b.py);
        alloc_slot(OliveBytes {
            kind: KIND_BYTES,
            ptr: b.ptr,
            len: b.len,
            cap: 0,
            py: b.py,
            exported: 0,
        })
    }
}

fn alloc_slot(b: OliveBytes) -> i64 {
    with_bytes_slab(|sl| {
        let (body, _) = sl.alloc();
        unsafe {
            std::ptr::write(body as *mut OliveBytes, b);
        }
        body as i64
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_new(cap: i64) -> i64 {
    new_buf(Vec::with_capacity(cap.max(0) as usize))
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_new_zeroed(len: i64) -> i64 {
    new_buf(vec![0u8; len.max(0) as usize])
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_from_str(s: i64) -> i64 {
    let text = if s == 0 {
        String::new()
    } else {
        olive_str_from_ptr(s)
    };
    new_buf(text.into_bytes())
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_len(buf: i64) -> i64 {
    if buf == 0 {
        return 0;
    }
    unsafe { &*(buf as *const OliveBytes) }.len
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_push(buf: i64, byte: i64) {
    if buf == 0 {
        return;
    }
    let b = unsafe { &mut *(buf as *mut OliveBytes) };
    b.append(&[(byte & 0xFF) as u8]);
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_push_u16_le(buf: i64, val: i64) {
    if buf == 0 {
        return;
    }
    let b = unsafe { &mut *(buf as *mut OliveBytes) };
    b.append(&(val as u16).to_le_bytes());
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_push_u32_le(buf: i64, val: i64) {
    if buf == 0 {
        return;
    }
    let b = unsafe { &mut *(buf as *mut OliveBytes) };
    b.append(&(val as u32).to_le_bytes());
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_get(buf: i64, idx: i64) -> i64 {
    if buf == 0 || idx < 0 {
        return -1;
    }
    let b = unsafe { &*(buf as *const OliveBytes) };
    match b.as_slice().get(idx as usize) {
        Some(&v) => v as i64,
        None => -1,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_set(buf: i64, idx: i64, val: i64) {
    if buf == 0 || idx < 0 {
        return;
    }
    let b = unsafe { &mut *(buf as *mut OliveBytes) };
    if idx < b.len {
        b.as_mut_slice()[idx as usize] = (val & 0xFF) as u8;
    }
}

/// Python-style repr of a byte buffer: printable ASCII inline, rest escaped.
pub(crate) fn format_bytes(buf: i64) -> String {
    if buf == 0 || !crate::slab::slot_is_live(buf) {
        return "b''".to_string();
    }
    let b = unsafe { &*(buf as *const OliveBytes) };
    let mut out = String::with_capacity(b.len as usize + 3);
    out.push_str("b'");
    for &c in b.as_slice() {
        match c {
            b'\\' => out.push_str("\\\\"),
            b'\'' => out.push_str("\\'"),
            b'\t' => out.push_str("\\t"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            0x20..=0x7e => out.push(c as char),
            _ => {
                use std::fmt::Write;
                let _ = write!(out, "\\x{c:02x}");
            }
        }
    }
    out.push('\'');
    out
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_to_str(buf: i64) -> i64 {
    if buf == 0 {
        return olive_str_internal("");
    }
    let b = unsafe { &*(buf as *const OliveBytes) };
    olive_str_internal(&String::from_utf8_lossy(b.as_slice()))
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_to_hex(buf: i64) -> i64 {
    if buf == 0 {
        return olive_str_internal("");
    }
    let b = unsafe { &*(buf as *const OliveBytes) };
    olive_str_internal(&hex::encode(b.as_slice()))
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_concat(a: i64, b: i64) -> i64 {
    let da: &[u8] = if a == 0 {
        &[]
    } else {
        unsafe { &*(a as *const OliveBytes) }.as_slice()
    };
    let db: &[u8] = if b == 0 {
        &[]
    } else {
        unsafe { &*(b as *const OliveBytes) }.as_slice()
    };
    let mut combined = Vec::with_capacity(da.len() + db.len());
    combined.extend_from_slice(da);
    combined.extend_from_slice(db);
    new_buf(combined)
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_slice(buf: i64, start: i64, end: i64) -> i64 {
    if buf == 0 {
        return new_buf(vec![]);
    }
    let b = unsafe { &*(buf as *const OliveBytes) };
    let data = b.as_slice();
    let s = (start.max(0) as usize).min(data.len());
    let e = (end.max(0) as usize).min(data.len());
    if s > e {
        return new_buf(vec![]);
    }
    new_buf(data[s..e].to_vec())
}

/// `buf[a:b:c]` with full Python slice semantics, shared with list/str via
/// `slice_bounds`. Contiguous forward slices copy in one pass.
#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_getslice(
    buf: i64,
    start: i64,
    stop: i64,
    step: i64,
    flags: i64,
) -> i64 {
    if buf == 0 {
        return new_buf(Vec::new());
    }
    let b = unsafe { &*(buf as *const OliveBytes) };
    let data = b.as_slice();
    let (start, stop, step) =
        crate::list::slice_bounds(data.len() as i64, start, stop, step, flags);
    if step == 1 {
        let s = start as usize;
        let e = stop.max(start) as usize;
        return new_buf(data[s..e].to_vec());
    }
    let mut out = Vec::new();
    let mut i = start;
    if step > 0 {
        while i < stop {
            out.push(data[i as usize]);
            i += step;
        }
    } else {
        while i > stop {
            out.push(data[i as usize]);
            i += step;
        }
    }
    new_buf(out)
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_free(buf: i64) {
    if buf == 0 {
        return;
    }
    let Some(is_global) = crate::slab::slab_membership(buf) else {
        return;
    };
    // The slot detach plus slot free run under the single arena lock on the
    // global path; the detached storage drops after the lock is released.
    // Releasing Python backing can acquire the GIL. Never hold the escape
    // arena lock across that operation.
    let storage = if is_global && !crate::slab::in_escape_arena() {
        crate::slab::with_escape_arena(|| free_bytes_inner(buf))
    } else {
        free_bytes_inner(buf)
    };
    drop(storage);
}

/// Triple-checked body: ownership then liveness, both before the kind word
/// is read. Detaches the header and frees the slot, returning the storage
/// for the caller to drop outside any arena lock.
fn free_bytes_inner(buf: i64) -> Option<OliveBytes> {
    if !crate::slab::check_owned_live(buf, owns_bytes) {
        return None;
    }
    if unsafe { *(buf as *const i64) } != KIND_BYTES {
        return None;
    }
    let slab = unsafe {
        crate::slab::slab_for_addr(
            buf as usize,
            |set| &raw mut (*set).bytes,
            || BYTES_SLAB.with(|sl| sl.get()),
        )?
    };
    let storage = unsafe { std::ptr::replace(buf as *mut OliveBytes, OliveBytes::empty()) };
    unsafe { (*slab).free(buf as *mut u8) };
    Some(storage)
}

fn read_bytes<const N: usize>(buf: i64, offset: i64) -> Option<[u8; N]> {
    if buf == 0 || offset < 0 {
        return None;
    }
    let b = unsafe { &*(buf as *const OliveBytes) };
    // checked_add: an extreme offset must miss the bounds check, not wrap
    // into a small in-range index.
    let end = offset.checked_add(N as i64)?;
    if end > b.len {
        return None;
    }
    let off = offset as usize;
    Some(b.as_slice()[off..off + N].try_into().unwrap())
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_read_u16_le(buf: i64, offset: i64) -> i64 {
    read_bytes::<2>(buf, offset).map_or(-1, |b| i64::from(u16::from_le_bytes(b)))
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_read_u16_be(buf: i64, offset: i64) -> i64 {
    read_bytes::<2>(buf, offset).map_or(-1, |b| i64::from(u16::from_be_bytes(b)))
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_read_u32_le(buf: i64, offset: i64) -> i64 {
    read_bytes::<4>(buf, offset).map_or(-1, |b| i64::from(u32::from_le_bytes(b)))
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_read_u32_be(buf: i64, offset: i64) -> i64 {
    read_bytes::<4>(buf, offset).map_or(-1, |b| i64::from(u32::from_be_bytes(b)))
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_read_u64_le(buf: i64, offset: i64) -> i64 {
    read_bytes::<8>(buf, offset).map_or(-1, |b| u64::from_le_bytes(b) as i64)
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_read_u64_be(buf: i64, offset: i64) -> i64 {
    read_bytes::<8>(buf, offset).map_or(-1, |b| u64::from_be_bytes(b) as i64)
}

fn write_bytes(buf: i64, offset: i64, data: &[u8]) {
    // The length cap keeps every later widening (offset + len, usize casts)
    // exact even where usize is 32-bit.
    if buf == 0 || offset < 0 || data.len() > i32::MAX as usize {
        return;
    }
    let end = match offset.checked_add(data.len() as i64) {
        Some(e) => e,
        None => return,
    };
    let b = unsafe { &mut *(buf as *mut OliveBytes) };
    let off = offset as usize;
    let end = end as usize;
    if end <= b.len as usize {
        b.as_mut_slice()[off..end].copy_from_slice(data);
    } else {
        b.with_vec(|v| {
            v.resize(end, 0);
            v[off..end].copy_from_slice(data);
        });
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_write_u16_le(buf: i64, offset: i64, val: i64) {
    write_bytes(buf, offset, &(val as u16).to_le_bytes());
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_write_u16_be(buf: i64, offset: i64, val: i64) {
    write_bytes(buf, offset, &(val as u16).to_be_bytes());
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_write_u32_le(buf: i64, offset: i64, val: i64) {
    write_bytes(buf, offset, &(val as u32).to_le_bytes());
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_write_u32_be(buf: i64, offset: i64, val: i64) {
    write_bytes(buf, offset, &(val as u32).to_be_bytes());
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_write_u64_le(buf: i64, offset: i64, val: i64) {
    write_bytes(buf, offset, &(val as u64).to_le_bytes());
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_write_u64_be(buf: i64, offset: i64, val: i64) {
    write_bytes(buf, offset, &(val as u64).to_be_bytes());
}

/// Reads a file's raw bytes into a buf handle. Unlike `olive_file_read`,
/// no UTF-8 validation is applied, so binary content survives intact.
#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_read_file(path: i64) -> i64 {
    if path == 0 {
        return 0;
    }
    let path_str = olive_str_from_ptr(path);
    match std::fs::read(&path_str) {
        Ok(data) => new_buf(data),
        Err(_) => 0,
    }
}

/// Writes a buf handle's raw bytes to a file, unmediated by UTF-8.
#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_write_file(path: i64, buf: i64) -> i64 {
    if path == 0 || buf == 0 {
        return 0;
    }
    let path_str = olive_str_from_ptr(path);
    let b = unsafe { &*(buf as *const OliveBytes) };
    match std::fs::write(&path_str, b.as_slice()) {
        Ok(_) => 1,
        Err(_) => 0,
    }
}

/// Base64-encodes a buf's raw bytes directly, skipping any UTF-8 str hop.
#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_to_base64(buf: i64) -> i64 {
    if buf == 0 {
        return olive_str_internal("");
    }
    let b = unsafe { &*(buf as *const OliveBytes) };
    olive_str_internal(&STANDARD.encode(b.as_slice()))
}

/// Decodes base64 text straight into a buf handle, preserving binary content.
#[unsafe(no_mangle)]
pub extern "C" fn olive_buf_from_base64(s: i64) -> i64 {
    if s == 0 {
        return 0;
    }
    let text = olive_str_from_ptr(s);
    match STANDARD.decode(text.trim().as_bytes()) {
        Ok(data) => new_buf(data),
        Err(_) => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::olive_str_internal;

    fn s(text: &str) -> i64 {
        olive_str_internal(text)
    }

    #[test]
    fn bytes_predicate_rejects_raw_six_field_struct() {
        let raw = crate::struct_obj::olive_struct_alloc(6);
        assert_eq!(crate::olive_is_bytes(raw), 0);
        crate::struct_obj::olive_free_struct(raw);
    }

    #[test]
    fn buf_new_push_get() {
        let b = olive_buf_new(4);
        olive_buf_push(b, 0x41);
        olive_buf_push(b, 0x42);
        assert_eq!(olive_buf_len(b), 2);
        assert_eq!(olive_buf_get(b, 0), 0x41);
        assert_eq!(olive_buf_get(b, 1), 0x42);
        assert_eq!(olive_buf_get(b, 99), -1);
        olive_buf_free(b);
    }

    #[test]
    fn buf_new_zeroed() {
        let b = olive_buf_new_zeroed(8);
        assert_eq!(olive_buf_len(b), 8);
        for i in 0..8 {
            assert_eq!(olive_buf_get(b, i), 0);
        }
        olive_buf_set(b, 3, 7);
        assert_eq!(olive_buf_get(b, 3), 7);
        olive_buf_free(b);
    }

    #[test]
    fn buf_push_u32_u16_le() {
        let b = olive_buf_new(0);
        olive_buf_push_u32_le(b, 0xDEADBEEF_u32 as i64);
        olive_buf_push_u16_le(b, 0x0102);
        assert_eq!(olive_buf_len(b), 6);
        assert_eq!(olive_buf_read_u32_le(b, 0), 0xDEADBEEF_u32 as i64);
        assert_eq!(olive_buf_get(b, 4), 0x02);
        assert_eq!(olive_buf_get(b, 5), 0x01);
        olive_buf_free(b);
    }

    #[test]
    fn buf_from_str_to_str() {
        let b = olive_buf_from_str(s("hello"));
        assert_eq!(olive_buf_len(b), 5);
        let out = crate::olive_str_from_ptr(olive_buf_to_str(b));
        assert_eq!(out, "hello");
        olive_buf_free(b);
    }

    #[test]
    fn buf_hex() {
        let b = olive_buf_new(0);
        olive_buf_push(b, 0xDE);
        olive_buf_push(b, 0xAD);
        let h = crate::olive_str_from_ptr(olive_buf_to_hex(b));
        assert_eq!(h, "dead");
        olive_buf_free(b);
    }

    #[test]
    fn buf_slice() {
        let b = olive_buf_from_str(s("hello"));
        let sl = olive_buf_slice(b, 1, 4);
        let out = crate::olive_str_from_ptr(olive_buf_to_str(sl));
        assert_eq!(out, "ell");
        olive_buf_free(b);
        olive_buf_free(sl);
    }

    #[test]
    fn buf_read_out_of_range_offsets() {
        let b = olive_buf_from_str(s("hello"));
        assert_eq!(olive_buf_read_u32_le(b, 2), -1);
        assert_eq!(olive_buf_read_u32_le(b, 4), -1);
        assert_eq!(olive_buf_read_u16_le(b, 4), -1);
        // i64::MAX offset must fail the bounds check, not wrap into range.
        assert_eq!(
            olive_buf_read_u32_le(b, i64::MAX),
            -1,
            "overflowed offset passed bounds check"
        );
        olive_buf_free(b);
    }

    #[test]
    fn buf_write_grows_on_overrun() {
        let b = olive_buf_new_zeroed(4);
        olive_buf_write_u64_le(b, 2, 0x0102030405060708);
        assert_eq!(olive_buf_len(b), 10);
        assert_eq!(olive_buf_get(b, 2), 0x08);
        olive_buf_free(b);
    }

    #[test]
    fn buf_write_overflow_offset_is_noop() {
        let b = olive_buf_new_zeroed(4);
        // offset + 8 overflows i64: must no-op, not wrap into a small index.
        olive_buf_write_u64_le(b, i64::MAX, 1);
        assert_eq!(olive_buf_len(b), 4);
        assert_eq!(olive_buf_read_u32_le(b, 0), 0);
        olive_buf_free(b);
    }

    #[test]
    fn buf_negative_index_rejected() {
        let b = olive_buf_new(2);
        olive_buf_push(b, 9);
        assert_eq!(olive_buf_get(b, -1), -1);
        olive_buf_set(b, -1, 5);
        assert_eq!(olive_buf_get(b, 0), 9);
        olive_buf_free(b);
    }

    #[test]
    fn buf_getslice_full_semantics() {
        let b = olive_buf_from_str(s("abcdef"));
        let has_all = 1 | 2 | 4;
        let simple = olive_buf_getslice(b, 1, 4, 1, has_all);
        assert_eq!(crate::olive_str_from_ptr(olive_buf_to_str(simple)), "bcd");
        let neg = olive_buf_getslice(b, -2, 0, 1, 1);
        assert_eq!(crate::olive_str_from_ptr(olive_buf_to_str(neg)), "ef");
        let stepped = olive_buf_getslice(b, 0, 6, 2, has_all);
        assert_eq!(crate::olive_str_from_ptr(olive_buf_to_str(stepped)), "ace");
        let rev = olive_buf_getslice(b, 0, 0, -1, 4);
        assert_eq!(crate::olive_str_from_ptr(olive_buf_to_str(rev)), "fedcba");
        let empty = olive_buf_getslice(b, 4, 1, 1, has_all);
        assert_eq!(olive_buf_len(empty), 0);
        let clamped = olive_buf_getslice(b, 2, 99, 1, has_all);
        assert_eq!(crate::olive_str_from_ptr(olive_buf_to_str(clamped)), "cdef");
        for h in [b, simple, neg, stepped, rev, empty, clamped] {
            olive_buf_free(h);
        }
    }

    #[test]
    fn buf_concat() {
        let a = olive_buf_from_str(s("foo"));
        let b = olive_buf_from_str(s("bar"));
        let c = olive_buf_concat(a, b);
        let out = crate::olive_str_from_ptr(olive_buf_to_str(c));
        assert_eq!(out, "foobar");
        olive_buf_free(a);
        olive_buf_free(b);
        olive_buf_free(c);
    }

    #[test]
    fn buf_endian_u32_roundtrip() {
        let b = olive_buf_new(4);
        olive_buf_write_u32_le(b, 0, 0xDEADBEEF_u32 as i64);
        assert_eq!(olive_buf_read_u32_le(b, 0), 0xDEADBEEF_u32 as i64);
        olive_buf_write_u32_be(b, 0, 0x12345678);
        assert_eq!(olive_buf_read_u32_be(b, 0), 0x12345678);
        olive_buf_free(b);
    }

    #[test]
    fn buf_endian_u16_le_be() {
        let b = olive_buf_new(4);
        olive_buf_write_u16_le(b, 0, 0x0102);
        assert_eq!(olive_buf_get(b, 0), 0x02);
        assert_eq!(olive_buf_get(b, 1), 0x01);
        olive_buf_write_u16_be(b, 2, 0x0304);
        assert_eq!(olive_buf_get(b, 2), 0x03);
        assert_eq!(olive_buf_get(b, 3), 0x04);
        olive_buf_free(b);
    }

    #[test]
    fn buf_endian_u64_roundtrip() {
        let b = olive_buf_new(8);
        olive_buf_write_u64_le(b, 0, 0x0102030405060708_i64);
        assert_eq!(olive_buf_read_u64_le(b, 0), 0x0102030405060708_i64);
        olive_buf_free(b);
    }

    #[test]
    fn buf_out_of_bounds_read() {
        let b = olive_buf_new(2);
        olive_buf_push(b, 1);
        assert_eq!(olive_buf_read_u32_le(b, 0), -1);
        olive_buf_free(b);
    }

    #[test]
    fn buf_set() {
        let b = olive_buf_from_str(s("abc"));
        olive_buf_set(b, 1, 0x58);
        assert_eq!(olive_buf_get(b, 1), 0x58);
        olive_buf_free(b);
    }

    #[test]
    fn buf_file_roundtrip_preserves_invalid_utf8() {
        // PNG-style magic bytes: 0x89 and 0xFF 0xFE are not valid UTF-8 on
        // their own, so a lossy str hop would corrupt them.
        let raw: &[u8] = &[0x89, 0x50, 0x4E, 0x47, 0xFF, 0xFE, 0x00, 0x0D];
        let path =
            std::env::temp_dir().join(format!("olive_bytes_test_{}.bin", std::process::id()));
        let path_str = path.to_str().unwrap();

        let write_buf = new_buf(raw.to_vec());
        assert_eq!(olive_buf_write_file(s(path_str), write_buf), 1);
        olive_buf_free(write_buf);

        let read_buf = olive_buf_read_file(s(path_str));
        assert_ne!(read_buf, 0);
        let b = unsafe { &*(read_buf as *const OliveBytes) };
        assert_eq!(b.as_slice(), raw);
        olive_buf_free(read_buf);

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn buf_read_file_missing_returns_zero() {
        assert_eq!(
            olive_buf_read_file(s("/nonexistent/olive_bytes_test.bin")),
            0
        );
    }

    #[test]
    fn buf_base64_roundtrip_preserves_binary() {
        let raw: &[u8] = &[0x00, 0x89, 0x50, 0x4E, 0x47, 0xFF, 0xD8, 0xFF];
        let buf = new_buf(raw.to_vec());
        let encoded = olive_buf_to_base64(buf);
        let decoded = olive_buf_from_base64(encoded);
        let b = unsafe { &*(decoded as *const OliveBytes) };
        assert_eq!(b.as_slice(), raw);
        olive_buf_free(buf);
        olive_buf_free(decoded);
    }

    #[test]
    fn buf_to_base64_empty() {
        let out = crate::olive_str_from_ptr(olive_buf_to_base64(0));
        assert_eq!(out, "");
    }

    #[test]
    fn buf_from_base64_invalid() {
        assert_eq!(olive_buf_from_base64(s("not!!valid$$base64")), 0);
    }
}
