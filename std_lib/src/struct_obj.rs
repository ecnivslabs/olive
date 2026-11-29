use crate::slab::GenSlab;
use std::cell::UnsafeCell;
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

// Body words = field count word + n_fields; sizes above this use pow2 classes.
const FIXED_MAX_WORDS: usize = 17;

/// Trait-object record: [kind, data ptr, vtable ptr, drop shim ptr, concrete
/// descriptor ptr]. The descriptor is the erased concrete struct's, kept so
/// the copy path can deep-copy the value behind `data` the same way the drop
/// shim deep-frees it; without it a trait object would share one allocation
/// across owners and double-free.
pub(crate) const KIND_FATPTR: i64 = 17;
const FATPTR_WORDS: usize = 5;
static FATPTR_OWNERS: OnceLock<Mutex<HashSet<i64>>> = OnceLock::new();

fn fatptr_owners() -> &'static Mutex<HashSet<i64>> {
    FATPTR_OWNERS.get_or_init(|| Mutex::new(HashSet::new()))
}

pub(crate) fn owns_fatptr(v: i64) -> bool {
    v != 0 && fatptr_owners().lock().unwrap().contains(&v)
}

pub struct StructSlabs {
    fixed: Vec<GenSlab>,
    large: Vec<(usize, GenSlab)>,
    fatptrs: HashSet<i64>,
    is_global: bool,
}

impl Drop for StructSlabs {
    fn drop(&mut self) {
        if !self.fatptrs.is_empty() {
            let mut owners = fatptr_owners().lock().unwrap();
            for ptr in self.fatptrs.drain() {
                owners.remove(&ptr);
            }
        }
    }
}

impl StructSlabs {
    pub fn new() -> Self {
        Self::with_global(false)
    }

    pub(crate) fn with_global(is_global: bool) -> Self {
        Self {
            fixed: (0..=FIXED_MAX_WORDS)
                .map(|w| GenSlab::new(w * 8).with_global(is_global))
                .collect(),
            large: Vec::new(),
            fatptrs: HashSet::new(),
            is_global,
        }
    }

    fn class_for(&mut self, body_words: usize) -> &mut GenSlab {
        if body_words <= FIXED_MAX_WORDS {
            return &mut self.fixed[body_words];
        }
        let class = body_words.next_power_of_two();
        if let Some(i) = self.large.iter().position(|(w, _)| *w == class) {
            return &mut self.large[i].1;
        }
        self.large
            .push((class, GenSlab::new(class * 8).with_global(self.is_global)));
        &mut self.large.last_mut().unwrap().1
    }

    pub(crate) fn owns_addr(&self, addr: usize) -> bool {
        self.fixed.iter().any(|sl| sl.owns_addr(addr))
            || self.large.iter().any(|(_, sl)| sl.owns_addr(addr))
    }

    fn alloc_fatptr(&mut self) -> *mut u8 {
        let body = self.class_for(FATPTR_WORDS).alloc().0;
        self.fatptrs.insert(body as i64);
        body
    }

    fn free_slot(&mut self, ptr: i64, words: usize) {
        let addr = ptr as usize;
        for sl in &mut self.fixed {
            if sl.owns_addr(addr) {
                if sl.free(ptr as *mut u8) && words == FATPTR_WORDS {
                    self.fatptrs.remove(&ptr);
                }
                return;
            }
        }
        for (_, sl) in &mut self.large {
            if sl.owns_addr(addr) {
                if sl.free(ptr as *mut u8) && words == FATPTR_WORDS {
                    self.fatptrs.remove(&ptr);
                }
                return;
            }
        }
    }
}

impl Default for StructSlabs {
    fn default() -> Self {
        Self::new()
    }
}

thread_local! {
    static STRUCT_SLABS: UnsafeCell<StructSlabs> = UnsafeCell::new(StructSlabs::new());
}

/// Whether `v` lives in a raw-struct slab. Raw structs carry no kind header
/// (the first word is a field count colliding with list, object, set, enum,
/// and box kinds), so untyped key frees must skip them and leak rather than
/// misread by kind; typed drops still reclaim them through descriptors.
pub(crate) fn owns_struct_raw(v: i64) -> bool {
    unsafe {
        let active = crate::slab::ACTIVE_SLABS.get();
        if !active.is_null() {
            if (*active).struct_slabs.owns_addr(v as usize) {
                return true;
            }
            let source = crate::slab::SOURCE_SLABS.get();
            if !source.is_null() && (*source).struct_slabs.owns_addr(v as usize) {
                return true;
            }
            if STRUCT_SLABS.with(|sl| (*sl.get()).owns_addr(v as usize)) {
                return true;
            }
            return !crate::slab::active_slab_is_global()
                && crate::slab::global_struct_raw_owns_addr(v as usize);
        }
        STRUCT_SLABS.with(|sl| (*sl.get()).owns_addr(v as usize))
            || crate::slab::global_struct_raw_owns_addr(v as usize)
    }
}

/// A value crossing a task boundary (E5.6) is relocated into the shared
/// escape arena (`with_escape_arena`), which redirects `ACTIVE_SLABS` --
/// struct allocation must consult it the same way `list`/`obj`/`set`/`enum`
/// already do (`alloc_list_header` et al.), or a "relocated" struct or
/// closure record still lands in the sending thread's own thread-local
/// pool and dangles once that thread/task tears its pool down.
#[unsafe(no_mangle)]
pub extern "C" fn olive_struct_alloc(n_fields: i64) -> i64 {
    let n = n_fields.max(0) as usize;
    let words = n + 1;
    let active = crate::slab::ACTIVE_SLABS.get();
    let (body, _) = if !active.is_null() {
        unsafe { (*active).struct_slabs.class_for(words).alloc() }
    } else {
        STRUCT_SLABS.with(|s| unsafe { (&mut *s.get()).class_for(words).alloc() })
    };
    unsafe {
        // Field words must read as null before the first store: chunk memory
        // is deliberately uninitialized and a recycled slot keeps stale
        // words, while closure-record construction and the overwrite
        // release codegen emits on `field = value` stores read the prior
        // word. The typed free path also nulls fields it releases; this
        // covers every other path to a slot.
        std::ptr::write_bytes(body.add(8) as *mut i64, 0, n);
        *(body as *mut i64) = n as i64;
    }
    body as i64
}

/// Allocation for structs that manage an external resource (a user
/// `__drop__`, `D_STRUCT_SHARED`): shared by design across tasks and threads,
/// so the record must never sit in a task slab set that teardown reclaims
/// while the global share count still holds references. The escape arena
/// lives for the process; the last `release_struct` reclaims the record
/// through the usual arena-aware free.
#[unsafe(no_mangle)]
pub extern "C" fn olive_shared_struct_alloc(n_fields: i64) -> i64 {
    crate::slab::with_escape_arena(|| olive_struct_alloc(n_fields))
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_free_struct(ptr: i64) {
    if ptr == 0 {
        return;
    }
    let Some(is_global) = crate::slab::slab_membership(ptr) else {
        return;
    };
    if is_global && !crate::slab::in_escape_arena() {
        crate::slab::with_escape_arena(|| free_struct_inner(ptr, true));
    } else {
        free_struct_inner(ptr, is_global);
    }
}

/// Triple-checked body: ownership then liveness, both before the field-count
/// header read. Fatptr records live in the same slabs and are excluded here;
/// they free through `olive_free_fatptr`, which also removes their ownership.
fn free_struct_inner(ptr: i64, is_global: bool) {
    if !crate::slab::check_owned_live(ptr, owns_struct_raw) {
        return;
    }
    if owns_fatptr(ptr) {
        return;
    }
    let n_fields = unsafe { *(ptr as *const i64) };
    if n_fields < 0 {
        return;
    }
    free_struct_slot_raw_with(ptr, n_fields, Some(is_global));
}

pub(crate) fn free_struct_slot_raw(ptr: i64, n_fields: i64) {
    free_struct_slot_raw_with(ptr, n_fields, None);
}

/// `known_global` skips the chunk lookup when the caller already classified
/// `ptr` a moment ago (e.g. `olive_free_struct`'s own span check).
pub(crate) fn free_struct_slot_raw_with(ptr: i64, n_fields: i64, known_global: Option<bool>) {
    if ptr == 0 || n_fields < 0 {
        return;
    }
    let is_global = known_global.unwrap_or_else(|| crate::slab::chunk_is_global(ptr as usize));
    if crate::slab::in_escape_arena() {
        free_struct_slot_raw_local(ptr, n_fields);
    } else if is_global {
        crate::slab::with_escape_arena(|| free_struct_slot_raw_local(ptr, n_fields));
    } else {
        free_struct_slot_raw_local(ptr, n_fields);
    }
}

fn free_struct_slot_raw_local(ptr: i64, n_fields: i64) {
    if n_fields < 0 {
        return;
    }
    let words = n_fields as usize + 1;
    unsafe {
        let Some(slabs) = crate::slab::owner_for_addr(
            ptr as usize,
            |slabs: &StructSlabs, addr| slabs.owns_addr(addr),
            |set| &raw mut (*set).struct_slabs,
            || STRUCT_SLABS.with(|s| s.get()),
        ) else {
            return;
        };
        (*slabs).free_slot(ptr, words);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_fatptr_alloc() -> i64 {
    let active = crate::slab::ACTIVE_SLABS.get();
    let body = if !active.is_null() {
        unsafe { (*active).struct_slabs.alloc_fatptr() }
    } else {
        STRUCT_SLABS.with(|s| unsafe { (&mut *s.get()).alloc_fatptr() })
    };
    unsafe {
        std::ptr::write_bytes(body.add(8) as *mut i64, 0, FATPTR_WORDS - 1);
        *(body as *mut i64) = KIND_FATPTR;
    }
    fatptr_owners().lock().unwrap().insert(body as i64);
    body as i64
}

/// The concrete descriptor a trait-object record was built with (word 4),
/// with the string tag bits stripped so it reads as a raw descriptor pointer.
pub(crate) fn fatptr_desc(ptr: i64) -> i64 {
    unsafe {
        *(ptr as *const i64).add(4)
            & !(crate::string_slab::STR_TAG
                | crate::string_slab::STR_HEAP
                | crate::string_slab::STR_LITERAL)
    }
}

/// Builds a trait-object record from an already-owned concrete `data` and the
/// erased type's vtable, drop shim and descriptor. Used by the copy path so a
/// duplicated trait object owns its own concrete allocation.
pub(crate) fn fatptr_new(data: i64, vtable: i64, drop_shim: i64, desc_word: i64) -> i64 {
    let ptr = olive_fatptr_alloc();
    unsafe {
        let words = ptr as *mut i64;
        *words.add(1) = data;
        *words.add(2) = vtable;
        *words.add(3) = drop_shim;
        *words.add(4) = desc_word;
    }
    ptr
}

/// Patches the data word after the record is already registered in the
/// copy path's `visited` map, so cyclic trait objects resolve instead of
/// recursing forever.
pub(crate) fn fatptr_set_data(ptr: i64, data: i64) {
    unsafe { *(ptr as *mut i64).add(1) = data };
}

/// The raw words a copy needs to rebuild the record: (data, vtable, drop_shim,
/// desc word as stored). `desc_word` keeps its tag bits so the rebuilt record
/// is byte-identical to the original.
pub(crate) fn fatptr_fields(ptr: i64) -> (i64, i64, i64, i64) {
    unsafe {
        let words = ptr as *const i64;
        (*words.add(1), *words.add(2), *words.add(3), *words.add(4))
    }
}

/// Frees the concrete value through the record's drop shim, then the record.
/// Triple-checked like every other free entry: membership, fatptr ownership,
/// then liveness, all before the kind word is read. The ownership entry is
/// removed once the checks pass so a stale double free degrades to a no-op.
/// The shim runs outside the arena lock with the slot still live; the slot
/// free that follows reuses the classification it already made.
#[unsafe(no_mangle)]
pub extern "C" fn olive_free_fatptr(ptr: i64) {
    if ptr == 0 {
        return;
    }
    let Some(is_global) = crate::slab::slab_membership(ptr) else {
        return;
    };
    if !crate::slab::check_owned_live(ptr, owns_fatptr) {
        return;
    }
    let (kind, data, shim) = unsafe {
        let words = ptr as *const i64;
        (*words, *words.add(1), *words.add(3))
    };
    if kind != KIND_FATPTR {
        return;
    }
    fatptr_owners().lock().unwrap().remove(&ptr);
    if shim != 0 && data != 0 {
        // The record stores the shim's code address as an integer word,
        // so it must go through a raw pointer; a `usize -> fn`
        // transmute would be rejected outright under stricter checkers.
        let shim_fn: extern "C" fn(i64) -> i64 =
            unsafe { std::mem::transmute::<usize, extern "C" fn(i64) -> i64>(shim as usize) };
        shim_fn(data);
    }
    free_struct_slot_raw_with(ptr, FATPTR_WORDS as i64 - 1, Some(is_global));
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_struct_gen_of(ptr: i64) -> i64 {
    crate::slab::slot_generation(ptr) as i64
}

#[unsafe(no_mangle)]
pub extern "C" fn olive_struct_gen_stale(ptr: i64, generation: i64) -> i64 {
    if ptr == 0 || generation == 0 {
        return 0;
    }
    let cur = crate::slab::slot_generation(ptr) as i64;
    (((cur ^ generation) << 1) != 0 || cur & 1 == 0) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alloc_small_struct() {
        let ptr = olive_struct_alloc(1);
        assert_ne!(ptr, 0);
        let n = unsafe { *(ptr as *const i64) };
        assert_eq!(n, 1);
        olive_free_struct(ptr);
    }

    #[test]
    fn alloc_large_struct() {
        let ptr = olive_struct_alloc(100);
        assert_ne!(ptr, 0);
        let n = unsafe { *(ptr as *const i64) };
        assert_eq!(n, 100);
        olive_free_struct(ptr);
    }

    #[test]
    fn alloc_struct_zeroes_all_fields() {
        let ptr = olive_struct_alloc(16);
        assert_ne!(ptr, 0);
        unsafe {
            let fields = (ptr + 8) as *const i64;
            for i in 0..16 {
                assert_eq!(*fields.add(i), 0);
            }
        }
        olive_free_struct(ptr);
    }

    #[test]
    fn alloc_and_write_fields() {
        let ptr = olive_struct_alloc(3);
        assert_ne!(ptr, 0);
        unsafe {
            let fields = (ptr + 8) as *mut i64;
            *fields = 10;
            *fields.add(1) = 20;
            *fields.add(2) = 30;
            assert_eq!(*fields, 10);
            assert_eq!(*fields.add(1), 20);
            assert_eq!(*fields.add(2), 30);
        }
        olive_free_struct(ptr);
    }

    #[test]
    fn free_null_no_panic() {
        olive_free_struct(0);
    }

    #[test]
    fn repeated_alloc_free() {
        for _ in 0..10 {
            let ptr = olive_struct_alloc(2);
            assert_ne!(ptr, 0);
            olive_free_struct(ptr);
        }
    }

    #[test]
    fn double_free_absorbed() {
        let ptr = olive_struct_alloc(2);
        olive_free_struct(ptr);
        olive_free_struct(ptr);
        let ptr2 = olive_struct_alloc(2);
        assert_eq!(ptr, ptr2);
        olive_free_struct(ptr2);
    }

    #[test]
    fn empty_struct_alloc() {
        let ptr = olive_struct_alloc(0);
        assert_ne!(ptr, 0);
        assert_eq!(unsafe { *(ptr as *const i64) }, 0);
        olive_free_struct(ptr);
    }

    #[test]
    fn fatptr_alloc_writes_kind() {
        let ptr = olive_fatptr_alloc();
        assert_ne!(ptr, 0);
        assert_eq!(unsafe { *(ptr as *const i64) }, KIND_FATPTR);
        unsafe {
            *((ptr + 8) as *mut i64) = 0;
            *((ptr + 24) as *mut i64) = 0;
        }
        olive_free_fatptr(ptr);
    }

    #[test]
    fn task_teardown_removes_fatptr_ownership() {
        let mut slabs = crate::slab::SlabSet::new();
        let previous = crate::slab::ACTIVE_SLABS.replace(&mut slabs);
        let ptr = olive_fatptr_alloc();
        assert!(owns_fatptr(ptr));
        let freed = olive_fatptr_alloc();
        olive_free_fatptr(freed);
        assert!(slabs.struct_slabs.fatptrs.contains(&ptr));
        assert!(!slabs.struct_slabs.fatptrs.contains(&freed));
        crate::slab::ACTIVE_SLABS.set(previous);
        drop(slabs);
        assert!(!owns_fatptr(ptr));
    }

    #[test]
    fn fatptr_free_recycles_and_absorbs_double_free() {
        let a = olive_fatptr_alloc();
        unsafe {
            *((a + 8) as *mut i64) = 0;
            *((a + 24) as *mut i64) = 0;
        }
        olive_free_fatptr(a);
        olive_free_fatptr(a);
        let b = olive_fatptr_alloc();
        assert_eq!(a, b, "slot recycles after free");
        unsafe {
            *((b + 8) as *mut i64) = 0;
            *((b + 24) as *mut i64) = 0;
        }
        olive_free_fatptr(b);
    }

    extern "C" fn count_shim(data: i64) -> i64 {
        unsafe { *(data as *mut i64) += 1 };
        0
    }

    #[test]
    fn fatptr_free_runs_drop_shim() {
        let mut hits: i64 = 0;
        let ptr = olive_fatptr_alloc();
        unsafe {
            *((ptr + 8) as *mut i64) = &mut hits as *mut i64 as i64;
            *((ptr + 16) as *mut i64) = 0;
            *((ptr + 24) as *mut i64) = count_shim as extern "C" fn(i64) -> i64 as usize as i64;
        }
        olive_free_fatptr(ptr);
        assert_eq!(hits, 1, "shim runs exactly once");
    }

    #[test]
    fn free_any_classifies_fatptr() {
        let mut hits: i64 = 0;
        let ptr = olive_fatptr_alloc();
        unsafe {
            *((ptr + 8) as *mut i64) = &mut hits as *mut i64 as i64;
            *((ptr + 16) as *mut i64) = 0;
            *((ptr + 24) as *mut i64) = count_shim as extern "C" fn(i64) -> i64 as usize as i64;
        }
        crate::olive_free_any(ptr);
        assert_eq!(hits, 1, "free_any dispatches by kind word");
    }

    #[test]
    fn struct_generation_check() {
        let ptr = olive_struct_alloc(1);
        assert_ne!(ptr, 0);
        let generation = olive_struct_gen_of(ptr);
        assert_ne!(generation, 0);
        assert_eq!(olive_struct_gen_stale(ptr, generation), 0);

        olive_free_struct(ptr);
        assert_eq!(olive_struct_gen_stale(ptr, generation), 1);
    }

    #[test]
    fn shared_struct_alloc_lands_in_global_arena() {
        let ptr = olive_shared_struct_alloc(2);
        assert_ne!(ptr, 0);
        assert_eq!(unsafe { *(ptr as *const i64) }, 2);
        assert!(
            crate::slab::chunk_is_global(ptr as usize),
            "shared records must survive task teardown"
        );
        olive_free_struct(ptr);
    }
}
