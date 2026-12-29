use super::*;

fn child() -> Arc<PidNamespace> {
    PidNamespace::new_child(&PidNamespace::initial(), UserNamespace::initial()).unwrap()
}

#[test]
fn the_machines_namespace_numbers_everything_by_its_koid() {
    let init = PidNamespace::initial();
    assert_eq!(init.number_of(1234), Some(1234));
    assert_eq!(init.koid_of(77), Some(77));
    assert!(init.attach(5000, true).is_ok());
}

#[test]
fn the_first_process_of_a_new_namespace_is_its_init_and_number_one() {
    let ns = child();
    ns.attach(9001, true).unwrap();
    ns.attach(9002, false).unwrap();
    ns.attach(9003, true).unwrap();
    assert_eq!(ns.init(), Some(9001));
    assert_eq!(ns.number_of(9001), Some(1));
    assert_eq!(ns.number_of(9002), Some(2));
    assert_eq!(ns.koid_of(3), Some(9003));
    assert_eq!(ns.number_of(42), None, "a process outside it has no number");
    ns.detach(9002);
    assert_eq!(ns.koid_of(2), None);
    ns.attach(9004, true).unwrap();
    assert_eq!(
        ns.number_of(9004),
        Some(4),
        "a number is not handed out again soon"
    );
}

#[test]
fn a_nested_namespace_numbers_its_processes_in_every_one_above() {
    let outer = child();
    outer.attach(100, true).unwrap();
    let inner = PidNamespace::new_child(&outer, UserNamespace::initial()).unwrap();
    inner.attach(200, true).unwrap();
    assert_eq!(inner.number_of(200), Some(1));
    assert_eq!(outer.number_of(200), Some(2));
    assert_eq!(
        inner.number_of(100),
        None,
        "the parent namespace's init is not seen"
    );
    assert!(outer.is_ancestor_of(&inner) && !inner.is_ancestor_of(&outer));
    let n = outer.number_of(200).unwrap();
    inner.detach(200);
    assert_eq!(outer.koid_of(n), None, "the number is free again");
    assert_eq!(outer.number_of(200), Some(n), "still answered for a wait");
}

#[test]
fn a_namespace_whose_init_died_takes_no_one_new() {
    let ns = child();
    ns.attach(1, true).unwrap();
    ns.mark_dying();
    assert_eq!(ns.attach(2, true), Err(LxError::ENOMEM));
    let inner_parent = child();
    inner_parent.attach(10, true).unwrap();
    let inner = PidNamespace::new_child(&inner_parent, UserNamespace::initial()).unwrap();
    inner_parent.mark_dying();
    assert_eq!(inner.attach(11, true), Err(LxError::ENOMEM));
    assert_eq!(inner.number_of(11), None, "nothing kept from a refused one");
}

#[test]
fn nesting_stops_at_thirty_two_levels() {
    let mut ns = PidNamespace::initial();
    for _ in 0..MAX_LEVEL {
        ns = PidNamespace::new_child(&ns, UserNamespace::initial()).unwrap();
    }
    assert_eq!(
        PidNamespace::new_child(&ns, UserNamespace::initial()).err(),
        Some(LxError::ENOSPC)
    );
}

#[test]
fn the_last_number_handed_out_stays_after_its_task_is_reaped() {
    // `/proc/loadavg`'s last field, read inside the namespace: kselftest
    // proc-loadavg-001 forks, reaps, and expects the reaped child's pid.
    let ns = child();
    assert_eq!(ns.last_number(), Some(0));
    ns.attach(9101, true).unwrap();
    assert_eq!(ns.last_number(), Some(1));
    ns.attach(9102, true).unwrap();
    ns.detach(9102);
    assert_eq!(ns.last_number(), Some(2));
    assert_eq!(PidNamespace::initial().last_number(), None);
}
