use super::olive_obj_update_typed;
use crate::format::{D_DICT, D_INT, D_LIST, D_STR};
use crate::free_typed::olive_free_typed;
use crate::hash_typed::{olive_obj_get_typed as typed_get, olive_obj_set_typed};
use crate::list::{list_from_vec, olive_list_get};
use crate::obj::olive_obj_new;

#[test]
fn update_releases_displaced_list_and_preserves_source() {
    let descriptor = [D_DICT, D_INT, D_LIST, D_INT];
    let desc = descriptor.as_ptr() as i64;
    let target = olive_obj_new();
    let source = olive_obj_new();
    let old = list_from_vec(vec![7]);
    let replacement = list_from_vec(vec![9]);
    let key_desc = [D_INT as u64];
    let kd = key_desc.as_ptr() as i64;
    olive_obj_set_typed(target, 2, old, kd);
    olive_obj_set_typed(source, 2, replacement, kd);

    olive_obj_update_typed(target, source, desc);

    let old_released = !crate::slab::slot_is_live(old);
    let copied = typed_get(target, 2, kd);
    assert_ne!(copied, replacement);
    assert_eq!(olive_list_get(copied, 0), 9);
    assert_eq!(olive_list_get(replacement, 0), 9);
    olive_free_typed(target, desc);
    olive_free_typed(source, desc);
    if !old_released {
        olive_free_typed(old, descriptor[2..].as_ptr() as i64);
    }
    assert!(old_released, "update must release the displaced owned list");
}

#[test]
fn self_update_releases_displaced_strings() {
    let descriptor = [D_DICT, D_INT, D_STR];
    let desc = descriptor.as_ptr() as i64;
    let target = olive_obj_new();
    let old = crate::olive_str_internal("original");
    let generation = crate::string_slab::olive_str_gen_of(old);
    let key_desc = [D_INT as u64];
    let kd = key_desc.as_ptr() as i64;
    olive_obj_set_typed(target, 2, old, kd);

    olive_obj_update_typed(target, target, desc);

    let old_released = crate::string_slab::olive_str_gen_stale(old, generation) == 1;
    assert_eq!(
        crate::olive_str_from_ptr(typed_get(target, 2, kd)),
        "original"
    );
    olive_free_typed(target, desc);
    if !old_released {
        crate::olive_free_str(old);
    }
    assert!(old_released, "self-update must release replaced strings");
}
