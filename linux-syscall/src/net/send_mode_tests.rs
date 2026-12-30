//! `sock_sendmsg` flag handling for `sendto`/`sendmsg`/`sendmmsg`, which
//! ignored `flags` altogether: `MSG_DONTWAIT` and `MSG_NOSIGNAL` are the
//! two a stream client leans on (libwayland sends with both).

use super::{send_mode, MSG_DONTWAIT, MSG_NOSIGNAL, MSG_PEEK};

#[test]
fn a_blocking_unix_socket_waits_and_gets_sigpipe_by_default() {
    let mode = send_mode(0, false, true);
    assert!(mode.wait);
    assert!(mode.sigpipe);
    // Unrelated flags change nothing.
    assert_eq!(send_mode(MSG_PEEK, false, true), mode);
}

#[test]
fn dontwait_or_o_nonblock_or_another_family_means_no_waiting() {
    assert!(!send_mode(MSG_DONTWAIT, false, true).wait);
    assert!(!send_mode(0, true, true).wait);
    // TCP's `write` waits for window itself.
    assert!(!send_mode(0, false, false).wait);
    // None of that touches the signal.
    assert!(send_mode(MSG_DONTWAIT, true, false).sigpipe);
}

#[test]
fn nosignal_is_the_one_way_out_of_sigpipe() {
    let mode = send_mode(MSG_NOSIGNAL, false, true);
    assert!(!mode.sigpipe);
    assert!(mode.wait, "MSG_NOSIGNAL says nothing about waiting");
    assert!(!send_mode(MSG_NOSIGNAL | MSG_DONTWAIT, false, true).wait);
}
