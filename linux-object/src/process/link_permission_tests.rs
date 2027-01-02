use super::*;

const OWNER: u32 = 1000;
const OTHER: u32 = 2000;

fn creds(uid: u32) -> Credentials {
    Credentials {
        ruid: uid,
        euid: uid,
        suid: uid,
        rgid: uid,
        egid: uid,
        sgid: uid,
        fsuid: uid,
        fsgid: uid,
        groups: Vec::new().into(),
        umask: 0o022,
        caps: Capabilities::for_uids(uid, uid, uid),
        user_ns: crate::process::UserNamespace::initial(),
    }
}

fn verdict(uid: u32, mode: u16, type_: FileType) -> LxResult {
    LinuxProcess::link_verdict(&creds(uid), OWNER, OWNER, mode, type_)
}

#[test]
fn nobody_links_a_directory_not_even_root() {
    // `vfs_link`: `if (S_ISDIR(inode->i_mode)) return -EPERM;`
    assert_eq!(verdict(ROOT_UID, 0o777, FileType::Dir), Err(LxError::EPERM));
    assert_eq!(verdict(OWNER, 0o777, FileType::Dir), Err(LxError::EPERM));
}

#[test]
fn the_owner_and_root_link_whatever_they_own_however_it_is_set() {
    assert_eq!(verdict(OWNER, 0o000, FileType::File), Ok(()));
    assert_eq!(verdict(OWNER, 0o4755, FileType::File), Ok(()));
    assert_eq!(verdict(OWNER, 0o600, FileType::NamedPipe), Ok(()));
    assert_eq!(verdict(ROOT_UID, 0o000, FileType::File), Ok(()));
    assert_eq!(verdict(ROOT_UID, 0o4755, FileType::CharDevice), Ok(()));
}

#[test]
fn someone_else_needs_a_safe_source_they_can_read_and_write() {
    // The `protected_hardlinks` case: `ln /etc/shadow ~/mine`.
    assert_eq!(verdict(OTHER, 0o600, FileType::File), Err(LxError::EPERM));
    assert_eq!(
        verdict(OTHER, 0o644, FileType::File),
        Err(LxError::EPERM),
        "readable is not enough"
    );
    assert_eq!(
        verdict(OTHER, 0o622, FileType::File),
        Err(LxError::EPERM),
        "writable is not enough either"
    );
    assert_eq!(verdict(OTHER, 0o666, FileType::File), Ok(()));
}

#[test]
fn a_setuid_or_setgid_executable_is_never_a_safe_source() {
    assert_eq!(verdict(OTHER, 0o4666, FileType::File), Err(LxError::EPERM));
    assert_eq!(verdict(OTHER, 0o2676, FileType::File), Err(LxError::EPERM));
    // Setgid WITHOUT group-exec is mandatory locking, not privilege:
    // still a safe source (`(S_ISGID | S_IXGRP)` both, or neither counts).
    assert_eq!(verdict(OTHER, 0o2666, FileType::File), Ok(()));
}

#[test]
fn a_special_file_is_never_a_safe_source_for_someone_else() {
    // "Special files should not get pinned to the filesystem."
    assert_eq!(
        verdict(OTHER, 0o666, FileType::NamedPipe),
        Err(LxError::EPERM)
    );
    assert_eq!(
        verdict(OTHER, 0o666, FileType::CharDevice),
        Err(LxError::EPERM)
    );
    assert_eq!(
        verdict(OTHER, 0o777, FileType::SymLink),
        Err(LxError::EPERM)
    );
    assert_eq!(verdict(OTHER, 0o777, FileType::Socket), Err(LxError::EPERM));
}

#[test]
fn the_answer_is_eperm_not_the_eacces_of_the_access_check() {
    // `may_linkat` returns -EPERM whatever `inode_permission` said: the
    // caller is told the link is forbidden, not that the file is.
    assert_eq!(verdict(OTHER, 0o000, FileType::File), Err(LxError::EPERM));
    let mut c = creds(OTHER);
    c.fsuid = OWNER;
    assert_eq!(
        LinuxProcess::link_verdict(&c, OWNER, OWNER, 0o000, FileType::File),
        Ok(()),
        "and ownership is the filesystem uid"
    );
    // The read-and-write test is on the FILESYSTEM ids too
    // (`inode_permission` -> `current_fsuid()`/`current_fsgid()`): a
    // process whose real ids are strangers to the file but whose fs gid
    // is the file's group may link a group-rw file.
    let mut c = creds(3000);
    c.fsuid = OTHER;
    c.fsgid = OTHER;
    assert_eq!(
        LinuxProcess::link_verdict(&c, OWNER, OTHER, 0o660, FileType::File),
        Ok(())
    );
    c.fsgid = 3000;
    assert_eq!(
        LinuxProcess::link_verdict(&c, OWNER, OTHER, 0o660, FileType::File),
        Err(LxError::EPERM)
    );
}

/// `check_link` is what `linkat(2)` asks, and it reads the sysctl:
/// `fs.protected_hardlinks` = 1 (the default) sends a stranger's file to
/// the safe-source test, 0 lets anyone link any file but a directory
/// (`may_linkat`: `if (!sysctl_protected_hardlinks) return 0;`). The
/// verdicts above never reach the sysctl, so a switch read the wrong way
/// round, or a value of 1 that did not count as on, passed them all.
#[test]
fn check_link_follows_fs_protected_hardlinks() {
    use crate::fs::protected::HARDLINKS;
    use core::sync::atomic::Ordering;
    use rcore_fs_ramfs::RamFS;

    let t = rcore_fs::vfs::Timespec { sec: 0, nsec: 0 };
    let meta = |type_, mode| Metadata {
        dev: 0,
        inode: 0,
        size: 0,
        blk_size: 0,
        blocks: 0,
        atime: t,
        mtime: t,
        ctime: t,
        type_,
        mode,
        nlinks: 1,
        uid: OWNER as usize,
        gid: OWNER as usize,
        rdev: 0,
    };
    let proc = LinuxProcess::new(RamFS::new(), 0);
    proc.inner.lock().credentials = creds(OTHER);
    let shadow = meta(FileType::File, 0o600);
    let dir = meta(FileType::Dir, 0o777);

    assert_eq!(HARDLINKS.load(Ordering::Relaxed), 1, "the default is on");
    assert_eq!(proc.check_link(&shadow), Err(LxError::EPERM), "on");
    assert_eq!(proc.check_link(&meta(FileType::File, 0o666)), Ok(()));
    // Back to the default however this test ends, so no later test sees
    // the switch off.
    struct On;
    impl Drop for On {
        fn drop(&mut self) {
            HARDLINKS.store(1, Ordering::Relaxed);
        }
    }
    let _on = On;
    HARDLINKS.store(0, Ordering::Relaxed);
    let off = (proc.check_link(&shadow), proc.check_link(&dir));
    HARDLINKS.store(1, Ordering::Relaxed);
    assert_eq!(off.0, Ok(()), "off: any file");
    assert_eq!(off.1, Err(LxError::EPERM), "off: still no directory");
}
