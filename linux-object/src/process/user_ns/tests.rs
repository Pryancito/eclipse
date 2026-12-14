use super::*;

fn child(owner: u32) -> Arc<UserNamespace> {
    UserNamespace::new_child(&UserNamespace::initial(), owner, owner).unwrap()
}

#[test]
fn the_initial_namespace_maps_every_id_to_itself() {
    let init = UserNamespace::initial();
    assert_eq!(init.down(IdKind::Uid, 1000), Some(1000));
    assert_eq!(init.up(IdKind::Gid, 0), Some(0));
    assert_eq!(init.down(IdKind::Uid, u32::MAX), None);
    assert!(init.may_setgroups());
    assert_eq!(
        init.map_text(IdKind::Uid, &init),
        "         0          0 4294967295\n"
    );
}

#[test]
fn before_its_map_is_written_every_id_is_the_overflow_id() {
    let ns = child(1000);
    assert_eq!(ns.up_or_overflow(IdKind::Uid, 1000), OVERFLOW_ID);
    assert_eq!(ns.down(IdKind::Uid, 0), None);
    assert_eq!(ns.map_text(IdKind::Uid, &ns), "");
}

#[test]
fn the_owner_maps_its_own_uid_without_any_capability_over_the_parent() {
    let ns = child(1000);
    ns.write_map(IdKind::Uid, "0 1000 1\n", &ns, (1000, 1000), false, true)
        .unwrap();
    assert_eq!(ns.down(IdKind::Uid, 0), Some(1000));
    assert_eq!(ns.up(IdKind::Uid, 1000), Some(0));
    assert_eq!(ns.up_or_overflow(IdKind::Uid, 0), OVERFLOW_ID);
    // Read from inside: the lower ids are the parent's.
    assert_eq!(
        ns.map_text(IdKind::Uid, &ns),
        "         0       1000          1\n"
    );
    // Written once.
    assert_eq!(
        ns.write_map(IdKind::Uid, "0 1000 1", &ns, (1000, 1000), true, true),
        Err(LxError::EPERM)
    );
}

#[test]
fn without_the_capability_another_uid_or_a_wider_map_is_refused() {
    let ns = child(1000);
    let try_map = |text| ns.write_map(IdKind::Uid, text, &ns, (1000, 1000), false, true);
    assert_eq!(try_map("0 0 1"), Err(LxError::EPERM));
    assert_eq!(try_map("0 1000 2"), Err(LxError::EPERM));
    // Someone else's namespace, even with the right one id.
    let other = child(1001);
    assert_eq!(
        other.write_map(IdKind::Uid, "0 1000 1", &other, (1000, 1000), false, true),
        Err(LxError::EPERM)
    );
    // Root over the parent may map what it likes.
    let ns = child(0);
    ns.write_map(IdKind::Uid, "0 100000 65536", &ns, (0, 0), true, true)
        .unwrap();
    assert_eq!(ns.down(IdKind::Uid, 65535), Some(165_535));
}

#[test]
fn the_owners_gid_maps_only_once_setgroups_says_deny() {
    let ns = child(1000);
    assert_eq!(
        ns.write_map(IdKind::Gid, "0 1000 1", &ns, (1000, 1000), false, true),
        Err(LxError::EPERM)
    );
    assert_eq!(ns.setgroups_text(), "allow\n");
    ns.write_setgroups("deny\n").unwrap();
    assert_eq!(ns.write_setgroups("allow"), Err(LxError::EPERM));
    ns.write_map(IdKind::Gid, "0 1000 1", &ns, (1000, 1000), false, true)
        .unwrap();
    assert!(!ns.may_setgroups());
    // A namespace made under one that denies denies too.
    let nested = UserNamespace::new_child(&ns, 1000, 1000).unwrap();
    assert_eq!(nested.setgroups_text(), "deny\n");
}

#[test]
fn setgroups_cannot_be_denied_once_the_gid_map_is_written() {
    let ns = child(0);
    ns.write_map(IdKind::Gid, "0 0 10", &ns, (0, 0), true, true)
        .unwrap();
    assert!(ns.may_setgroups());
    assert_eq!(ns.write_setgroups("deny"), Err(LxError::EPERM));
}

#[test]
fn bubblewraps_two_levels_map_the_sandbox_uid_back_to_the_real_one() {
    // ns1: real uid 1000 is root there (for devpts); ns2: back to 1000.
    let ns1 = child(1000);
    ns1.write_map(IdKind::Uid, "0 1000 1", &ns1, (1000, 1000), false, true)
        .unwrap();
    let ns2 = UserNamespace::new_child(&ns1, 1000, 1000).unwrap();
    ns2.write_map(IdKind::Uid, "1000 0 1", &ns2, (1000, 1000), false, true)
        .unwrap();
    assert_eq!(ns2.down(IdKind::Uid, 1000), Some(1000));
    assert_eq!(ns2.up(IdKind::Uid, 1000), Some(1000));
    // As ns2 reads it: lower in ns1's numbers; as the machine reads it: kernel ids.
    assert_eq!(
        ns2.map_text(IdKind::Uid, &ns2),
        "      1000          0          1\n"
    );
    assert_eq!(
        ns2.map_text(IdKind::Uid, &UserNamespace::initial()),
        "      1000       1000          1\n"
    );
    // A lower id the parent does not map cannot be used.
    let ns3 = UserNamespace::new_child(&ns1, 1000, 1000).unwrap();
    assert_eq!(
        ns3.write_map(IdKind::Uid, "0 5 1", &ns3, (1000, 1000), true, true),
        Err(LxError::EPERM)
    );
}

#[test]
fn a_writer_needs_cap_sys_admin_over_the_namespace_and_to_be_in_it_or_its_parent() {
    let ns = child(1000);
    assert_eq!(
        ns.write_map(IdKind::Uid, "0 1000 1", &ns, (1000, 1000), false, false),
        Err(LxError::EPERM)
    );
    let stranger = child(1000);
    let inner = UserNamespace::new_child(&stranger, 1000, 1000).unwrap();
    assert_eq!(
        ns.write_map(IdKind::Uid, "0 1000 1", &inner, (1000, 1000), true, true),
        Err(LxError::EPERM)
    );
}

#[test]
fn capabilities_count_in_ones_own_namespace_and_the_ones_under_it() {
    let init = UserNamespace::initial();
    let ns = child(1000);
    // Root of the machine holds them everywhere; nobody else without them.
    assert!(ns.grants(&init, 0, true));
    assert!(init.grants(&init, 0, true));
    assert!(!init.grants(&init, 1000, false));
    // The owner holds every capability in the namespace it made...
    assert!(ns.grants(&init, 1000, false));
    assert!(!ns.grants(&init, 1001, false));
    // ...and the process inside holds them there, never over the machine.
    assert!(ns.grants(&ns, 1000, true));
    assert!(!init.grants(&ns, 0, true));
    let sibling = child(1000);
    assert!(!sibling.grants(&ns, 1000, true));
    let nested = UserNamespace::new_child(&ns, 1000, 1000).unwrap();
    assert!(nested.grants(&ns, 1000, true));
    assert!(ns.is_ancestor_of(&nested) && !nested.is_ancestor_of(&ns));
}

#[test]
fn maps_are_checked_line_by_line() {
    assert_eq!(parse_map("0 1000 1\n1 2000 5\n").unwrap().len(), 2);
    for bad in [
        "",
        "0 1000",
        "0 1000 0",
        "0 1000 1 7",
        "x 1 1",
        "0 1000 2\n1 3000 1",
        "4294967295 0 1",
    ] {
        assert_eq!(parse_map(bad), Err(LxError::EINVAL), "{:?}", bad);
    }
    let many: String = (0..=MAX_EXTENTS as u32)
        .map(|i| alloc::format!("{} {} 1\n", i, i))
        .collect();
    assert_eq!(parse_map(&many), Err(LxError::EINVAL));
}

#[test]
fn nesting_stops_at_thirty_two_levels() {
    let mut ns = UserNamespace::initial();
    for _ in 0..MAX_DEPTH {
        ns = UserNamespace::new_child(&ns, 0, 0).unwrap();
    }
    assert_eq!(
        UserNamespace::new_child(&ns, 0, 0).err(),
        Some(LxError::EUSERS)
    );
}
