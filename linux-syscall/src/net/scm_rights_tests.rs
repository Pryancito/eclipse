use super::*;
/// The native row of [`CmsgLayout`], which is the ABI these tests are
/// about: a 16-byte header aligned to 8. The narrow row has its own
/// tests, in `crate::narrow::msghdr`.
const NATIVE: CmsgLayout = crate::narrow::msghdr::NATIVE_CMSG;

/// A control buffer holding one cmsg with `level`, `typ` and `payload`,
/// padded to `CMSG_ALIGN` so another can follow.
fn cmsg(level: i32, typ: i32, payload: &[u8]) -> Vec<u8> {
    let cmsg_len = CMSG_HDR_LEN + payload.len();
    let mut b = Vec::new();
    b.extend_from_slice(&(cmsg_len as u64).to_ne_bytes());
    b.extend_from_slice(&level.to_ne_bytes());
    b.extend_from_slice(&typ.to_ne_bytes());
    b.extend_from_slice(payload);
    while b.len() % 8 != 0 {
        b.push(0);
    }
    b
}

/// The bytes of `fds` as a C `int` array.
fn fd_bytes(fds: &[i32]) -> Vec<u8> {
    fds.iter().flat_map(|f| f.to_ne_bytes()).collect()
}

/// A cmsg with a hand-chosen `cmsg_len`, for the malformed cases.
fn cmsg_raw(cmsg_len: u64, level: i32, typ: i32, payload: &[u8]) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&cmsg_len.to_ne_bytes());
    b.extend_from_slice(&level.to_ne_bytes());
    b.extend_from_slice(&typ.to_ne_bytes());
    b.extend_from_slice(payload);
    b
}

#[test]
fn one_message_yields_the_descriptors_it_carries() {
    let ctrl = cmsg(SOL_SOCKET_LEVEL, SCM_RIGHTS, &fd_bytes(&[7, 9, 11]));
    assert_eq!(parse_scm_rights_fds(NATIVE, &ctrl), Ok(vec![7, 9, 11]));
}

/// `MSG_CMSG_CLOEXEC` is the only bit that decides FD_CLOEXEC on the
/// installed descriptors — not the sender's `O_CLOEXEC` on the FileLike.
#[test]
fn msg_cmsg_cloexec_is_the_install_bit() {
    assert!(!scm_rights_cloexec(0));
    assert!(!scm_rights_cloexec(MSG_DONTWAIT | MSG_PEEK));
    assert!(scm_rights_cloexec(MSG_CMSG_CLOEXEC));
    assert!(scm_rights_cloexec(MSG_CMSG_CLOEXEC | MSG_DONTWAIT));
    assert_eq!(MSG_CMSG_CLOEXEC, 0x4000_0000);
}

#[test]
fn a_message_of_another_level_or_type_carries_no_descriptors() {
    // SCM_CREDENTIALS (type 2) and IPPROTO_IP (level 0) both hold plain
    // data; reading it as descriptor numbers would install whatever the
    // numbers happened to be.
    let creds = cmsg(SOL_SOCKET_LEVEL, 2, &fd_bytes(&[3, 4, 5]));
    assert_eq!(parse_scm_rights_fds(NATIVE, &creds), Ok(vec![]));
    let ip = cmsg(0, SCM_RIGHTS, &fd_bytes(&[3, 4, 5]));
    assert_eq!(parse_scm_rights_fds(NATIVE, &ip), Ok(vec![]));
}

#[test]
fn several_messages_are_walked_in_order_across_the_padding() {
    // The first payload is 4 bytes, so its cmsg is 20 and the next one
    // starts at 24. Getting the alignment wrong reads the second header
    // out of the middle of the first message.
    let mut ctrl = cmsg(SOL_SOCKET_LEVEL, SCM_RIGHTS, &fd_bytes(&[3]));
    assert_eq!(ctrl.len(), 24);
    ctrl.extend(cmsg(SOL_SOCKET_LEVEL, 2, &fd_bytes(&[99])));
    ctrl.extend(cmsg(SOL_SOCKET_LEVEL, SCM_RIGHTS, &fd_bytes(&[5, 6])));
    assert_eq!(parse_scm_rights_fds(NATIVE, &ctrl), Ok(vec![3, 5, 6]));
}

/// `SO_PASSCRED` is why chromium's zygote works at all: the browser hands
/// the zygote a `SOCK_SEQPACKET` pair, the forked child pings it, and the
/// browser reads the child's REAL pid out of `SCM_CREDENTIALS`
/// (`RecvMsgWithPid`). With no credentials message the pid stayed -1, the
/// browser sent that -1 back, and the zygote answered
///     Zygote could not fork: process_type gpu-process numfds 6 child_pid -1
/// after killing a child that had forked perfectly well.
#[test]
fn the_credentials_message_is_the_one_scm_rights_is_not() {
    let creds = ucred_of(1282);
    let buf = build_recv_cmsgs(NATIVE, &[], Some(&creds));
    assert_eq!(buf.len(), CMSG_HDR_LEN + 12);
    assert_eq!(
        i32::from_ne_bytes(buf[12..16].try_into().unwrap()),
        SCM_CREDENTIALS
    );
    assert_eq!(
        u64::from_ne_bytes(buf[0..8].try_into().unwrap()) as usize,
        CMSG_HDR_LEN + 12,
        "cmsg_len counts the header and the ucred, not the padding"
    );
    assert_eq!(buf[16..28], creds[..], "the ucred rides in the payload");
    // It is NOT a descriptor message, so the fd walk must not take it for
    // one -- a `ucred` read as fd numbers would install whatever pid, uid
    // and gid happened to be.
    assert_eq!(parse_scm_rights_fds(NATIVE, &buf), Ok(vec![]));
    // And with the option off there is no message at all, rather than an
    // empty one: Linux reports `msg_controllen` 0 there.
    assert!(build_recv_cmsgs(NATIVE, &[], None).is_empty());
}

/// Both messages in one buffer, in `scm_recv`'s order: the credentials
/// (28 bytes, so 32 with their padding), then the descriptors at 32. A
/// reader stepping by `CMSG_ALIGN(cmsg_len)` lands on the second
/// header, and gVisor's `CredAndFDPass` reads the credentials first.
#[test]
fn credentials_come_first_and_descriptors_sit_on_the_alignment() {
    let creds = ucred_of(7);
    let buf = build_recv_cmsgs(NATIVE, &[9], Some(&creds));
    assert_eq!(buf.len(), 32 + CMSG_HDR_LEN + 4);
    assert_eq!(
        i32::from_ne_bytes(buf[12..16].try_into().unwrap()),
        SCM_CREDENTIALS
    );
    assert_eq!(buf[16..28], creds[..]);
    // The padding the alignment introduced is zero, not whatever the
    // kernel stack held.
    assert_eq!(&buf[28..32], &[0, 0, 0, 0]);
    // The fd walk skips the credentials and finds the descriptor.
    assert_eq!(parse_scm_rights_fds(NATIVE, &buf), Ok(vec![9]));
}

/// `put_cmsg` with less room than a message: what fits of it, its
/// `cmsg_len` the length written, `MSG_CTRUNC`, and the room used up;
/// with less than a header, nothing and `MSG_CTRUNC` (gVisor
/// `CredPassTruncated`, `CredPassNoSpaceMsgCtrunc`). With room, the
/// message takes its `CMSG_SPACE` (`CredPassNoMsgCtrunc`: 32, not 28).
#[test]
fn a_message_without_room_is_cut_where_the_room_ends() {
    let creds = ucred_of(7);
    let put = |room: usize| {
        let mut ctl = RecvControl::new(NATIVE, room);
        ctl.put(SOL_SOCKET_LEVEL, SCM_CREDENTIALS, &creds);
        ctl
    };
    let whole = put(32);
    assert_eq!((whole.used, whole.ctrunc, whole.buf.len()), (32, false, 28));
    let cut = put(20);
    assert_eq!((cut.used, cut.ctrunc, cut.buf.len()), (20, true, 20));
    assert_eq!(u64::from_ne_bytes(cut.buf[0..8].try_into().unwrap()), 20);
    assert_eq!(cut.buf[16..20], creds[..4]);
    let header = put(16);
    assert_eq!(
        (header.used, header.ctrunc, header.buf.len()),
        (16, true, 16)
    );
    let none = put(15);
    assert_eq!((none.used, none.ctrunc, none.buf.len()), (0, true, 0));
    // Descriptors go in the room past a header that is left.
    let mut ctl = RecvControl::new(NATIVE, 32 + 16 + 8);
    ctl.put(SOL_SOCKET_LEVEL, SCM_CREDENTIALS, &creds);
    assert_eq!(ctl.fd_room(), 2);
    assert_eq!(RecvControl::new(NATIVE, 16).fd_room(), 0);
    // And a NULL buffer is no room at all.
    assert_eq!(RecvControl::new(NATIVE, 0).fd_room(), 0);
}

/// What a socket says of what was read (the hops an ICMPv6 message had
/// left) goes after the socket level's messages, each on the alignment a
/// reader steps by.
#[test]
fn what_the_socket_says_follows_on_the_alignment() {
    let one = CMSG_HDR_LEN + 4;
    let mut ctl = RecvControl::new(NATIVE, 256);
    ctl.put(41, 52, &57i32.to_ne_bytes());
    ctl.put(41, 8, &57i32.to_ne_bytes());
    let mut said = cmsg(41, 52, &57i32.to_ne_bytes());
    said.extend_from_slice(&cmsg(41, 8, &57i32.to_ne_bytes())[..one]);
    assert_eq!(ctl.buf, said);
    assert_eq!(ctl.used, 48);
}

#[test]
fn a_trailing_partial_descriptor_is_not_one() {
    // `cmsg_len` covering 6 bytes of payload is one `int` and a half; the
    // kernel divides and drops the remainder rather than reading past it.
    let ctrl = cmsg_raw(
        (CMSG_HDR_LEN + 6) as u64,
        SOL_SOCKET_LEVEL,
        SCM_RIGHTS,
        &[1, 0, 0, 0, 2, 0],
    );
    assert_eq!(parse_scm_rights_fds(NATIVE, &ctrl), Ok(vec![1]));
}

#[test]
fn a_length_past_the_end_of_the_buffer_is_einval() {
    let ctrl = cmsg_raw(4096, SOL_SOCKET_LEVEL, SCM_RIGHTS, &fd_bytes(&[3, 4]));
    assert_eq!(parse_scm_rights_fds(NATIVE, &ctrl), Err(LxError::EINVAL));
}

#[test]
fn a_length_that_wraps_the_address_space_is_einval() {
    // `off + cmsg_len` overflowing would land back under `ctrl.len()` and
    // then slice with start > end, which is a kernel panic.
    for len in [u64::MAX, u64::MAX - 7, (usize::MAX as u64) - 16] {
        let ctrl = cmsg_raw(len, SOL_SOCKET_LEVEL, SCM_RIGHTS, &fd_bytes(&[3, 4]));
        assert_eq!(
            parse_scm_rights_fds(NATIVE, &ctrl),
            Err(LxError::EINVAL),
            "cmsg_len {}",
            len
        );
    }
}

#[test]
fn a_length_that_wraps_past_a_message_already_walked_is_einval() {
    // The wrap that actually bites. At offset 0 a huge `cmsg_len` lands
    // past the end of the buffer and is refused on size alone; it takes a
    // first, well-formed message to move the walk forward before
    // `off + cmsg_len` can come back around to a SMALL number that passes
    // the bounds check. The slice is then `ctrl[off+16..that]`, with the
    // start past the end — a kernel panic inside `sendmsg`, from a control
    // buffer any process can hand over.
    let mut ctrl = cmsg(SOL_SOCKET_LEVEL, SCM_RIGHTS, &fd_bytes(&[3]));
    assert_eq!(ctrl.len(), 24);
    ctrl.extend(cmsg_raw(u64::MAX - 20, SOL_SOCKET_LEVEL, SCM_RIGHTS, &[]));
    assert_eq!(ctrl.len(), 40);
    assert_eq!(parse_scm_rights_fds(NATIVE, &ctrl), Err(LxError::EINVAL));
}

#[test]
fn a_length_shorter_than_its_own_header_is_einval() {
    for len in [0u64, 1, 8, 15] {
        let ctrl = cmsg_raw(len, SOL_SOCKET_LEVEL, SCM_RIGHTS, &fd_bytes(&[3, 4]));
        assert_eq!(
            parse_scm_rights_fds(NATIVE, &ctrl),
            Err(LxError::EINVAL),
            "cmsg_len {}",
            len
        );
    }
}

#[test]
fn an_empty_message_is_stepped_over_rather_than_looped_on() {
    // `cmsg_len` 16 is a well-formed SCM_RIGHTS carrying nothing. The walk
    // has to step past it and find the next one.
    //
    // The `s > 0` guard on the step is a second lock on the same door: a
    // step can only be 0 if `cmsg_len` is, and a `cmsg_len` under 16 has
    // already ended the walk. It is kept because losing the length check
    // would otherwise turn into an unkillable loop inside a syscall rather
    // than a wrong answer, and no test can tell the two locks apart.
    let mut ctrl = cmsg_raw(16, SOL_SOCKET_LEVEL, SCM_RIGHTS, &[]);
    ctrl.extend(cmsg(SOL_SOCKET_LEVEL, SCM_RIGHTS, &fd_bytes(&[8])));
    assert_eq!(parse_scm_rights_fds(NATIVE, &ctrl), Ok(vec![8]));
}

#[test]
fn a_buffer_too_short_for_a_header_carries_nothing() {
    for n in 0..CMSG_HDR_LEN {
        let ctrl = vec![0xffu8; n];
        assert_eq!(
            parse_scm_rights_fds(NATIVE, &ctrl),
            Ok(vec![]),
            "{} bytes",
            n
        );
    }
}

#[test]
fn the_descriptor_cap_is_the_number_linux_uses() {
    // Every other test here builds its fd array *from* the constant, so
    // they all move with it and none of them would notice it changing.
    // This is an ABI number (`SCM_MAX_FD`, include/net/scm.h), not a knob.
    assert_eq!(SCM_MAX_FD, 253);
}

#[test]
fn more_descriptors_than_linux_allows_is_einval() {
    // Without the cap, one sendmsg with the 64 KiB control buffer the
    // caller is allowed asks the receiver to install some 16000 fds.
    let ok = cmsg(
        SOL_SOCKET_LEVEL,
        SCM_RIGHTS,
        &fd_bytes(&(0..SCM_MAX_FD as i32).collect::<Vec<_>>()),
    );
    assert_eq!(
        parse_scm_rights_fds(NATIVE, &ok).map(|v| v.len()),
        Ok(SCM_MAX_FD)
    );

    let too_many = cmsg(
        SOL_SOCKET_LEVEL,
        SCM_RIGHTS,
        &fd_bytes(&(0..SCM_MAX_FD as i32 + 1).collect::<Vec<_>>()),
    );
    assert_eq!(
        parse_scm_rights_fds(NATIVE, &too_many),
        Err(LxError::EINVAL)
    );
}

#[test]
fn the_cap_counts_across_messages_and_not_within_one() {
    // Two messages of 200 fds each is 400, which Linux refuses just the
    // same as one message of 400.
    let half = || fd_bytes(&(0..200i32).collect::<Vec<_>>());
    let mut ctrl = cmsg(SOL_SOCKET_LEVEL, SCM_RIGHTS, &half());
    ctrl.extend(cmsg(SOL_SOCKET_LEVEL, SCM_RIGHTS, &half()));
    assert_eq!(parse_scm_rights_fds(NATIVE, &ctrl), Err(LxError::EINVAL));
}

#[test]
fn a_negative_descriptor_number_comes_back_as_it_was_written() {
    // The walk reports what is on the wire; `collect_scm_rights_fds` is
    // the half that turns a number into a file and answers EBADF.
    let ctrl = cmsg(SOL_SOCKET_LEVEL, SCM_RIGHTS, &fd_bytes(&[3, -1, 4]));
    assert_eq!(parse_scm_rights_fds(NATIVE, &ctrl), Ok(vec![3, -1, 4]));
}

#[test]
fn what_recvmsg_writes_is_what_sendmsg_reads() {
    // The one that keeps the two halves of the header honest.
    for fds in [
        vec![],
        vec![0],
        vec![3, 4, 5],
        vec![i32::MAX, 1, 2, 3, 4, 5, 6, 7],
    ] {
        let built = build_scm_rights_cmsg(NATIVE, &fds);
        assert_eq!(
            parse_scm_rights_fds(NATIVE, &built),
            Ok(fds.clone()),
            "{:?}",
            fds
        );
    }
}

#[test]
fn the_built_message_is_the_length_it_declares() {
    // A caller walks the buffer with `cmsg_len`, so a header that lies
    // about its own size sends it into the next message or off the end.
    let built = build_scm_rights_cmsg(NATIVE, &[3, 4, 5]);
    let declared = u64::from_ne_bytes(built[..8].try_into().unwrap()) as usize;
    assert_eq!(declared, built.len());
    assert_eq!(built.len(), CMSG_HDR_LEN + 3 * 4);
    assert_eq!(
        i32::from_ne_bytes(built[8..12].try_into().unwrap()),
        SOL_SOCKET_LEVEL
    );
    assert_eq!(
        i32::from_ne_bytes(built[12..16].try_into().unwrap()),
        SCM_RIGHTS
    );
}

#[test]
fn getsockopt_reports_what_it_wrote_and_not_what_it_had() {
    // A `struct ucred` is 12 bytes; a caller asking SO_PEERCRED into an
    // `int` gets 4 and must be told 4, or it reads 8 bytes of its own
    // stack as if the kernel had filled them.
    assert_eq!(sockopt_out_len(4, 12), 4);
    assert_eq!(sockopt_out_len(12, 12), 12);
    assert_eq!(sockopt_out_len(64, 12), 12);
    assert_eq!(sockopt_out_len(0, 12), 0);
}
