use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

#[test]
fn global_list_free_vs_gil_held_container_free_do_not_deadlock() {
    let _guard = crate::python::python_coerce::pyobject_slab_test_lock();
    assert!(is_python_available());

    let py = with_gil(|| unsafe { olive_py_wrap_owned(PY_LONG_FROM_LONG(7)) });
    let list = crate::slab::with_escape_arena(|| crate::list::list_from_vec(vec![py as i64]));
    assert_eq!(crate::slab::slab_membership(list), Some(true));

    let (gil_tx, gil_rx) = mpsc::channel();
    let (arena_tx, arena_rx) = mpsc::channel();
    let (enter_tx, enter_rx) = mpsc::channel();
    let fired = AtomicBool::new(false);
    crate::slab::set_arena_locked_hook(Box::new(move || {
        if !fired.swap(true, Ordering::SeqCst) {
            let _ = arena_tx.send(());
            let _ = enter_rx.recv_timeout(Duration::from_secs(5));
        }
    }));

    let (done_tx, done_rx) = mpsc::channel();
    let done_a = done_tx.clone();
    let t1 = thread::spawn(move || {
        let _ = gil_rx.recv_timeout(Duration::from_secs(5));
        crate::olive_free_list(list);
        done_a.send(1).unwrap();
    });
    let done_b = done_tx.clone();
    let t2 = thread::spawn(move || {
        with_gil(|| {
            let _ = gil_tx.send(());
            let _ = arena_rx.recv_timeout(Duration::from_secs(5));
            let _ = enter_tx.send(());
            let other = crate::slab::with_escape_arena(|| crate::olive_list_new(0));
            crate::olive_free_list(other);
        });
        done_b.send(2).unwrap();
    });

    for _ in 0..2 {
        match done_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => {
                crate::slab::clear_arena_locked_hook();
                panic!("GLOBAL_SLABS and GIL deadlocked via container frees");
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    crate::slab::clear_arena_locked_hook();
    let _ = t1.join();
    let _ = t2.join();
}

#[test]
fn global_dict_free_vs_gil_held_container_free_do_not_deadlock() {
    let _guard = crate::python::python_coerce::pyobject_slab_test_lock();
    assert!(is_python_available());

    let py = with_gil(|| unsafe { olive_py_wrap_owned(PY_LONG_FROM_LONG(8)) });
    let dict = crate::slab::with_escape_arena(|| {
        let obj = crate::olive_obj_new();
        let key = crate::olive_str_internal("k");
        crate::olive_obj_set(obj, key, py as i64);
        obj
    });
    assert_eq!(crate::slab::slab_membership(dict), Some(true));

    let (a_tx, a_rx) = mpsc::channel();
    let (b_tx, b_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();

    let done_a = done_tx.clone();
    let t1 = thread::spawn(move || {
        let _ = b_rx.recv_timeout(Duration::from_secs(5));
        a_tx.send(()).unwrap();
        crate::olive_free_obj(dict);
        done_a.send(1).unwrap();
    });
    let done_b = done_tx.clone();
    let t2 = thread::spawn(move || {
        with_gil(|| {
            b_tx.send(()).unwrap();
            let _ = a_rx.recv_timeout(Duration::from_secs(5));
            let other = crate::slab::with_escape_arena(|| crate::olive_list_new(0));
            crate::olive_free_list(other);
        });
        done_b.send(2).unwrap();
    });

    for _ in 0..2 {
        match done_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => panic!("global dict free deadlocked"),
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    let _ = t1.join();
    let _ = t2.join();
}

#[test]
fn global_set_free_vs_gil_held_container_free_do_not_deadlock() {
    let _guard = crate::python::python_coerce::pyobject_slab_test_lock();
    assert!(is_python_available());

    let py = with_gil(|| unsafe { olive_py_wrap_owned(PY_LONG_FROM_LONG(9)) });
    let set = crate::slab::with_escape_arena(|| {
        let set = crate::set::olive_set_new(1);
        crate::set::olive_set_add(set, py as i64);
        set
    });
    assert_eq!(crate::slab::slab_membership(set), Some(true));

    let (a_tx, a_rx) = mpsc::channel();
    let (b_tx, b_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();

    let done_a = done_tx.clone();
    let t1 = thread::spawn(move || {
        let _ = b_rx.recv_timeout(Duration::from_secs(5));
        a_tx.send(()).unwrap();
        crate::set::olive_free_set(set);
        done_a.send(1).unwrap();
    });
    let done_b = done_tx.clone();
    let t2 = thread::spawn(move || {
        with_gil(|| {
            b_tx.send(()).unwrap();
            let _ = a_rx.recv_timeout(Duration::from_secs(5));
            let other = crate::slab::with_escape_arena(|| crate::olive_list_new(0));
            crate::olive_free_list(other);
        });
        done_b.send(2).unwrap();
    });

    for _ in 0..2 {
        match done_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => panic!("global set free deadlocked"),
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    let _ = t1.join();
    let _ = t2.join();
}

#[test]
fn global_set_freed_through_list_entry_releases_slot() {
    let set = crate::slab::with_escape_arena(|| {
        let set = crate::set::olive_set_new(1);
        crate::set::olive_set_add(set, crate::boxed::olive_box_int(7));
        set
    });
    assert_eq!(crate::slab::slab_membership(set), Some(true));
    crate::olive_free_list(set);
    assert!(!crate::slab::slot_is_live(set));
}
