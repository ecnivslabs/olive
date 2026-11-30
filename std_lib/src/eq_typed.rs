//! Descriptor-driven deep equality, the read-only sibling of `copy_typed`.
//! Walks the same byte descriptor structs/enums/tuples/lists/sets/dicts get
//! for copy and free, so `==` on an aggregate compares values field-by-field
//! (matching Python's `[1,2] == [1,2]`) instead of pointer identity.
//!
//! Sets and dicts have no fixed element order, so their equality is a
//! mutual-containment match rather than a zip: every element of one side
//! must pair with a distinct, structurally-equal element of the other.
//! Greedy first-match pairing is exact for this (equality is transitive),
//! at the cost of being O(n^2) instead of hash-bucketed -- a hashed
//! comparison needs collections to hash aggregate elements structurally,
//! which is a separate piece of work.
//!
//! Cycles: a self-referential value pair already on the call stack is
//! assumed equal rather than walked again, the same call `visited` plays
//! for `copy_typed`'s pointer-remap map, just keyed by the compared pair.

use crate::format::{
    D_ANY, D_BACKREF, D_BOOL, D_BYTES, D_DICT, D_ENUM, D_F32, D_FLOAT, D_INT, D_LIST, D_NULL,
    D_NULLABLE, D_OBJ, D_SET, D_STR, D_STRUCT, D_STRUCT_SHARED, D_TUPLE, D_U64, byte, skip,
};
use crate::slab::slot_is_live;
use crate::{OliveEnum, OliveHashSet, OliveObj, StableVec};
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;

#[unsafe(no_mangle)]
pub extern "C" fn olive_eq_typed(a: i64, b: i64, desc: i64) -> i64 {
    let mut visited = FxHashSet::default();
    let mut pos = 0usize;
    eq_val(a, b, desc as *const u8, &mut pos, &mut visited) as i64
}

/// Skips a length-prefixed name; length byte is biased by 13.
pub(crate) fn skip_lp(desc: *const u8, pos: &mut usize) {
    let len = unsafe { byte(desc, *pos) } as usize - 13;
    *pos += 1 + len;
}

/// Structural equality entry point for a dict/set key comparison, given the
/// container's active key descriptor (see `hash_typed`). Zero-position start.
pub(crate) fn eq_key(a: i64, b: i64, desc: i64) -> bool {
    let mut visited = FxHashSet::default();
    let mut pos = 0usize;
    eq_val(a, b, desc as *const u8, &mut pos, &mut visited)
}

/// Structural equality for two struct boxes through their embedded
/// descriptors, or `None` when either side is not a live struct box. Two
/// distinct boxes holding equal structs compare equal in an `Any`-keyed
/// dict, the same rule `==` derives; different struct types never match.
pub(crate) fn eq_box_keys(a: i64, b: i64) -> Option<bool> {
    if a == b {
        return Some(true);
    }
    if a == 0
        || b == 0
        || a & 7 != 0
        || b & 7 != 0
        || !crate::struct_box::owns_struct_box(a)
        || !crate::struct_box::owns_struct_box(b)
        || !crate::is_active_object(a)
        || !crate::is_active_object(b)
    {
        return None;
    }
    let (ka, kb) = unsafe { (*(a as *const i64), *(b as *const i64)) };
    if ka != crate::struct_box::KIND_STRUCT_BOX || kb != crate::struct_box::KIND_STRUCT_BOX {
        return None;
    }
    let (adesc, aptr, bdesc, bptr) = unsafe {
        let ba = &*(a as *const crate::struct_box::OliveStructBox);
        let bb = &*(b as *const crate::struct_box::OliveStructBox);
        (ba.desc, ba.ptr, bb.desc, bb.ptr)
    };
    if adesc == 0 || bdesc == 0 {
        return Some(false);
    }
    if !crate::format::desc_eq(adesc, bdesc) {
        return Some(false);
    }
    let mut visited = FxHashSet::default();
    let mut pos = 0usize;
    Some(eq_val(
        aptr,
        bptr,
        adesc as *const u8,
        &mut pos,
        &mut visited,
    ))
}

/// Structural equality for two raw enums through their embedded descriptors,
/// or `None` when either side is not a descriptor-carrying enum. Two distinct
/// enums of equal tag and payload compare equal in an `Any`-keyed dict.
pub(crate) fn eq_enum_keys(a: i64, b: i64) -> Option<bool> {
    if a == b {
        return Some(true);
    }
    if a == 0
        || b == 0
        || a & 7 != 0
        || b & 7 != 0
        || !crate::enum_obj::owns_enum(a)
        || !crate::enum_obj::owns_enum(b)
        || !crate::is_active_object(a)
        || !crate::is_active_object(b)
    {
        return None;
    }
    if unsafe { *(a as *const i64) } != crate::KIND_ENUM
        || unsafe { *(b as *const i64) } != crate::KIND_ENUM
    {
        return None;
    }
    let (adesc, bdesc) = unsafe {
        (
            (*(a as *const crate::OliveEnum)).desc,
            (*(b as *const crate::OliveEnum)).desc,
        )
    };
    if adesc == 0 || bdesc == 0 {
        return None;
    }
    if !crate::format::desc_eq(adesc, bdesc) {
        return Some(false);
    }
    let mut visited = FxHashSet::default();
    let mut pos = 0usize;
    Some(eq_val(a, b, adesc as *const u8, &mut pos, &mut visited))
}

/// Structural equality for `Any` words without a descriptor, for sequence
/// elements in untyped keys. Equal encodings are identical words (covered by
/// the shortcut above); strings compare by content; boxes and enums through
/// their embedded descriptors; sequences recurse; anything else is unequal
/// unless identical (a safe miss, never a misread).
fn eq_any_words(a: i64, b: i64, visited: &mut FxHashSet<(i64, i64)>) -> bool {
    if a == b {
        return true;
    }
    if a == 0 || b == 0 {
        return false;
    }
    let a_str = crate::string::is_live_str_word(a);
    let b_str = crate::string::is_live_str_word(b);
    if a_str || b_str {
        if a_str && b_str {
            return crate::olive_str_eq(a, b) != 0;
        }
        return false;
    }
    if let (Some(na), Some(nb)) = (
        crate::numeric_key_from_word(a),
        crate::numeric_key_from_word(b),
    ) {
        return na == nb;
    }
    if a & 7 != 0 || b & 7 != 0 {
        return false;
    }
    if !crate::is_active_object(a) || !crate::is_active_object(b) {
        return false;
    }
    if visited.contains(&(a, b)) {
        return true;
    }
    let (ka, kb) = unsafe { (*(a as *const i64), *(b as *const i64)) };
    if crate::is_kind(a, crate::KIND_BYTES) && crate::is_kind(b, crate::KIND_BYTES) {
        return unsafe {
            (*(a as *const crate::bytes::OliveBytes)).as_slice()
                == (*(b as *const crate::bytes::OliveBytes)).as_slice()
        };
    }
    if (ka == crate::KIND_FLOAT || ka == crate::KIND_INT || ka == crate::KIND_U64)
        && (kb == crate::KIND_FLOAT || kb == crate::KIND_INT || kb == crate::KIND_U64)
        && crate::is_kind(a, ka)
        && crate::is_kind(b, kb)
    {
        // Heap scalar boxes compare by payload value, not pointer identity:
        // separately-erased equal floats/ints hold distinct boxes with
        // identical bits (e.g., two `(f32, int)` keys widened to the same
        // `f64` bits). Float vs int with same numeric value are distinct
        // kinds here only when a value is not a numeric key; numeric keys
        // obey language equality, so `1`, `1.0`, and `True` pair.
        if ka != kb {
            return false;
        }
        let (ba, bb) = unsafe {
            (
                &*(a as *const crate::boxed::OliveBoxed),
                &*(b as *const crate::boxed::OliveBoxed),
            )
        };
        return ba.bits == bb.bits;
    }
    if ka == crate::struct_box::KIND_STRUCT_BOX || kb == crate::struct_box::KIND_STRUCT_BOX {
        if let Some(eq) = eq_box_keys(a, b) {
            return eq;
        }
        return false;
    }
    if ka == crate::KIND_ENUM || kb == crate::KIND_ENUM {
        if let Some(eq) = eq_enum_keys(a, b) {
            return eq;
        }
        return false;
    }
    let seq_kind = |k: i64| k == crate::KIND_LIST || k == crate::KIND_ANY_LIST;
    if seq_kind(ka) || seq_kind(kb) {
        if let Some(eq) = eq_seq_keys(a, b, visited) {
            return eq;
        }
        return false;
    }
    if ka == crate::KIND_SET || kb == crate::KIND_SET {
        if let Some(eq) = eq_set_keys(a, b, visited) {
            return eq;
        }
        return false;
    }
    if ka == crate::KIND_OBJ || kb == crate::KIND_OBJ {
        if let Some(eq) = eq_dict_keys(a, b, visited) {
            return eq;
        }
        return false;
    }
    false
}

/// Structural equality for two sequences through their elements, or `None`
/// when either side is not a live sequence in a list slab.
pub(crate) fn eq_seq_keys(a: i64, b: i64, visited: &mut FxHashSet<(i64, i64)>) -> Option<bool> {
    if a == b {
        return Some(true);
    }
    if a == 0 || b == 0 || a & 7 != 0 || b & 7 != 0 {
        return None;
    }
    if !crate::list::owns_list(a)
        || !crate::list::owns_list(b)
        || !crate::is_active_object(a)
        || !crate::is_active_object(b)
    {
        return None;
    }
    let (ka, kb) = unsafe { (*(a as *const i64), *(b as *const i64)) };
    let seq_kind = |k: i64| k == crate::KIND_LIST || k == crate::KIND_ANY_LIST;
    if !seq_kind(ka) || !seq_kind(kb) {
        return None;
    }
    let (aptr, alen, bptr, blen) = unsafe {
        let sa = &*(a as *const crate::StableVec);
        let sb = &*(b as *const crate::StableVec);
        (sa.ptr, sa.len, sb.ptr, sb.len)
    };
    if alen != blen {
        return Some(false);
    }
    visited.insert((a, b));
    for i in 0..alen {
        let (av, bv) = unsafe { (*aptr.add(i), *bptr.add(i)) };
        if !eq_any_words(av, bv, visited) {
            return Some(false);
        }
    }
    Some(true)
}

/// An equality-implied bucket for a word. Two words in different concrete
/// buckets can never compare equal, so the pairwise containment loops can
/// skip them. Everything not proven leaf-equal goes into `None`, the unknown
/// bucket, which is always a candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum BucketKey<'a> {
    Raw(i64),
    Str(&'a [u8]),
    Bytes(&'a [u8]),
    Num(crate::NumericKey),
    Zero,
}

fn any_bucket(word: i64) -> Option<BucketKey<'static>> {
    if word == 0 {
        return Some(BucketKey::Zero);
    }
    if crate::string::is_live_str_word(word) {
        return Some(BucketKey::Str(crate::string::olive_str_to_bytes(word)));
    }
    match word & crate::boxed::TAG_MASK {
        crate::boxed::TAG_INT | crate::boxed::TAG_BOOL => {
            return Some(BucketKey::Num(crate::NumericKey::Int((word >> 3) as i128)));
        }
        crate::boxed::TAG_NULL => return Some(BucketKey::Num(crate::NumericKey::Null)),
        _ => {}
    }
    if word & 7 != 0 || !crate::is_active_object(word) {
        return Some(BucketKey::Raw(word));
    }
    let kind = unsafe { *(word as *const i64) };
    if crate::is_kind(word, crate::KIND_BYTES) {
        return Some(BucketKey::Bytes(unsafe {
            (*(word as *const crate::bytes::OliveBytes)).as_slice()
        }));
    }
    if matches!(kind, crate::KIND_INT | crate::KIND_U64 | crate::KIND_FLOAT)
        && crate::is_kind(word, kind)
    {
        let bits = unsafe { &*(word as *const crate::boxed::OliveBoxed) }.bits;
        return crate::canonical_numeric(kind, bits).map(BucketKey::Num);
    }
    None
}

/// Descriptor-driven twin of `any_bucket`. Follows only structurally inert
/// tags; aggregates and `D_ANY` stay unknown so no equality path is skipped.
fn desc_bucket(word: i64, desc: *const u8, pos: usize) -> Option<BucketKey<'static>> {
    let mut p = pos;
    for _ in 0..64 {
        let tag = unsafe { byte(desc, p) };
        p += 1;
        match tag {
            D_STR => {
                return crate::string::is_live_str_word(word)
                    .then(|| BucketKey::Str(crate::string::olive_str_to_bytes(word)));
            }
            D_NULLABLE => {
                if word == 0 {
                    return Some(BucketKey::Zero);
                }
            }
            D_BACKREF => {
                let hi = unsafe { byte(desc, p) } as usize;
                let lo = unsafe { byte(desc, p + 1) } as usize;
                p = (hi << 8) | lo;
            }
            D_INT | D_FLOAT | D_BOOL | D_NULL | D_F32 | D_U64 | D_OBJ => {
                return Some(BucketKey::Raw(word));
            }
            _ => return None,
        }
    }
    None
}

fn bucket_indices(
    buckets: impl Iterator<Item = Option<BucketKey<'static>>>,
) -> (FxHashMap<BucketKey<'static>, Vec<usize>>, Vec<usize>) {
    let mut groups: FxHashMap<BucketKey<'static>, Vec<usize>> = FxHashMap::default();
    let mut unknown = Vec::new();
    for (index, bucket) in buckets.enumerate() {
        match bucket {
            Some(key) => groups.entry(key).or_default().push(index),
            None => unknown.push(index),
        }
    }
    (groups, unknown)
}

/// Ascending candidate indices without allocating or sorting. Both input
/// slices are pushed by `enumerate`, so each is already sorted and disjoint.
struct Merge<'a> {
    group: &'a [usize],
    unknown: &'a [usize],
    gi: usize,
    ui: usize,
}

impl Iterator for Merge<'_> {
    type Item = usize;

    fn next(&mut self) -> Option<usize> {
        match (self.group.get(self.gi), self.unknown.get(self.ui)) {
            (Some(&g), Some(&u)) => {
                debug_assert_ne!(g, u, "candidate group and unknown must be disjoint");
                if g < u {
                    self.gi += 1;
                    Some(g)
                } else {
                    self.ui += 1;
                    Some(u)
                }
            }
            (Some(&g), None) => {
                self.gi += 1;
                Some(g)
            }
            (None, Some(&u)) => {
                self.ui += 1;
                Some(u)
            }
            (None, None) => None,
        }
    }
}

enum Candidates<'a> {
    All(std::ops::Range<usize>),
    Merge(Merge<'a>),
}

impl Iterator for Candidates<'_> {
    type Item = usize;

    fn next(&mut self) -> Option<usize> {
        match self {
            Candidates::All(range) => range.next(),
            Candidates::Merge(merge) => merge.next(),
        }
    }
}

fn candidate_indices<'a>(
    key: Option<BucketKey<'a>>,
    groups: &'a FxHashMap<BucketKey<'a>, Vec<usize>>,
    unknown: &'a [usize],
    len: usize,
) -> Candidates<'a> {
    match key {
        Some(key) => {
            let empty: &[usize] = &[];
            let group = groups.get(&key).map(Vec::as_slice).unwrap_or(empty);
            Candidates::Merge(Merge {
                group,
                unknown,
                gi: 0,
                ui: 0,
            })
        }
        None => Candidates::All(0..len),
    }
}

/// Structural equality for two sets through mutual containment, or `None`
/// when either side is not a live set. Greedy first-match pairing is exact
/// for transitive equality, matching the typed set comparison.
pub(crate) fn eq_set_keys(a: i64, b: i64, visited: &mut FxHashSet<(i64, i64)>) -> Option<bool> {
    if a == b {
        return Some(true);
    }
    if a == 0 || b == 0 || a & 7 != 0 || b & 7 != 0 {
        return None;
    }
    if !crate::set::owns_set(a)
        || !crate::set::owns_set(b)
        || !crate::is_active_object(a)
        || !crate::is_active_object(b)
    {
        return None;
    }
    if unsafe { *(a as *const i64) } != crate::KIND_SET
        || unsafe { *(b as *const i64) } != crate::KIND_SET
    {
        return None;
    }
    let (aptr, alen, bptr, blen) = unsafe {
        let sa = &*(a as *const crate::OliveHashSet);
        let sb = &*(b as *const crate::OliveHashSet);
        (sa.ptr, sa.len, sb.ptr, sb.len)
    };
    if alen != blen {
        return Some(false);
    }
    visited.insert((a, b));
    let b_elems: Vec<i64> = (0..blen).map(|i| unsafe { *bptr.add(i) }).collect();
    let (groups, unknown) = bucket_indices(b_elems.iter().copied().map(any_bucket));
    let mut used = vec![false; blen];
    'outer: for i in 0..alen {
        let av = unsafe { *aptr.add(i) };
        for j in candidate_indices(any_bucket(av), &groups, &unknown, blen) {
            if !used[j] && eq_any_words(av, b_elems[j], visited) {
                used[j] = true;
                continue 'outer;
            }
        }
        return Some(false);
    }
    Some(true)
}

/// Structural equality for two dicts through mutual containment of entries,
/// or `None` when either side is not a live dict.
pub(crate) fn eq_dict_keys(a: i64, b: i64, visited: &mut FxHashSet<(i64, i64)>) -> Option<bool> {
    if a == b {
        return Some(true);
    }
    if a == 0 || b == 0 || a & 7 != 0 || b & 7 != 0 {
        return None;
    }
    if !crate::obj::owns_obj(a)
        || !crate::obj::owns_obj(b)
        || !crate::is_active_object(a)
        || !crate::is_active_object(b)
    {
        return None;
    }
    if unsafe { *(a as *const i64) } != crate::KIND_OBJ
        || unsafe { *(b as *const i64) } != crate::KIND_OBJ
    {
        return None;
    }
    let (amap, bmap) = unsafe {
        (
            &(*(a as *const crate::OliveObj)).fields,
            &(*(b as *const crate::OliveObj)).fields,
        )
    };
    if amap.len() != bmap.len() {
        return Some(false);
    }
    visited.insert((a, b));
    let b_entries: Vec<(i64, i64)> = bmap.iter().map(|(k, &v)| (k.0, v)).collect();
    let (groups, unknown) = bucket_indices(b_entries.iter().map(|&(k, _)| any_bucket(k)));
    let mut used = vec![false; b_entries.len()];
    'outer: for (ak, av) in amap.iter().map(|(k, &v)| (k.0, v)) {
        for j in candidate_indices(any_bucket(ak), &groups, &unknown, b_entries.len()) {
            let (bk, bv) = b_entries[j];
            if !used[j] && eq_any_words(ak, bk, visited) && eq_any_words(av, bv, visited) {
                used[j] = true;
                continue 'outer;
            }
        }
        return Some(false);
    }
    Some(true)
}

pub(crate) fn eq_val(
    a: i64,
    b: i64,
    desc: *const u8,
    pos: &mut usize,
    visited: &mut FxHashSet<(i64, i64)>,
) -> bool {
    if a == b {
        skip(desc, pos);
        return true;
    }
    if a != 0
        && b != 0
        && crate::is_active_object(a)
        && crate::is_active_object(b)
        && visited.contains(&(a, b))
    {
        skip(desc, pos);
        return true;
    }
    let tag = unsafe { byte(desc, *pos) };
    *pos += 1;
    match tag {
        D_STR => crate::olive_str_eq(a, b) != 0,
        D_NULLABLE => {
            if a == 0 || b == 0 {
                skip(desc, pos);
                a == b
            } else {
                eq_val(a, b, desc, pos, visited)
            }
        }
        D_ANY | D_BYTES => crate::olive_any_eq(a, b) != 0,
        D_LIST => eq_list(a, b, desc, pos, visited),
        D_SET => eq_set(a, b, desc, pos, visited),
        D_TUPLE => eq_tuple(a, b, desc, pos, visited),
        D_DICT => eq_dict(a, b, desc, pos, visited),
        D_STRUCT | D_STRUCT_SHARED => eq_struct(a, b, desc, pos, visited),
        D_ENUM => eq_enum(a, b, desc, pos, visited),
        D_BACKREF => {
            // Purely a descriptor-size bound for a recursive *type*
            // (`Node.next: Node`), not evidence the *values* cycle -- most
            // backref traversals are just a longer, still-finite chain,
            // so this must not mark `(a, b)` as already-equal. Real value
            // cycles are still caught: each aggregate helper inserts into
            // `visited` once it starts comparing that pair's fields.
            let hi = unsafe { byte(desc, *pos) } as usize;
            let lo = unsafe { byte(desc, *pos + 1) } as usize;
            *pos += 2;
            let mut target_pos = (hi << 8) | lo;
            eq_val(a, b, desc, &mut target_pos, visited)
        }
        // Scalars, PyObject, and the recursion-cut `D_OBJ` word compare raw;
        // the `a == b` shortcut above already covers the equal case, so
        // reaching here on a scalar tag means unequal.
        _ => false,
    }
}

fn eq_list(
    a: i64,
    b: i64,
    desc: *const u8,
    pos: &mut usize,
    visited: &mut FxHashSet<(i64, i64)>,
) -> bool {
    let inner_start = *pos;
    skip(desc, pos);
    let a_live = a != 0 && slot_is_live(a);
    let b_live = b != 0 && slot_is_live(b);
    if !a_live || !b_live {
        return a == b;
    }
    let (aptr, alen) = unsafe {
        let s = &*(a as *const StableVec);
        (s.ptr, s.len)
    };
    let (bptr, blen) = unsafe {
        let s = &*(b as *const StableVec);
        (s.ptr, s.len)
    };
    if alen != blen {
        return false;
    }
    visited.insert((a, b));
    let mut equal = true;
    for i in 0..alen {
        let av = unsafe { *aptr.add(i) };
        let bv = unsafe { *bptr.add(i) };
        let mut p = inner_start;
        if !eq_val(av, bv, desc, &mut p, visited) {
            equal = false;
        }
    }
    equal
}

fn eq_set(
    a: i64,
    b: i64,
    desc: *const u8,
    pos: &mut usize,
    visited: &mut FxHashSet<(i64, i64)>,
) -> bool {
    let inner_start = *pos;
    skip(desc, pos);
    let a_live = a != 0 && slot_is_live(a);
    let b_live = b != 0 && slot_is_live(b);
    if !a_live || !b_live {
        return a == b;
    }
    let (aptr, alen) = unsafe {
        let s = &*(a as *const OliveHashSet);
        (s.ptr, s.len)
    };
    let (bptr, blen) = unsafe {
        let s = &*(b as *const OliveHashSet);
        (s.ptr, s.len)
    };
    if alen != blen {
        return false;
    }
    visited.insert((a, b));
    let b_elems: Vec<i64> = (0..blen).map(|i| unsafe { *bptr.add(i) }).collect();
    let (groups, unknown) = bucket_indices(
        b_elems
            .iter()
            .copied()
            .map(|w| desc_bucket(w, desc, inner_start)),
    );
    let mut used = vec![false; blen];
    'outer: for i in 0..alen {
        let av = unsafe { *aptr.add(i) };
        for j in candidate_indices(desc_bucket(av, desc, inner_start), &groups, &unknown, blen) {
            if used[j] {
                continue;
            }
            let bv = b_elems[j];
            let mut p = inner_start;
            if eq_val(av, bv, desc, &mut p, visited) {
                used[j] = true;
                continue 'outer;
            }
        }
        return false;
    }
    true
}

fn eq_tuple(
    a: i64,
    b: i64,
    desc: *const u8,
    pos: &mut usize,
    visited: &mut FxHashSet<(i64, i64)>,
) -> bool {
    let n = unsafe { byte(desc, *pos) } as usize - 1;
    *pos += 1;
    let a_live = a != 0 && slot_is_live(a);
    let b_live = b != 0 && slot_is_live(b);
    if !a_live || !b_live {
        for _ in 0..n {
            skip(desc, pos);
        }
        return a == b;
    }
    let (aptr, alen) = unsafe {
        let s = &*(a as *const StableVec);
        (s.ptr, s.len)
    };
    let (bptr, blen) = unsafe {
        let s = &*(b as *const StableVec);
        (s.ptr, s.len)
    };
    visited.insert((a, b));
    let mut equal = true;
    for i in 0..n {
        let av = if i < alen { unsafe { *aptr.add(i) } } else { 0 };
        let bv = if i < blen { unsafe { *bptr.add(i) } } else { 0 };
        if !eq_val(av, bv, desc, pos, visited) {
            equal = false;
        }
    }
    equal
}

fn eq_dict(
    a: i64,
    b: i64,
    desc: *const u8,
    pos: &mut usize,
    visited: &mut FxHashSet<(i64, i64)>,
) -> bool {
    let key_start = *pos;
    skip(desc, pos);
    let val_start = *pos;
    skip(desc, pos);
    let a_live = a != 0 && slot_is_live(a);
    let b_live = b != 0 && slot_is_live(b);
    if !a_live || !b_live {
        return a == b;
    }
    let a_obj = unsafe { &*(a as *const OliveObj) };
    let b_obj = unsafe { &*(b as *const OliveObj) };
    if a_obj.fields.len() != b_obj.fields.len() {
        return false;
    }
    visited.insert((a, b));
    let b_entries: Vec<(i64, i64)> = b_obj.fields.iter().map(|(k, &v)| (k.0, v)).collect();
    let (groups, unknown) = bucket_indices(
        b_entries
            .iter()
            .map(|&(k, _)| desc_bucket(k, desc, key_start)),
    );
    let mut used = vec![false; b_entries.len()];
    'outer: for (ak, &av) in a_obj.fields.iter() {
        for j in candidate_indices(
            desc_bucket(ak.0, desc, key_start),
            &groups,
            &unknown,
            b_entries.len(),
        ) {
            if used[j] {
                continue;
            }
            let (bk, bv) = b_entries[j];
            let mut kp = key_start;
            if !eq_val(ak.0, bk, desc, &mut kp, visited) {
                continue;
            }
            let mut vp = val_start;
            if eq_val(av, bv, desc, &mut vp, visited) {
                used[j] = true;
                continue 'outer;
            }
        }
        return false;
    }
    true
}

fn eq_struct(
    a: i64,
    b: i64,
    desc: *const u8,
    pos: &mut usize,
    visited: &mut FxHashSet<(i64, i64)>,
) -> bool {
    skip_lp(desc, pos);
    let n = unsafe { byte(desc, *pos) } as usize - 13;
    *pos += 1;
    let a_live = a != 0 && slot_is_live(a);
    let b_live = b != 0 && slot_is_live(b);
    if !a_live || !b_live {
        for _ in 0..n {
            skip_lp(desc, pos);
            skip(desc, pos);
        }
        return a == b;
    }
    let a_n = unsafe { *(a as *const i64) };
    let b_n = unsafe { *(b as *const i64) };
    visited.insert((a, b));
    let mut equal = true;
    for i in 0..n {
        skip_lp(desc, pos);
        let af = if (i as i64) < a_n {
            unsafe { *((a + 8 + 8 * i as i64) as *const i64) }
        } else {
            0
        };
        let bf = if (i as i64) < b_n {
            unsafe { *((b + 8 + 8 * i as i64) as *const i64) }
        } else {
            0
        };
        if !eq_val(af, bf, desc, pos, visited) {
            equal = false;
        }
    }
    equal
}

fn eq_enum(
    a: i64,
    b: i64,
    desc: *const u8,
    pos: &mut usize,
    visited: &mut FxHashSet<(i64, i64)>,
) -> bool {
    skip_lp(desc, pos);
    let n = unsafe { byte(desc, *pos) } as usize - 13;
    *pos += 1;
    let a_live = a != 0 && slot_is_live(a);
    let b_live = b != 0 && slot_is_live(b);
    if !a_live || !b_live {
        for _ in 0..n {
            skip_lp(desc, pos);
            let np = unsafe { byte(desc, *pos) } as usize - 13;
            *pos += 1;
            for _ in 0..np {
                skip(desc, pos);
            }
        }
        return a == b;
    }
    let (a_tag, a_pptr, a_plen) = unsafe {
        let e = &*(a as *const OliveEnum);
        (e.tag as usize, e.payload_ptr, e.payload_len)
    };
    let (b_tag, b_pptr, b_plen) = unsafe {
        let e = &*(b as *const OliveEnum);
        (e.tag as usize, e.payload_ptr, e.payload_len)
    };
    visited.insert((a, b));
    let tags_match = a_tag == b_tag;
    let mut payload_equal = true;
    for i in 0..n {
        skip_lp(desc, pos);
        let np = unsafe { byte(desc, *pos) } as usize - 13;
        *pos += 1;
        for j in 0..np {
            if i == a_tag && tags_match && j < a_plen && j < b_plen {
                let av = unsafe { *a_pptr.add(j) };
                let bv = unsafe { *b_pptr.add(j) };
                if !eq_val(av, bv, desc, pos, visited) {
                    payload_equal = false;
                }
            } else {
                skip(desc, pos);
            }
        }
    }
    tags_match && payload_equal
}

#[cfg(test)]
mod bucket_tests {
    use super::*;

    fn set_from(words: &[i64]) -> i64 {
        let ptr = crate::set::olive_set_new(words.len() as i64);
        for &word in words {
            let key = if (0..16).contains(&word) {
                crate::boxed::olive_box_int(word)
            } else {
                word
            };
            crate::set::olive_set_add(ptr, key);
        }
        ptr
    }

    #[test]
    fn any_bucket_separates_proven_leaf_kinds() {
        let int = crate::boxed::olive_box_int(7);
        let float = crate::boxed::olive_box_float(7.0);
        let string = crate::olive_str_internal("7");
        assert_eq!(any_bucket(int), any_bucket(float));
        assert_ne!(any_bucket(int), any_bucket(string));
        assert_eq!(any_bucket(int), any_bucket(crate::boxed::olive_box_int(7)));
        assert_eq!(
            any_bucket(string),
            any_bucket(crate::olive_str_internal("7"))
        );
        assert!(any_bucket(crate::list::olive_list_new(0)).is_none());
    }

    #[test]
    fn reversed_scalar_sets_still_compare_equal() {
        let a = set_from(&[1, 2, 3, 4]);
        let b = set_from(&[4, 3, 2, 1]);
        let mut visited = FxHashSet::default();
        assert_eq!(eq_set_keys(a, b, &mut visited), Some(true));
        crate::olive_free_any(a);
    }

    #[test]
    fn distinct_string_pointers_compare_equal() {
        let sa = crate::olive_str_internal("same");
        let sb = crate::olive_str_internal("same");
        assert_ne!(sa, sb);
        let a = set_from(&[sa]);
        let b = set_from(&[sb]);
        let mut visited = FxHashSet::default();
        assert_eq!(eq_set_keys(a, b, &mut visited), Some(true));
        crate::olive_free_any(a);
    }

    #[test]
    fn typed_reversed_int_set_compares_equal() {
        let descriptor = [D_SET, crate::format::D_INT];
        let desc = descriptor.as_ptr() as i64;
        let a = set_from(&[1, 2, 3, 4]);
        let b = set_from(&[4, 3, 2, 1]);
        assert_eq!(olive_eq_typed(a, b, desc), 1);
        crate::olive_free_any(a);
    }

    #[test]
    fn typed_aggregate_keys_stay_unknown() {
        let tuple_desc = [crate::format::D_TUPLE as u64, D_INT as u64, D_INT as u64];
        assert!(desc_bucket(0, tuple_desc.as_ptr() as *const u8, 0).is_none());
        let scalar_desc = [D_INT as u64];
        assert_eq!(
            desc_bucket(0, scalar_desc.as_ptr() as *const u8, 0),
            Some(BucketKey::Raw(0))
        );
    }

    #[test]
    fn bucket_candidates_keep_original_order() {
        let (groups, unknown) =
            bucket_indices([Some(BucketKey::Raw(1)), None, Some(BucketKey::Raw(2))].into_iter());
        let candidates: Vec<usize> =
            candidate_indices(Some(BucketKey::Raw(1)), &groups, &unknown, 3).collect();
        assert_eq!(candidates, vec![0, 1]);
        let all: Vec<usize> = candidate_indices(None, &groups, &unknown, 3).collect();
        assert_eq!(all, vec![0, 1, 2]);

        let (mixed_groups, mixed_unknown) =
            bucket_indices([None, None, Some(BucketKey::Raw(7))].into_iter());
        let merged: Vec<usize> =
            candidate_indices(Some(BucketKey::Raw(7)), &mixed_groups, &mixed_unknown, 3).collect();
        assert_eq!(merged, vec![0, 1, 2]);

        let (dense_groups, dense_unknown) = bucket_indices(
            [
                None,
                Some(BucketKey::Raw(9)),
                None,
                Some(BucketKey::Raw(9)),
                None,
            ]
            .into_iter(),
        );
        let dense: Vec<usize> =
            candidate_indices(Some(BucketKey::Raw(9)), &dense_groups, &dense_unknown, 5).collect();
        assert_eq!(dense, vec![0, 1, 2, 3, 4]);
    }
}
