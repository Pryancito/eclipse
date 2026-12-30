use super::*;
use zircon_object::object::KObjectBase;

/// A pooled number some task wears, as a group leader's is.
fn leader() -> KObjectBase {
    KObjectBase::with_name_pooled("leader")
}

#[test]
fn a_reaped_leader_leaves_its_number_to_the_members_of_its_group() {
    let lead = leader();
    let pgid = lead.id;
    let member = GroupHold::default();
    member.set(pgid, pgid);
    assert_eq!(member.held(), [pgid, pgid]);
    // The leader is reaped: its object lets the number go, the group does not.
    lead.release_pooled_id();
    assert!(
        pid_numbers::is_held(pgid),
        "still the group's and the session's"
    );
    // The member moves to a group of its own: the session still has it.
    let own = leader();
    member.set(own.id, pgid);
    assert!(pid_numbers::is_held(pgid));
    member.release();
    assert!(!pid_numbers::is_held(pgid), "nobody has it any more");
    assert!(own.wears_pooled_id());
}

#[test]
fn a_number_the_pool_does_not_hold_is_not_kept() {
    // init's (a fixed id) and one nobody wears.
    let hold = GroupHold::default();
    hold.set(1, 1);
    assert_eq!(hold.held(), [0, 0]);
}

#[test]
fn the_drop_of_a_process_nobody_reaped_lets_its_holds_go() {
    let lead = leader();
    let pgid = lead.id;
    let member = GroupHold::default();
    member.set(pgid, 0);
    lead.release_pooled_id();
    assert!(pid_numbers::is_held(pgid));
    drop(member);
    assert!(!pid_numbers::is_held(pgid));
}
