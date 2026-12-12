//! The bound-name cap is per user, and `bind` checks and takes a name in
//! one step. There was one cap of 1024 names for the whole machine, so one
//! user could make every later `bind` anybody made fail; and `sys_bind`
//! checked "not bound yet", registered and recorded the path as three
//! steps, so two threads binding one socket both took a name.

extern crate std;

use super::registry::REGISTRY;
use super::*;

fn name(tag: &str, uid: u32, i: usize) -> String {
    alloc::format!("\0registry-test/{}/{}/{}", tag, uid, i)
}

fn user(uid: u32) -> BindOwner {
    BindOwner {
        uid,
        privileged: false,
    }
}

#[test]
fn one_user_at_its_cap_leaves_the_others_their_names() {
    let (greedy, other) = (40_001, 40_002);
    let mut held = Vec::new();
    for i in 0..MAX_BOUND_PER_UID {
        let s = UnixSocketState::new();
        s.bind_path(name("cap", greedy, i), user(greedy)).unwrap();
        held.push(s);
    }
    let s = UnixSocketState::new();
    assert!(matches!(
        s.bind_path(name("cap", greedy, MAX_BOUND_PER_UID), user(greedy)),
        Err(LxError::ENOMEM)
    ));
    assert!(s.bound_path().is_empty(), "a refused bind records nothing");
    // Somebody else's bind is none of that user's business.
    let o = UnixSocketState::new();
    o.bind_path(name("cap", other, 0), user(other)).unwrap();
    assert!(UnixSocketState::lookup(&name("cap", other, 0)).is_some());
    // CAP_SYS_ADMIN has the larger cap.
    let admin = BindOwner {
        uid: greedy,
        privileged: true,
    };
    let p = UnixSocketState::new();
    p.bind_path(name("cap-admin", greedy, 0), admin).unwrap();
    // One count per user: the admin's name is one of greedy's too.
    assert_eq!(REGISTRY.lock().held_by(greedy), MAX_BOUND_PER_UID + 1);
    drop(p);
    // A socket that goes gives its name, and its place, back.
    drop(held.pop());
    s.bind_path(name("cap", greedy, MAX_BOUND_PER_UID), user(greedy))
        .unwrap();
    assert_eq!(REGISTRY.lock().held_by(greedy), MAX_BOUND_PER_UID);
    drop((held, s));
    assert_eq!(REGISTRY.lock().held_by(greedy), 0);
}

#[test]
fn binding_a_bound_socket_again_takes_no_second_name() {
    let uid = 40_003;
    let s = UnixSocketState::new();
    s.bind_path(name("twice", uid, 0), user(uid)).unwrap();
    assert!(matches!(
        s.bind_path(name("twice", uid, 1), user(uid)),
        Err(LxError::EINVAL)
    ));
    assert!(UnixSocketState::lookup(&name("twice", uid, 1)).is_none());
    assert_eq!(REGISTRY.lock().held_by(uid), 1);
    assert_eq!(s.bound_path(), name("twice", uid, 0));
}

#[test]
fn a_name_another_live_socket_holds_is_eaddrinuse() {
    let uid = 40_004;
    let a = UnixSocketState::new();
    a.bind_path(name("inuse", uid, 0), user(uid)).unwrap();
    let b = UnixSocketState::new();
    assert!(matches!(
        b.bind_path(name("inuse", uid, 0), user(uid)),
        Err(LxError::EADDRINUSE)
    ));
    assert!(b.bound_path().is_empty());
    drop(a);
    b.bind_path(name("inuse", uid, 0), user(uid)).unwrap();
    assert_eq!(REGISTRY.lock().held_by(uid), 1);
}

#[test]
fn concurrent_binds_of_one_socket_take_exactly_one_name() {
    let uid = 40_005;
    for round in 0..20 {
        let s = UnixSocketState::new();
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let s = s.clone();
                std::thread::spawn(move || {
                    s.bind_path(name("race", uid, round * 8 + t), user(uid))
                        .is_ok()
                })
            })
            .collect();
        let won = threads
            .into_iter()
            .map(|t| t.join().unwrap())
            .filter(|ok| *ok)
            .count();
        assert_eq!(won, 1, "round {}", round);
        assert_eq!(REGISTRY.lock().held_by(uid), 1, "round {}", round);
        let bound = (0..8)
            .filter(|t| UnixSocketState::lookup(&name("race", uid, round * 8 + t)).is_some())
            .count();
        assert_eq!(bound, 1, "round {}", round);
        drop(s);
        assert_eq!(REGISTRY.lock().held_by(uid), 0);
    }
}

/// Lookups do not sweep the table (every `connect` made several, each a
/// walk of every bound name); dead names never answer one, a bind over a
/// dead name takes it, a cap full of dead names is swept before `ENOMEM`,
/// and the dead never pile up past twice the live ones.
#[test]
fn dead_names_are_swept_by_binds_amortised_and_never_answer() {
    use super::registry::Registry;
    let uid = 40_006;
    let mut reg = Registry::default();
    let live = UnixSocketState::new();
    reg.insert(name("sweep", uid, 0), &live, user(uid)).unwrap();
    // Names whose sockets went without unbinding: the table's own view.
    for i in 1..=10 {
        let gone = UnixSocketState::new();
        reg.insert(name("sweep", uid, i), &gone, user(uid)).unwrap();
    }
    assert!(reg.get(&name("sweep", uid, 0)).is_some());
    assert!(
        reg.get(&name("sweep", uid, 1)).is_none(),
        "a dead name answers nothing"
    );
    assert_eq!(reg.len(), 11, "a lookup sweeps nothing");
    // A bind over a dead name takes it, and the count stays right.
    let again = UnixSocketState::new();
    reg.insert(name("sweep", uid, 1), &again, user(uid))
        .unwrap();
    assert_eq!(reg.held_by(uid), 11);
    // Many binds of sockets that die: the table stays bounded.
    for i in 100..2_100 {
        let gone = UnixSocketState::new();
        reg.insert(name("sweep", uid, i), &gone, user(uid)).unwrap();
        assert!(reg.len() <= 2 * 64 + 2, "the dead piled up: {}", reg.len());
    }
    // A cap of dead names is swept before the bind is refused.
    let mut reg = Registry::default();
    for i in 0..MAX_BOUND_PER_UID {
        let gone = UnixSocketState::new();
        reg.insert(name("capsweep", uid, i), &gone, user(uid))
            .unwrap();
    }
    let s = UnixSocketState::new();
    reg.insert(name("capsweep", uid, MAX_BOUND_PER_UID), &s, user(uid))
        .unwrap();
    assert_eq!(reg.held_by(uid), 1);
}
