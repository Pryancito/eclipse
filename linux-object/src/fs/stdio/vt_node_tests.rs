//! The VT nodes as inodes (`/dev/ttyN`, `/dev/tty0`), and the helpers the
//! rest of the kernel reaches the active VT through: its foreground process
//! group and its termios.
//!
//! The active VT is 0 here (no `graphic` feature), which the keyboard tests
//! also use, so everything that names the active VT takes `vt_test_lock` and
//! puts back what it found. The per-VT cases use VT 6, which no other module
//! of these tests owns but ctty's, which takes the same lock.

use super::vt_test_sync::vt_test_lock;
use super::*;

/// The graphics VT (`tty7`): no other test module uses it.
const VT: usize = 6;

/// The active VT's foreground group, put back when the test ends.
struct KeepPgrp(i32);
impl Drop for KeepPgrp {
    fn drop(&mut self) {
        set_foreground_pgrp(self.0);
    }
}

/// The active VT's termios, put back when the test ends.
struct KeepTermios(Termios);
impl Drop for KeepTermios {
    fn drop(&mut self) {
        set_active_vt_termios(self.0);
    }
}

#[test]
fn the_foreground_group_helpers_name_the_active_vt_and_no_other() {
    let _g = vt_test_lock();
    let _keep = KeepPgrp(get_foreground_pgrp());
    let other_before = vt_foreground_pgrp(VT);

    set_foreground_pgrp(4242);
    assert_eq!(get_foreground_pgrp(), 4242);
    assert_eq!(
        vt_foreground_pgrp(console::active_vt()),
        4242,
        "the active VT is the one set"
    );
    assert_eq!(
        vt_foreground_pgrp(VT),
        other_before,
        "another VT is left alone"
    );

    set_vt_foreground_pgrp(VT, 77);
    assert_eq!(vt_foreground_pgrp(VT), 77);
    assert_eq!(get_foreground_pgrp(), 4242, "and the other way round");
    set_vt_foreground_pgrp(VT, other_before);
}

#[test]
fn tcsets_on_the_active_vt_keeps_its_input_and_tcsetsf_drops_it() {
    let _g = vt_test_lock();
    let vt = console::active_vt();
    let _keep = KeepTermios(*tty_termios(vt).lock());
    let stdin = vt_stdin(vt);
    stdin.buf.lock().clear();
    stdin.canon_buf.lock().clear();

    let mut raw = *tty_termios(vt).lock();
    raw.c_lflag &= !L_ICANON;
    set_active_vt_termios(raw);
    assert!(!tty_termios(vt).lock().canonical());

    stdin.buf.lock().extend(b"typed".iter().copied());
    stdin.canon_buf.lock().extend("half".chars());
    stdin.eventbus.lock().set(Event::READABLE);
    set_active_vt_termios(raw);
    assert_eq!(stdin.buf.lock().len(), 5, "TCSETS keeps what was typed");

    let mut canon = raw;
    canon.c_lflag |= L_ICANON;
    set_active_vt_termios_flush(canon);
    assert!(tty_termios(vt).lock().canonical());
    assert!(stdin.buf.lock().is_empty(), "TCSETSF drops the input queue");
    assert!(
        stdin.canon_buf.lock().is_empty(),
        "and the line being edited"
    );
    assert!(
        !stdin.eventbus.lock().events().contains(Event::READABLE),
        "and nothing is readable any more"
    );
}

/// `stat /dev/ttyN` on both ends of a VT: a character device, major 4,
/// minor N (VT index + 1, as Linux numbers `tty1` and up).
#[test]
fn both_ends_of_a_vt_stat_as_the_same_tty_device() {
    let stdin = vt_stdin(VT);
    let stdout = vt_stdout(VT);
    assert_eq!(stdin.vt(), VT);
    assert_eq!(stdout.vt(), VT);
    for m in [stdin.metadata().unwrap(), stdout.metadata().unwrap()] {
        assert_eq!(m.type_, FileType::CharDevice);
        assert_eq!(m.rdev, make_rdev(4, VT + 1));
        assert_eq!(m.inode, 100 + VT);
        assert_eq!(m.mode, 0o666);
    }
    assert_ne!(
        vt_stdin(0).metadata().unwrap().rdev,
        stdin.metadata().unwrap().rdev,
        "each VT is its own device"
    );
}

/// An index past the last VT lands on the last one, not out of the table.
#[test]
fn a_vt_past_the_last_one_is_the_last_one() {
    let last = console::NUM_VTS - 1;
    assert_eq!(vt_stdin(console::NUM_VTS + 3).vt(), last);
    assert_eq!(vt_stdout(usize::MAX).vt(), last);
}

#[test]
fn the_write_side_polls_writable_and_never_readable() {
    let p = vt_stdout(VT).poll().unwrap();
    assert!(p.write);
    assert!(!p.read && !p.error && !p.hangup);
}

/// `/dev/tty0` is the VT on screen: the node is one of its own, it reads
/// and stats as VT 0's input, and it is told apart from every `/dev/ttyN`.
#[test]
fn the_current_vt_node_is_known_by_its_identity_alone() {
    let tty0 = current_vt_tty();
    assert!(is_current_vt_tty(&*tty0));
    assert!(
        Arc::ptr_eq(&tty0, &current_vt_tty()),
        "one node, every open"
    );
    let tty1: Arc<dyn INode> = vt_stdin(0);
    assert!(
        !is_current_vt_tty(&*tty1),
        "VT 0's own node is not /dev/tty0"
    );
    assert!(!is_current_vt_tty(&*vt_stdout(0)));
    assert_eq!(tty0.metadata().unwrap().rdev, tty1.metadata().unwrap().rdev);
    assert!(tty0.poll().unwrap().write);
    assert!(
        tty0.as_any_ref().downcast_ref::<Stdin>().is_some(),
        "it hands out the stdin behind it"
    );
}

/// The counter an edge-triggered `poll` waits on moves when a line comes
/// in, and only then.
#[test]
fn the_readiness_counter_moves_when_a_line_is_published() {
    let _g = vt_test_lock();
    let stdin = vt_stdin(VT);
    stdin.buf.lock().clear();
    stdin.canon_buf.lock().clear();
    stdin.eventbus.lock().clear(Event::READABLE);
    let before = stdin.readiness_seq(crate::fs::PollEvents::IN);
    assert_eq!(stdin.readiness_seq(crate::fs::PollEvents::IN), before);
    stdin.push_bytes(b"ls\n");
    let after = stdin.readiness_seq(crate::fs::PollEvents::IN);
    assert_ne!(after, before, "a line was published");
    let mut buf = [0u8; 8];
    assert_eq!(stdin.read_at(0, &mut buf), Ok(3));
    assert_eq!(&buf[..3], b"ls\n");
}
