//! The discretionary-access decisions of `LinuxProcess`, on pure inputs:
//! who gets which permission bits, what a `chmod` really lands, and which
//! of a caller's three ids an unprivileged id switch may name. Each test
//! cites the Linux rule it pins (`fs/namei.c`, `fs/attr.c`, `kernel/sys.c`).

use super::*;

const OWNER: u32 = 1000;
const GROUP: u32 = 100;
const OTHER_GROUP: u32 = 200;

/// An ordinary user: every id the same, no supplementary groups.
fn user(uid: u32, gid: u32) -> Credentials {
    Credentials {
        ruid: uid,
        euid: uid,
        suid: uid,
        rgid: gid,
        egid: gid,
        sgid: gid,
        fsuid: uid,
        fsgid: gid,
        groups: Vec::new().into(),
        umask: 0o022,
        caps: Capabilities::for_uids(uid, uid, uid),
        user_ns: crate::process::UserNamespace::initial(),
    }
}

fn may(creds: &Credentials, mode: u16, requested: u16, use_effective: bool) -> bool {
    LinuxProcess::access_verdict(creds, OWNER, GROUP, mode, false, requested, use_effective).is_ok()
}

fn may_dir(creds: &Credentials, mode: u16, requested: u16) -> bool {
    LinuxProcess::access_verdict(creds, OWNER, GROUP, mode, true, requested, true).is_ok()
}

/// `acl_permission_check`: "Are we the owner? If so, ACL's don't matter"
/// -- and neither do the group or other bits. `0o077` gives the owner
/// nothing even though everybody else can do everything.
#[test]
fn the_owner_arm_is_exclusive() {
    let owner = user(OWNER, GROUP);
    assert!(
        !may(&owner, 0o077, 0o4, true),
        "owner denied read by the owner bits"
    );
    assert!(!may(&owner, 0o077, 0o2, true));
    assert!(!may(&owner, 0o077, 0o1, true));
    let stranger = user(4242, 4242);
    assert!(
        may(&stranger, 0o077, 0o7, true),
        "other bits still apply to others"
    );
}

/// `in_group_p()` consults the ACTING gid and the supplementary list. A
/// process that dropped its effective gid must lose the group bits with
/// it: keeping them is keeping the very access the drop gave up.
#[test]
fn a_dropped_effective_gid_loses_group_access() {
    // rgid is still the file's group, egid is not.
    let mut dropped = user(4242, GROUP);
    dropped.set_egid(OTHER_GROUP);
    dropped.sgid = OTHER_GROUP;

    assert!(
        !may(&dropped, 0o060, 0o4, true),
        "the effective path must not read group bits through the REAL gid"
    );
    // `access(2)` asks about the real ids, and there the real gid counts.
    assert!(
        may(&dropped, 0o060, 0o4, false),
        "the real path is the one place the real gid belongs"
    );
}

/// The supplementary list counts on both paths, as `in_group_p` walks it
/// regardless of which primary gid is being asked about.
#[test]
fn a_supplementary_group_counts_on_both_paths() {
    let mut member = user(4242, OTHER_GROUP);
    member.groups = vec![7, GROUP, 9].into();
    assert!(may(&member, 0o060, 0o6, true));
    assert!(may(&member, 0o060, 0o6, false));
    let outsider = user(4242, OTHER_GROUP);
    assert!(!may(&outsider, 0o060, 0o4, true));
    assert!(
        may(&outsider, 0o004, 0o4, true),
        "falls through to the other bits"
    );
}

/// `generic_permission`: read/write DACs are always overridable by
/// CAP_DAC_OVERRIDE; executing a file needs at least one x bit somewhere;
/// a directory is always searchable.
#[test]
fn root_reads_and_writes_anything_but_executes_only_what_has_an_x_bit() {
    let root = user(ROOT_UID, ROOT_UID);
    assert!(may(&root, 0o000, 0o6, true));
    assert!(
        !may(&root, 0o000, 0o1, true),
        "no x bit anywhere: even root may not exec"
    );
    assert!(
        may(&root, 0o001, 0o1, true),
        "one x bit, any column, is enough"
    );
    assert!(
        may_dir(&root, 0o000, 0o1),
        "a 0700 (or 0000) directory is searchable by root"
    );
    // The override follows the SELECTED uid: a setuid-root program asked
    // about its real ids is not root for `access(2)`. Its exec made the
    // bounding set its own.
    let mut setuid_root = user(OWNER, GROUP);
    setuid_root.set_euid(ROOT_UID);
    setuid_root.caps = Capabilities::for_uids(OWNER, ROOT_UID, ROOT_UID);
    assert!(may(&setuid_root, 0o000, 0o2, true));
    assert!(!may(&setuid_root, 0o000, 0o2, false));
}

/// `mask & ~mode` with an empty mask is zero: `F_OK` is existence only.
#[test]
fn nothing_requested_is_always_granted() {
    let stranger = user(4242, 4242);
    assert!(may(&stranger, 0o000, 0, true));
    assert!(may(&stranger, 0o000, 0, false));
}

// ---- chmod -------------------------------------------------------------

fn chmod(creds: &Credentials, cur: u16, mode: u16) -> LxResult<u16> {
    LinuxProcess::chmod_bits(creds, OWNER, GROUP, cur, mode)
}

/// `setattr_prepare` never touches `S_ISUID`: this is how a user makes a
/// setuid binary of a file they own. It used to be stripped from every
/// non-root chmod, and the call still returned success, so `chmod 4755`
/// silently left `0755` behind.
#[test]
fn the_owner_keeps_setuid_on_chmod() {
    let owner = user(OWNER, GROUP);
    assert_eq!(chmod(&owner, 0o100_644, 0o4755), Ok(0o104_755));
    // File-type bits above the permission mask are never the caller's to
    // change.
    assert_eq!(chmod(&owner, 0o100_644, 0o7777), Ok(0o107_777));
}

/// "Normal users cannot set the setgid bit if they are not in the group"
/// -- and that is the only bit `setattr_prepare` strips, and only then.
#[test]
fn setgid_is_stripped_only_from_a_caller_outside_the_file_group() {
    let owner_in_group = user(OWNER, GROUP);
    assert_eq!(chmod(&owner_in_group, 0o644, 0o2755), Ok(0o2755));

    let mut owner_outside = user(OWNER, OTHER_GROUP);
    assert_eq!(
        chmod(&owner_outside, 0o644, 0o6755),
        Ok(0o4755),
        "setgid stripped, setuid kept"
    );
    // A supplementary membership is membership.
    owner_outside.groups = vec![GROUP].into();
    assert_eq!(chmod(&owner_outside, 0o644, 0o2755), Ok(0o2755));
    // And, per `in_group_p`, the REAL gid is not.
    let mut owner_real_only = user(OWNER, GROUP);
    owner_real_only.set_egid(OTHER_GROUP);
    owner_real_only.sgid = OTHER_GROUP;
    assert_eq!(chmod(&owner_real_only, 0o644, 0o2755), Ok(0o755));
}

/// `inode_owner_or_capable`: the owner or root, nobody else; and root is
/// exempt from the setgid rule.
#[test]
fn a_stranger_cannot_chmod_and_root_keeps_every_bit() {
    let stranger = user(4242, GROUP);
    assert_eq!(chmod(&stranger, 0o644, 0o600), Err(LxError::EPERM));
    let root = user(ROOT_UID, ROOT_UID);
    assert_eq!(chmod(&root, 0o644, 0o6755), Ok(0o6755));
}

// ---- which id an unprivileged switch may name --------------------------

/// `sys_setuid`: `!uid_eq(kuid, old->uid) && !uid_eq(kuid, new->suid)`
/// -> EPERM. The effective id is not in the set: with (r=1000, e=2000,
/// s=3000), `setuid(2000)` is refused by Linux.
#[test]
fn setuid_draws_from_real_and_saved_not_effective() {
    assert!(LinuxProcess::setid_allowed(1000, 3000, 1000));
    assert!(LinuxProcess::setid_allowed(1000, 3000, 3000));
    assert!(!LinuxProcess::setid_allowed(1000, 3000, 2000));
    assert!(!LinuxProcess::setid_allowed(1000, 3000, ROOT_UID));
}

/// `sys_setreuid`: the real argument may be the old real or effective id,
/// never the saved one. With (r=1000, e=1000, s=0) -- a daemon that
/// dropped root and kept it in the saved slot -- `setreuid(0, -1)` is
/// EPERM on Linux; letting it through moved the saved id into the REAL
/// slot, where every later rule accepts it. The effective argument, and
/// every `setresuid` argument, may name any of the three.
#[test]
fn the_real_argument_of_setreuid_never_takes_the_saved_id() {
    assert!(!LinuxProcess::set_real_allowed(1000, 1000, ROOT_UID));
    assert!(LinuxProcess::set_real_allowed(1000, 2000, 2000));
    assert!(LinuxProcess::set_real_allowed(1000, 2000, 1000));
    assert!(LinuxProcess::set_any_allowed(
        1000, 1000, ROOT_UID, ROOT_UID
    ));
    assert!(!LinuxProcess::set_any_allowed(1000, 2000, 3000, 4000));
}

/// `if (ruid != -1 || (euid != -1 && !uid_eq(keuid, old->uid))) new->suid
/// = new->euid;` -- there is no privileged term, so a `setreuid(-1, -1)`
/// that asks for nothing leaves the saved id alone, root or not.
#[test]
fn setreuid_with_nothing_to_do_leaves_the_saved_id_alone() {
    assert!(!LinuxProcess::setreid_updates_saved(NO_ID, NO_ID, 1000));
    assert!(
        LinuxProcess::setreid_updates_saved(1000, NO_ID, 1000),
        "a real id is set"
    );
    assert!(
        LinuxProcess::setreid_updates_saved(NO_ID, 2000, 1000),
        "an effective id other than the old real one is set"
    );
    assert!(
        !LinuxProcess::setreid_updates_saved(NO_ID, 1000, 1000),
        "setting the effective id back to the real one is not a new identity"
    );
}

/// `allowed_uid`/`allowed_gid` are the three ids of the CALLER, saved one
/// included: that is what `setresuid(2)` is for -- a daemon that dropped
/// root into its saved slot comes back to it by naming it, and a process
/// that could only name its real and effective ids could never come back at
/// all. Measured with the saved id apart from the other two, which is the
/// only arrangement that tells the three slots apart.
#[test]
fn an_id_switch_may_name_the_saved_id_as_well_as_the_other_two() {
    let mut creds = user(1000, GROUP);
    creds.suid = 3000;
    creds.sgid = 3000;
    assert!(LinuxProcess::allowed_uid(&creds, 3000), "the saved uid");
    assert!(LinuxProcess::allowed_uid(&creds, 1000), "the real one");
    assert!(!LinuxProcess::allowed_uid(&creds, 2000), "and no other");
    assert!(LinuxProcess::allowed_gid(&creds, 3000), "the saved gid");
    assert!(LinuxProcess::allowed_gid(&creds, GROUP), "the real one");
    assert!(!LinuxProcess::allowed_gid(&creds, OTHER_GROUP), "no other");
}

/// A `chmod` lands the twelve permission bits of its argument and keeps
/// everything else of the file's mode -- its TYPE above all. Letting the
/// argument through unmasked writes whatever high bits the caller passed
/// over the type field, and a regular file becomes a directory or a device
/// as far as every later `stat` is concerned.
#[test]
fn a_chmod_lands_the_permission_bits_and_keeps_the_file_type() {
    let owner = user(OWNER, GROUP);
    // `S_IFREG | 0o644` in, the same type out with the new bits.
    assert_eq!(chmod(&owner, 0o100_644, 0o600), Ok(0o100_600));
    // And a mode argument carrying bits above the permission mask does not
    // take the type with it.
    assert_eq!(chmod(&owner, 0o100_644, 0o170_600), Ok(0o100_600));
}

/// The creation mask: which of the bits a program asks for when it creates
/// something actually land.
///
/// `apply_umask` is the whole of it, and it is on the `open(O_CREAT)`,
/// `mkdir`, `mknod` and `O_TMPFILE` paths -- every way a process makes a
/// file. A mutation run replaced its body with `mode`, so the mask was
/// ignored outright, and all 3109 tests of the crate stayed green: a
/// `open(path, O_CREAT, 0o666)` under the default `0o022` would have landed
/// a **world-writable** file where it must land `0o644`.
///
/// `set_umask`'s own `& 0o777` had no test either: `umask(2)` takes an int
/// and only nine bits of it are a mask.
mod the_creation_mask {
    use crate::process::LinuxProcess;
    use rcore_fs_ramfs::RamFS;

    fn a_process_with_umask(mask: u16) -> LinuxProcess {
        let proc = LinuxProcess::new(RamFS::new(), 0);
        proc.set_umask(mask);
        proc
    }

    /// The default `0o022`: the group and other write bits are the ones the
    /// mask takes away, and nothing else moves.
    #[test]
    fn the_umask_bits_are_the_ones_that_do_not_land() {
        let proc = a_process_with_umask(0o022);
        assert_eq!(
            proc.apply_umask(0o666),
            0o644,
            "a file asking for rw-rw-rw-"
        );
        assert_eq!(
            proc.apply_umask(0o777),
            0o755,
            "a directory asking for rwxrwxrwx"
        );
    }

    /// A mask of zero grants exactly what was asked, which is the case that
    /// makes the test above about the MASK and not about the constant.
    #[test]
    fn a_mask_of_zero_lands_what_was_asked() {
        let proc = a_process_with_umask(0);
        assert_eq!(proc.apply_umask(0o666), 0o666);
        assert_eq!(proc.apply_umask(0o777), 0o777);
    }

    /// The mask only ever takes bits AWAY: whatever it is and whatever is
    /// asked for, the answer is a subset of the request and shares no bit
    /// with the mask. A mask that granted a bit nobody asked for would be a
    /// file more open than the program that made it ever said.
    #[test]
    fn the_mask_can_only_take_bits_away() {
        for mask in [0u16, 0o002, 0o022, 0o077, 0o777, 0o027] {
            let proc = a_process_with_umask(mask);
            for asked in [0o000u16, 0o600, 0o644, 0o666, 0o700, 0o755, 0o777] {
                let landed = proc.apply_umask(asked);
                assert_eq!(landed & !asked, 0, "mask {mask:o} added a bit to {asked:o}");
                assert_eq!(landed & mask, 0, "mask {mask:o} left one of its own bits");
            }
        }
    }

    /// `umask(2)` returns the PREVIOUS mask -- a program reads its own mask
    /// by setting it and putting it back -- and keeps only the nine
    /// permission bits of what it is given.
    #[test]
    fn setting_the_mask_answers_with_the_old_one_and_keeps_nine_bits() {
        let proc = a_process_with_umask(0o022);
        assert_eq!(proc.set_umask(0o077), 0o022, "the previous mask");
        assert_eq!(proc.umask(), 0o077);
        // Everything above the bottom nine bits is not a mask: the type bits
        // of a mode would otherwise sit in it and take permissions away
        // from every file the process went on to create.
        assert_eq!(proc.set_umask(0o17777), 0o077);
        assert_eq!(proc.umask(), 0o777);
    }
}

/// What it takes to change what is IN a directory -- create a file, remove
/// one, rename one -- as opposed to reading the directory itself.
///
/// Linux asks `may_delete`/`may_create` for `MAY_WRITE | MAY_EXEC` on the
/// parent, and both halves matter. Write without search is a directory whose
/// names you may not resolve, so you may not name an entry to remove either;
/// search without write is the ordinary case of a directory you can walk
/// through and not modify (`/usr/bin` for everybody). A check that asked for
/// only one of the two would let a process mutate a directory it has no
/// business reaching into, which is the permissive direction.
///
/// These go through a real inode rather than [`LinuxProcess::access_verdict`]
/// because what is being pinned is the pair of bits the CALLER asks for: a
/// mutation run dropped `ACCESS_EXEC` from `check_directory_write` and the
/// whole crate stayed green.
mod the_right_to_change_a_directory {
    use crate::error::LxError;
    use crate::process::LinuxProcess;
    use alloc::sync::Arc;
    use rcore_fs::vfs::{FileSystem, FileType, INode};
    use rcore_fs_ramfs::RamFS;

    /// A directory of `mode`, owned by uid 1000, and a process that is that
    /// user -- not root, which `CAP_DAC_OVERRIDE` would carry past every bit
    /// here.
    fn a_directory_owned_by_the_caller(mode: u16) -> (LinuxProcess, Arc<dyn INode>) {
        let dir: Arc<dyn INode> = RamFS::new()
            .root_inode()
            .create("d", FileType::Dir, u32::from(mode))
            .unwrap();
        let mut meta = dir.metadata().unwrap();
        meta.uid = 1000;
        meta.mode = mode;
        dir.set_metadata(&meta).unwrap();

        let proc = super::super::dup_fd_tests::a_process();
        proc.set_resuid(1000, 1000, 1000).unwrap();
        (proc, dir)
    }

    #[test]
    fn write_and_search_together_are_enough() {
        let (proc, dir) = a_directory_owned_by_the_caller(0o300);
        assert_eq!(proc.check_directory_write(&dir), Ok(()));
    }

    /// Write without search. This is the one the mutation survived.
    #[test]
    fn write_without_search_is_not_enough() {
        let (proc, dir) = a_directory_owned_by_the_caller(0o200);
        assert_eq!(
            proc.check_directory_write(&dir),
            Err(LxError::EACCES),
            "a directory whose names cannot be resolved was reported writable"
        );
    }

    /// And the ids it is judged on are the FILESYSTEM ones, which is what
    /// every normal path through the kernel uses: a process that moved its
    /// `fsuid` with `setfsuid(2)` writes directories as the id it moved TO,
    /// not as the one it kept for everything else. Asking the real ids here
    /// is `access(2)`'s question, and `mkdir` is not `access`.
    #[test]
    fn the_directory_is_judged_on_the_filesystem_ids() {
        let dir: Arc<dyn INode> = RamFS::new()
            .root_inode()
            .create("d", FileType::Dir, 0o300)
            .unwrap();
        let mut meta = dir.metadata().unwrap();
        meta.uid = 1000;
        meta.mode = 0o300;
        dir.set_metadata(&meta).unwrap();
        // Uid 1000 with 4242 kept in the saved slot, which is what makes
        // `setfsuid(4242)` a move this unprivileged process may make -- and
        // it moves that one id and no other.
        let proc = super::super::dup_fd_tests::a_process();
        proc.set_resuid(1000, 1000, 4242).unwrap();
        assert_eq!(proc.check_directory_write(&dir), Ok(()), "it is the owner");
        assert_eq!(proc.set_fsuid(4242), 1000, "it answers with the old one");
        let creds = proc.credentials();
        assert_eq!((creds.ruid, creds.euid, creds.fsuid), (1000, 1000, 4242));
        assert_eq!(
            proc.check_directory_write(&dir),
            Err(LxError::EACCES),
            "and as uid 4242 it owns nothing in here"
        );
    }

    /// And search without write is the ordinary read-only directory.
    #[test]
    fn search_without_write_is_not_enough() {
        let (proc, dir) = a_directory_owned_by_the_caller(0o500);
        assert_eq!(
            proc.check_directory_write(&dir),
            Err(LxError::EACCES),
            "a directory the caller may only walk through was reported writable"
        );
    }
}
