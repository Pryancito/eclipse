//! Per-mount flags shared between the mount table and mounted filesystems.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use lock::Mutex;

/// Linux mount(2) flag bits used by Eclipse.
pub const MS_RDONLY: usize = 1;
pub const MS_NOSUID: usize = 2;
pub const MS_NODEV: usize = 4;
pub const MS_NOEXEC: usize = 8;
pub const MS_REMOUNT: usize = 32;
pub const MS_BIND: usize = 4096;
pub const MS_MOVE: usize = 8192;
#[allow(dead_code)]
pub const MS_REC: usize = 16384;
/// The propagation types (`do_change_type`): see `propagation`.
pub const MS_UNBINDABLE: usize = 1 << 17;
pub const MS_PRIVATE: usize = 1 << 18;
pub const MS_SLAVE: usize = 1 << 19;
pub const MS_SHARED: usize = 1 << 20;
/// All four.
pub const MS_PROPAGATION: usize = MS_UNBINDABLE | MS_PRIVATE | MS_SLAVE | MS_SHARED;
/// The access-time bits. `MS_RELATIME` is named for completeness: since
/// Linux 2.6.30 `path_mount()` makes every mount relatime unless it is asked
/// for `MS_NOATIME` or `MS_STRICTATIME`, so the bit itself changes nothing.
pub const MS_NOATIME: usize = 1024;
pub const MS_NODIRATIME: usize = 2048;
/// `MS_NOSYMFOLLOW`: a walk follows no symlink of the mount.
pub const MS_NOSYMFOLLOW: usize = 256;
#[allow(dead_code)]
pub const MS_RELATIME: usize = 1 << 21;
pub const MS_STRICTATIME: usize = 1 << 24;

pub use rcore_fs::vfs::AtimeMode;

/// umount2(2) flags. `MNT_EXPIRE` and `UMOUNT_NOFOLLOW` are named so that the
/// word can be *validated*: `umount2` rejects anything outside these four with
/// `EINVAL`, which is how a program learns that the kernel it is talking to
/// does not know the option it asked for.
pub const MNT_FORCE: usize = 1;
pub const MNT_DETACH: usize = 2;
pub const MNT_EXPIRE: usize = 4;
pub const UMOUNT_NOFOLLOW: usize = 8;

/// `statfs(2)`'s `f_flags` bits (`include/linux/statfs.h`) for the four
/// flags a [`MountState`] keeps.
pub const ST_RDONLY: usize = 0x0001;
pub const ST_NOSUID: usize = 0x0002;
pub const ST_NODEV: usize = 0x0004;
pub const ST_NOEXEC: usize = 0x0008;
/// And the three access-time ones (`flags_by_mnt()`).
pub const ST_NOATIME: usize = 0x0400;
pub const ST_NODIRATIME: usize = 0x0800;
pub const ST_RELATIME: usize = 0x1000;
/// And `ST_NOSYMFOLLOW`.
pub const ST_NOSYMFOLLOW: usize = 0x2000;
/// `f_flags` is filled in. Without it glibc's `statvfs` does not believe the
/// word and looks for the mount's line in `/proc/mounts` instead.
pub const ST_VALID: usize = 0x0020;

/// Every `umount2(2)` flag this kernel will accept.
pub const UMOUNT_KNOWN_FLAGS: usize = MNT_FORCE | MNT_DETACH | MNT_EXPIRE | UMOUNT_NOFOLLOW;

/// `umount2(2)`'s own validation, before anything is unmounted.
///
/// An unknown bit is `EINVAL` (`sys_umount`: `if (flags & ~(MNT_FORCE |
/// MNT_DETACH | MNT_EXPIRE | UMOUNT_NOFOLLOW)) return -EINVAL`), and
/// `MNT_EXPIRE` is refused alongside either of the other two because expiry
/// means "unmount it if nobody has used it since I last asked", which is not a
/// thing one can also ask to be done forcibly or lazily.
pub fn check_umount_flags(flags: usize) -> Result<(), crate::error::LxError> {
    if flags & !UMOUNT_KNOWN_FLAGS != 0 {
        return Err(crate::error::LxError::EINVAL);
    }
    if flags & MNT_EXPIRE != 0 && flags & (MNT_FORCE | MNT_DETACH) != 0 {
        return Err(crate::error::LxError::EINVAL);
    }
    Ok(())
}

/// Mutable mount options checked on write paths.
#[derive(Debug)]
pub struct MountState {
    pub read_only: Mutex<bool>,
    /// `MS_NOSUID`: the set-user-ID and set-group-ID bits of a program on this
    /// mount are not honoured by `execve`. Linux asks this as `mnt_may_suid()`
    /// at the top of `bprm_fill_uid()`, and it is the only reason it is worth
    /// recording: a flag that reaches `/proc/mounts` and nothing else tells a
    /// program it is protected when it is not.
    nosuid: Mutex<bool>,
    /// `MS_NOEXEC`: nothing on this mount may be executed. Linux asks it as
    /// `path_noexec()` in `do_open_execat()` and answers `EACCES`.
    ///
    /// Recorded for the reason the line above gives. `/proc` and `/sys` have
    /// said `noexec` in `/proc/mounts` since this kernel first had a
    /// `/proc/mounts`, and the word did not reach anything: a hardening script
    /// that remounts a directory `noexec` and checks the line was reading a
    /// promise nobody had made.
    noexec: Mutex<bool>,
    /// `MS_NODEV`: a character or block device node on this mount cannot be
    /// opened. Linux asks it as `may_open_dev()` from `may_open()` and answers
    /// `EACCES`.
    ///
    /// The same story: `/tmp`, `/run` and `/dev/shm` are all `nodev` in
    /// `/proc/mounts`, so a `mknod` there followed by an open was refused on
    /// every other Unix and allowed here. `/dev` itself is deliberately NOT
    /// `nodev` -- it is where the nodes live -- and `/dev/pts` is a plain
    /// directory rather than a mount, so its slaves answer to `/dev`.
    nodev: Mutex<bool>,
    /// The filesystem under this mount was opened read-only, so a remount
    /// cannot make it writable: nothing here reopens a volume read-write
    /// (an EclipseFS or btrfs volume the kernel mounted `ro`, or one whose
    /// server opened its device read-only). Linux's `reconfigure_super`
    /// either really makes the superblock writable or fails; a remount that
    /// answered 0 and changed only the line left `/proc/mounts` saying `rw`
    /// over a filesystem that refused every write.
    opened_read_only: AtomicBool,
    /// How a read here moves an access time: `relatime` unless asked for
    /// `noatime` or `strictatime`, as `path_mount()` decides it.
    ///
    /// It used to be kept nowhere: `MS_NOATIME`, which is how util-linux
    /// sends `-o noatime`, was dropped on the floor, `statfs` never set an
    /// atime bit, and ramfs, the one filesystem here that moves access
    /// times, did `relatime` whatever the mount said.
    atime: Mutex<AtimeMode>,
    /// `MS_NODIRATIME`. Nothing here moves a directory's access time (ramfs
    /// does not on a listing), so it is only reported.
    nodiratime: Mutex<bool>,
    /// `MS_NOSYMFOLLOW`: a path walk does not follow a symlink on this
    /// mount (`ELOOP`); `readlink` still reads it.
    nosymfollow: AtomicBool,
    /// Files open for writing through this mount (`mnt_writers`): while
    /// there are any it is not made read-only.
    writers: core::sync::atomic::AtomicUsize,
    /// The filesystem under this mount never writes an access time back
    /// (`FileSystem::updates_atime`), so the mount is `noatime` whatever
    /// it is asked: that is what it does, and what it says.
    keeps_no_atime: AtomicBool,
    /// What a less privileged mount namespace may not undo
    /// ([`MountState::lock`]): the `LOCK_*` bits.
    locks: AtomicU8,
    /// The peer group it is in (`mnt_group_id`), 0 for none: a shared mount.
    /// See `propagation`.
    shared: AtomicU32,
    /// The peer group it receives from (`mnt_master`), 0 for none: a slave.
    master: AtomicU32,
    /// `MS_UNBINDABLE`: it cannot be bound anywhere.
    unbindable: AtomicBool,
    /// `mnt_idmap`: the ids of its files as this mount shows them
    /// (`MOUNT_ATTR_IDMAP`). Set once, on a mount nobody sees yet.
    idmap: super::idmap::Slot,
}

/// `MNT_LOCK_READONLY` and friends: the flag was set when the mount was
/// copied into a mount namespace owned by a less privileged user namespace,
/// so a remount there cannot clear it. Otherwise a sandbox could make
/// writable what the machine mounted read-only.
pub const LOCK_READONLY: u8 = 1;
pub const LOCK_NOSUID: u8 = 2;
pub const LOCK_NODEV: u8 = 4;
pub const LOCK_NOEXEC: u8 = 8;
pub const LOCK_ATIME: u8 = 16;
/// `MNT_LOCKED`: the mount was copied with its parent into such a namespace
/// and goes only with it: it cannot be unmounted or moved on its own, which
/// would show what the machine covered with it.
pub const LOCKED: u8 = 32;

impl MountState {
    /// The state that goes with the `mount(2)` arguments, read from the same
    /// `(flags, data)` pair that [`build_options_string`] turns into the line
    /// in `/proc/mounts`. One source, so the line and the behaviour cannot
    /// disagree -- which they did, every boot: every pseudo-filesystem was
    /// registered as `nosuid` and given a state that had never heard of it.
    pub fn from_options(flags: usize, data: &str) -> Self {
        Self {
            read_only: Mutex::new(flags_read_only(flags, data)),
            nosuid: Mutex::new(flags_nosuid(flags, data)),
            noexec: Mutex::new(flags_noexec(flags, data)),
            nodev: Mutex::new(flags_nodev(flags, data)),
            opened_read_only: AtomicBool::new(false),
            atime: Mutex::new(flags_atime(flags, data)),
            nodiratime: Mutex::new(flags_nodiratime(flags, data)),
            nosymfollow: AtomicBool::new(flags_nosymfollow(flags, data)),
            writers: core::sync::atomic::AtomicUsize::new(0),
            keeps_no_atime: AtomicBool::new(false),
            locks: AtomicU8::new(0),
            shared: AtomicU32::new(0),
            master: AtomicU32::new(0),
            unbindable: AtomicBool::new(false),
            idmap: super::idmap::Slot::default(),
        }
    }

    /// A state of its own with what this one says now: a mount namespace's
    /// copy of a mount (`clone_mnt` copies `mnt_flags`), which a remount in
    /// one namespace then does not change in the other.
    pub fn duplicate(&self) -> Self {
        Self {
            read_only: Mutex::new(self.is_read_only()),
            nosuid: Mutex::new(self.is_nosuid()),
            noexec: Mutex::new(self.is_noexec()),
            nodev: Mutex::new(self.is_nodev()),
            opened_read_only: AtomicBool::new(self.is_opened_read_only()),
            atime: Mutex::new(*self.atime.lock()),
            nodiratime: Mutex::new(self.is_nodiratime()),
            nosymfollow: AtomicBool::new(self.is_nosymfollow()),
            writers: core::sync::atomic::AtomicUsize::new(0),
            keeps_no_atime: AtomicBool::new(self.keeps_no_atime()),
            locks: AtomicU8::new(self.locks()),
            // A copy into a new namespace is a peer of a shared mount and a
            // slave of what it is a slave of (`clone_mnt` with `CL_COPY_ALL`
            // keeps both); an unbindable one stays unbindable.
            shared: AtomicU32::new(self.shared()),
            master: AtomicU32::new(self.master()),
            unbindable: AtomicBool::new(self.is_unbindable()),
            // `clone_mnt`: a copy shows the ids the same way.
            idmap: self.idmap.duplicate(),
        }
    }

    /// Its idmapping, `None` for a mount that shows the ids as they are.
    pub fn idmap(&self) -> Option<alloc::sync::Arc<super::idmap::MntIdmap>> {
        self.idmap.get()
    }

    /// Whether it is idmapped (`is_idmapped_mnt`).
    pub fn is_idmapped(&self) -> bool {
        self.idmap.is_set()
    }

    /// Give it `map` (`mnt_idmap` of `mount_setattr`).
    pub fn set_idmap(&self, map: alloc::sync::Arc<super::idmap::MntIdmap>) {
        self.idmap.set(map)
    }

    /// Its peer group, 0 when it is not shared.
    pub fn shared(&self) -> u32 {
        self.shared.load(Ordering::Acquire)
    }

    /// The peer group it is a slave of, 0 when it is none's.
    pub fn master(&self) -> u32 {
        self.master.load(Ordering::Acquire)
    }

    /// Whether it may not be bound (`MS_UNBINDABLE`).
    pub fn is_unbindable(&self) -> bool {
        self.unbindable.load(Ordering::Acquire)
    }

    /// Put it in the peer group `group` (0: none) as a slave of `master`
    /// (0: none's).
    pub fn set_propagation(&self, group: u32, master: u32, unbindable: bool) {
        self.shared.store(group, Ordering::Release);
        self.master.store(master, Ordering::Release);
        self.unbindable.store(unbindable, Ordering::Release);
    }

    /// What `show_mountinfo` prints between the mount's options and the
    /// `-`: `shared:N`, `master:N`, `unbindable`, each with a space before.
    pub fn propagation_fields(&self) -> alloc::string::String {
        let mut out = alloc::string::String::new();
        if self.shared() != 0 {
            out.push_str(&alloc::format!(" shared:{}", self.shared()));
        }
        if self.master() != 0 {
            out.push_str(&alloc::format!(" master:{}", self.master()));
        }
        if self.is_unbindable() {
            out.push_str(" unbindable");
        }
        out
    }

    /// The `LOCK_*` bits.
    pub fn locks(&self) -> u8 {
        self.locks.load(Ordering::Relaxed)
    }

    /// Lock what it says now, and the mount itself (`lock_mnt_tree`, for a
    /// copy into a less privileged mount namespace).
    pub fn lock(&self) {
        let mut bits = LOCKED | LOCK_ATIME;
        for (on, bit) in [
            (self.is_read_only(), LOCK_READONLY),
            (self.is_nosuid(), LOCK_NOSUID),
            (self.is_nodev(), LOCK_NODEV),
            (self.is_noexec(), LOCK_NOEXEC),
        ] {
            if on {
                bits |= bit;
            }
        }
        self.locks.fetch_or(bits, Ordering::Relaxed);
    }

    /// Carry `other`'s locks to a bind of it (`clone_mnt` keeps them),
    /// [`LOCKED`] included: the caller takes that off the bind's top.
    pub fn take_locks_from(&self, other: &MountState) {
        self.locks.fetch_or(other.locks(), Ordering::Relaxed);
    }

    /// Take [`LOCKED`] off: the top of a bind, or the root of a copy.
    pub fn unlock_mount(&self) {
        self.locks.fetch_and(!LOCKED, Ordering::Relaxed);
    }

    /// [`LOCKED`].
    pub fn is_locked(&self) -> bool {
        self.locks() & LOCKED != 0
    }

    /// Whether a remount to `(flags, data)` keeps every locked flag set
    /// (`can_change_locked_flags`).
    pub fn remount_permitted(&self, flags: usize, data: &str) -> bool {
        let locks = self.locks();
        let kept = |bit: u8, on: bool| locks & bit == 0 || on;
        kept(LOCK_READONLY, flags_read_only(flags, data))
            && kept(LOCK_NOSUID, flags_nosuid(flags, data))
            && kept(LOCK_NODEV, flags_nodev(flags, data))
            && kept(LOCK_NOEXEC, flags_noexec(flags, data))
            && (locks & LOCK_ATIME == 0
                || self.keeps_no_atime()
                || flags_atime(flags, data) == self.atime())
    }

    /// Records that the filesystem under this mount keeps no access times:
    /// from now on the mount is `noatime`, and a remount cannot change it.
    pub fn set_keeps_no_atime(&self) {
        self.keeps_no_atime.store(true, Ordering::Relaxed);
    }

    /// The access-time half of `other`, as `clone_mnt` copies `mnt_flags` to
    /// a bind: through the line alone a `strictatime` mount, which has no
    /// word, would come out relatime.
    /// `other` is read first and its locks let go before `self` is written,
    /// so no two states are ever locked at once.
    pub fn take_atime_from(&self, other: &MountState) {
        let atime = *other.atime.lock();
        let nodiratime = other.is_nodiratime();
        *self.atime.lock() = atime;
        *self.nodiratime.lock() = nodiratime;
        if other.keeps_no_atime() {
            self.set_keeps_no_atime();
        }
    }

    /// Whether [`set_keeps_no_atime`](Self::set_keeps_no_atime) was said.
    pub fn keeps_no_atime(&self) -> bool {
        self.keeps_no_atime.load(Ordering::Relaxed)
    }

    /// How a read on this mount moves an access time.
    pub fn atime(&self) -> AtimeMode {
        if self.keeps_no_atime() {
            return AtimeMode::Never;
        }
        *self.atime.lock()
    }

    pub fn is_nodiratime(&self) -> bool {
        *self.nodiratime.lock()
    }

    /// `options`, a line of `/proc/mounts`, with the access-time words this
    /// mount has in the place `show_mnt_opts` puts them, and no others: the
    /// line the kernel recorded for one of its own mounts, or the one a
    /// remount built, says what the mount does, which a filesystem that
    /// keeps no access times can decide over the caller.
    pub fn line(&self, options: &str) -> alloc::string::String {
        let line = with_atime_words(options, self.atime(), self.is_nodiratime());
        super::idmap::with_idmapped_word(line, self.is_idmapped())
    }

    /// Records that the filesystem under this mount was opened read-only.
    pub fn set_opened_read_only(&self) {
        self.opened_read_only.store(true, Ordering::Relaxed);
    }

    /// Whether a remount to read-write must be refused (`EROFS`).
    /// The filesystem was made writable by a remount (`reopen_writable`).
    pub fn clear_opened_read_only(&self) {
        self.opened_read_only.store(false, Ordering::Relaxed);
    }

    pub fn is_opened_read_only(&self) -> bool {
        self.opened_read_only.load(Ordering::Relaxed)
    }

    pub fn is_read_only(&self) -> bool {
        *self.read_only.lock()
    }

    pub fn set_read_only(&self, read_only: bool) {
        *self.read_only.lock() = read_only;
    }

    /// Whether `execve` must ignore the set-user-ID bits of images here.
    pub fn is_nosuid(&self) -> bool {
        *self.nosuid.lock()
    }

    pub fn set_nosuid(&self, nosuid: bool) {
        *self.nosuid.lock() = nosuid;
    }

    /// Whether `execve` must refuse an image here.
    pub fn is_noexec(&self) -> bool {
        *self.noexec.lock()
    }

    pub fn set_noexec(&self, noexec: bool) {
        *self.noexec.lock() = noexec;
    }

    /// Whether `open` must refuse a device node here.
    pub fn is_nodev(&self) -> bool {
        *self.nodev.lock()
    }

    pub fn set_nodev(&self, nodev: bool) {
        *self.nodev.lock() = nodev;
    }

    /// `flags_by_mnt()`: this mount's flags as `statfs(2)` reports them.
    pub fn statfs_flags(&self) -> usize {
        let bit = |set: bool, bit: usize| if set { bit } else { 0 };
        bit(self.is_read_only(), ST_RDONLY)
            | bit(self.is_nosuid(), ST_NOSUID)
            | bit(self.is_nodev(), ST_NODEV)
            | bit(self.is_noexec(), ST_NOEXEC)
            | bit(self.is_nodiratime(), ST_NODIRATIME)
            | bit(self.is_nosymfollow(), ST_NOSYMFOLLOW)
            | match self.atime() {
                AtimeMode::Never => ST_NOATIME,
                AtimeMode::Relatime => ST_RELATIME,
                // `MNT_RELATIME` and `MNT_NOATIME` both clear: no bit.
                AtimeMode::Strict => 0,
            }
    }

    /// Adopt a new set of options, the way `do_remount()` does: the flags it
    /// is given REPLACE what the mount had, which is why `mount -o remount`
    /// reads the current line out of `/proc/mounts` and passes the whole set
    /// back. Every option moves together, from the same pair
    /// [`build_options_string`] writes the new line from.
    pub fn apply_options(&self, flags: usize, data: &str) {
        self.set_read_only(flags_read_only(flags, data));
        self.set_nosuid(flags_nosuid(flags, data));
        self.set_noexec(flags_noexec(flags, data));
        self.set_nodev(flags_nodev(flags, data));
        *self.atime.lock() = flags_atime(flags, data);
        *self.nodiratime.lock() = flags_nodiratime(flags, data);
        self.nosymfollow
            .store(flags_nosymfollow(flags, data), Ordering::Release);
    }

    /// Whether a walk may not follow a symlink on this mount.
    /// A file was opened for writing through it, or one such closed.
    pub fn add_writer(&self, up: bool) {
        use core::sync::atomic::Ordering::AcqRel;
        if up {
            self.writers.fetch_add(1, AcqRel);
        } else {
            self.writers.fetch_sub(1, AcqRel);
        }
    }

    /// Whether a file is open for writing through it.
    pub fn has_writers(&self) -> bool {
        self.writers.load(core::sync::atomic::Ordering::Acquire) != 0
    }

    pub fn is_nosymfollow(&self) -> bool {
        self.nosymfollow.load(Ordering::Acquire)
    }

    /// The flags this mount has now, as `mount(2)` bits: what a
    /// `mount_setattr` starts from.
    pub fn ms_flags(&self) -> usize {
        let bit = |set: bool, bit: usize| if set { bit } else { 0 };
        bit(self.is_read_only(), MS_RDONLY)
            | bit(self.is_nosuid(), MS_NOSUID)
            | bit(self.is_nodev(), MS_NODEV)
            | bit(self.is_noexec(), MS_NOEXEC)
            | bit(self.is_nodiratime(), MS_NODIRATIME)
            | bit(self.is_nosymfollow(), MS_NOSYMFOLLOW)
            | match *self.atime.lock() {
                AtimeMode::Never => MS_NOATIME,
                AtimeMode::Strict => MS_STRICTATIME,
                AtimeMode::Relatime => MS_RELATIME,
            }
    }
}

/// `MS_NOSYMFOLLOW`, from the flag word or the data string.
pub fn flags_nosymfollow(flags: usize, data: &str) -> bool {
    flags & MS_NOSYMFOLLOW != 0 || parse_option_flag(data, "nosymfollow")
}

/// The access-time mode a `mount(2)` asks for, from the bits or the words,
/// as `path_mount()` reads the bits: relatime by default, `MS_NOATIME` over
/// it, and `MS_STRICTATIME` over both (`mnt_flags &= ~(MNT_RELATIME |
/// MNT_NOATIME)`).
pub fn flags_atime(flags: usize, data: &str) -> AtimeMode {
    if flags & MS_STRICTATIME != 0 || parse_option_flag(data, "strictatime") {
        AtimeMode::Strict
    } else if flags & MS_NOATIME != 0 || parse_option_flag(data, "noatime") {
        AtimeMode::Never
    } else {
        AtimeMode::Relatime
    }
}

/// `MS_NODIRATIME`, from the flag word or the data string.
pub fn flags_nodiratime(flags: usize, data: &str) -> bool {
    flags & MS_NODIRATIME != 0 || parse_option_flag(data, "nodiratime")
}

/// Every word a line may carry about access times. They are all taken out
/// and the mount's own put back: `strictatime` has no word of its own in
/// `/proc/mounts`, and a caller's `relatime` on a mount that is `noatime`
/// is not what the mount is.
const ATIME_WORDS: [&str; 8] = [
    "atime",
    "noatime",
    "relatime",
    "norelatime",
    "strictatime",
    "nostrictatime",
    "diratime",
    "nodiratime",
];

/// What `show_mnt_opts` prints before the access-time words: `ro` or `rw`,
/// the superblock's flags, then `nosuid`, `nodev` and `noexec`.
const BEFORE_ATIME: [&str; 9] = [
    "rw", "ro", "sync", "dirsync", "mand", "lazytime", "nosuid", "nodev", "noexec",
];

/// `line` with its access-time words replaced by the ones of `atime` and
/// `nodiratime`, in `show_mnt_opts` order: `noatime`, `nodiratime`,
/// `relatime`; nothing for strictatime.
fn with_atime_words(line: &str, atime: AtimeMode, nodiratime: bool) -> alloc::string::String {
    use alloc::vec::Vec;
    let words: Vec<&str> = line
        .split(',')
        .map(str::trim)
        .filter(|w| !w.is_empty() && !ATIME_WORDS.contains(w))
        .collect();
    let at = words
        .iter()
        .take_while(|w| BEFORE_ATIME.contains(w))
        .count();
    let mut out: Vec<&str> = Vec::with_capacity(words.len() + 2);
    out.extend_from_slice(&words[..at]);
    if atime == AtimeMode::Never {
        out.push("noatime");
    }
    if nodiratime {
        out.push("nodiratime");
    }
    if atime == AtimeMode::Relatime {
        out.push("relatime");
    }
    out.extend_from_slice(&words[at..]);
    out.join(",")
}

pub fn flags_read_only(flags: usize, data: &str) -> bool {
    if flags & MS_RDONLY != 0 {
        return true;
    }
    parse_option_flag(data, "ro")
}

/// `MS_NOSUID`, from the flag word or from an `-o nosuid` in the data string.
/// Written like [`flags_read_only`] because it is the same question: both are
/// asked by a program that types the option one way or the other.
pub fn flags_nosuid(flags: usize, data: &str) -> bool {
    if flags & MS_NOSUID != 0 {
        return true;
    }
    parse_option_flag(data, "nosuid")
}

/// `MS_NOEXEC`, from the flag word or from an `-o noexec` in the data string.
pub fn flags_noexec(flags: usize, data: &str) -> bool {
    if flags & MS_NOEXEC != 0 {
        return true;
    }
    parse_option_flag(data, "noexec")
}

/// `MS_NODEV`, from the flag word or from an `-o nodev` in the data string.
pub fn flags_nodev(flags: usize, data: &str) -> bool {
    if flags & MS_NODEV != 0 {
        return true;
    }
    parse_option_flag(data, "nodev")
}

pub fn parse_option_flag(data: &str, key: &str) -> bool {
    for part in data.split(',') {
        let part = part.trim();
        if part == key {
            return true;
        }
        if let Some((k, v)) = part.split_once('=') {
            if k.trim() == key && (v.trim() == "1" || v.trim().eq_ignore_ascii_case("true")) {
                return true;
            }
        }
    }
    false
}

pub fn build_options_string(flags: usize, data: &str) -> alloc::string::String {
    use alloc::string::String;
    let mut opts = if flags_read_only(flags, data) {
        String::from("ro")
    } else {
        String::from("rw")
    };
    // Through the same `flags_*` predicates the behaviour is read from, not off
    // the flag bit alone: `mount -o nodev` puts the word in `data` and no bit in
    // `flags`, so the bit tests that used to be here printed `nodev` only for
    // half the ways of asking for it -- and the line reached `/proc/mounts`
    // anyway, because `data` is appended whole below. One question, one answer,
    // which is the rule [`MountState::from_options`] already states.
    if flags_nosuid(flags, data) {
        opts.push_str(",nosuid");
    }
    if flags_nodev(flags, data) {
        opts.push_str(",nodev");
    }
    if flags_noexec(flags, data) {
        opts.push_str(",noexec");
    }
    if flags_nosymfollow(flags, data) {
        opts.push_str(",nosymfollow");
    }
    // `MS_BIND` is what a call does, not what a mount is: Linux keeps no
    // word for it, and the line of a bind is the line of what it took.
    // The caller's own option string last, minus anything already said. The
    // flag-derived half above and `data` are two spellings of one request --
    // `mount -o ro,nosuid` arrives with both set -- so appending `data` whole
    // printed every shared option twice: a `mount -o remount,ro` left `ro,ro`
    // in `/proc/mounts`. Linux prints the mount's own flags and then lets the
    // filesystem add what is left (`show_mnt_opts` + `show_options`); neither
    // of them repeats the other.
    for part in data.split(',') {
        let part = part.trim();
        // `ro` and `rw` are one slot, and it has been filled: a `rw` copied
        // through next to the `ro` the flags asked for would say both.
        if part.is_empty() || part == "ro" || part == "rw" {
            continue;
        }
        if opts.split(',').any(|o| o == part) {
            continue;
        }
        opts.push(',');
        opts.push_str(part);
    }
    // The access-time words last of the mount's own, as Linux prints them:
    // `relatime` for every mount that asked for nothing, which is most.
    with_atime_words(
        &opts,
        flags_atime(flags, data),
        flags_nodiratime(flags, data),
    )
}

#[cfg(test)]
mod mount_option_tests {
    //! The mount options this kernel records and the ones it acts on, which
    //! were not the same set. `/proc/mounts` has always said `nosuid` for
    //! `/dev`, `/tmp`, `/run`, `/proc` and `/sys`, and every one of those
    //! mounts was given a state that had never heard of the word -- so a
    //! program that reads the line and believes it was reading a promise.

    use super::*;
    use crate::error::LxError;

    #[test]
    fn the_flag_numbers_are_the_ones_linux_uses() {
        // From `include/uapi/linux/mount.h`. Pinned against the literals: a
        // wrong number here is not a missing option, it is a different one.
        assert_eq!(MS_RDONLY, 1);
        assert_eq!(MS_NOSUID, 2);
        assert_eq!(MS_NODEV, 4);
        assert_eq!(MS_NOEXEC, 8);
        assert_eq!(MS_REMOUNT, 32);
        assert_eq!(MS_BIND, 4096);
        assert_eq!(MS_MOVE, 8192);
        assert_eq!(MNT_FORCE, 1);
        assert_eq!(MNT_DETACH, 2);
        assert_eq!(MNT_EXPIRE, 4);
        assert_eq!(UMOUNT_NOFOLLOW, 8);
    }

    #[test]
    fn nosuid_can_be_asked_for_either_way() {
        // `mount -o nosuid` reaches the kernel as a flag from util-linux and
        // as a word in the data string from a caller that passes its options
        // through -- both are how it is typed, so both are how it is read.
        assert!(flags_nosuid(MS_NOSUID, ""));
        assert!(flags_nosuid(0, "rw,nosuid,nodev"));
        assert!(flags_nosuid(0, "nosuid"));
        assert!(!flags_nosuid(0, "rw,nodev"));
        assert!(!flags_nosuid(0, ""));
    }

    #[test]
    fn a_word_that_merely_contains_nosuid_is_not_nosuid() {
        // The options string is a comma-separated list, not prose, and a
        // substring match would turn an unrelated option into a promise that
        // set-user-ID bits are off.
        assert!(!flags_nosuid(0, "nosuidx"));
        assert!(!flags_nosuid(0, "xnosuid"));
        assert!(!flags_nosuid(0, "errors=nosuid"));
    }

    #[test]
    fn the_state_and_the_line_are_read_from_the_same_arguments() {
        // This is the whole of the fix: the string in `/proc/mounts` and the
        // behaviour behind it both come out of one `(flags, data)` pair, so
        // no mount can say one thing and do another.
        for (flags, data) in [
            (0usize, "rw"),
            (MS_NOSUID, ""),
            (0, "nosuid"),
            (MS_RDONLY | MS_NOSUID, ""),
            (0, "ro,nosuid,nodev"),
            (MS_NOSUID, "ro"),
            (MS_NOEXEC, ""),
            (0, "noexec"),
            (MS_NODEV, ""),
            (0, "nodev"),
            (MS_NOSUID | MS_NODEV | MS_NOEXEC, "relatime"),
            (0, "rw,nosuid,nodev,noexec,relatime"),
        ] {
            let state = MountState::from_options(flags, data);
            let line = build_options_string(flags, data);
            // Every option the state carries, not just the two it started
            // with: `nodev` and `noexec` were printed and never recorded, so
            // this loop passed while the line promised what nothing enforced.
            for (word, held) in [
                ("ro", state.is_read_only()),
                ("nosuid", state.is_nosuid()),
                ("noexec", state.is_noexec()),
                ("nodev", state.is_nodev()),
            ] {
                assert_eq!(
                    held,
                    line.split(',').any(|o| o == word),
                    "state and line disagree about {} for ({:#x}, {:?}): {:?}",
                    word,
                    flags,
                    data,
                    line
                );
            }
        }
    }

    #[test]
    fn the_options_line_says_each_option_once() {
        // `mount -o remount,ro` reaches the kernel with MS_RDONLY set AND an
        // `ro` in the data string, because util-linux passes both. Appending
        // the data whole left `ro,ro` in `/proc/mounts`.
        assert_eq!(build_options_string(MS_RDONLY, "ro"), "ro,relatime");
        assert_eq!(build_options_string(0, "rw"), "rw,relatime");
        assert_eq!(
            build_options_string(MS_NOSUID, "nosuid"),
            "rw,nosuid,relatime"
        );
        assert_eq!(
            build_options_string(MS_NOSUID | MS_NODEV, "nosuid,nodev,relatime"),
            "rw,nosuid,nodev,relatime"
        );
    }

    #[test]
    fn the_options_line_keeps_what_only_the_caller_knows() {
        // The filesystem's own options are the reason the data string is
        // carried at all; dropping them would leave `/proc/mounts` unable to
        // say which subvolume or which codepage a mount was given.
        assert_eq!(
            build_options_string(0, "subvol=/@,compress=zstd"),
            "rw,relatime,subvol=/@,compress=zstd"
        );
        assert_eq!(build_options_string(MS_RDONLY, ""), "ro,relatime");
        assert_eq!(build_options_string(0, ""), "rw,relatime");
    }

    #[test]
    fn a_read_only_mount_does_not_also_claim_to_be_writable() {
        // `ro` and `rw` are one slot. A data string saying `rw` next to a
        // flag word saying MS_RDONLY is a contradiction, and the flag is the
        // one the write path is enforcing, so it is the one that gets said.
        assert_eq!(build_options_string(MS_RDONLY, "rw"), "ro,relatime");
    }

    #[test]
    fn a_remount_replaces_every_option_at_once() {
        // `do_remount()` sets the mount's attributes from the flags it was
        // given; an option not named is an option turned off. A remount that
        // moved only the read-only bit would leave `nosuid` on a mount whose
        // new line no longer says it -- the same disagreement, arriving later.
        let state = MountState::from_options(MS_NOSUID | MS_RDONLY, "");
        assert!(state.is_nosuid());
        assert!(state.is_read_only());
        state.apply_options(0, "rw");
        assert!(!state.is_nosuid(), "nosuid outlived the remount");
        assert!(!state.is_read_only(), "ro outlived the remount");
        state.apply_options(0, "ro,nosuid");
        assert!(state.is_nosuid());
        assert!(state.is_read_only());
    }

    #[test]
    /// `noexec` and `nodev` were parsed, printed and asked of nobody.
    ///
    /// `/proc` and `/sys` are registered `rw,nosuid,nodev,noexec,relatime` and
    /// have said exactly that in `/proc/mounts` since this kernel first had
    /// one; `/tmp`, `/run` and `/dev/shm` are registered `nodev`. Executing out
    /// of `/proc` worked, and a device node `mknod`ed in `/tmp` opened, because
    /// the only thing either word reached was the string.
    fn the_two_options_that_only_reached_proc_mounts() {
        let pseudo = MountState::from_options(0, "rw,nosuid,nodev,noexec,relatime");
        assert!(pseudo.is_noexec(), "noexec did not reach the state");
        assert!(pseudo.is_nodev(), "nodev did not reach the state");
        assert!(pseudo.is_nosuid());
        assert!(!pseudo.is_read_only());

        // And `/dev`, which must NOT be `nodev`: it is where the nodes live.
        let dev = MountState::from_options(0, "rw,nosuid");
        assert!(!dev.is_nodev(), "/dev would refuse every device node");
        assert!(!dev.is_noexec());
    }

    #[test]
    /// Either spelling, like `ro` and `nosuid`: a program types the option one
    /// way or the other, and `mount -o nodev` puts the word in the data string
    /// with no bit in the flag word at all.
    fn noexec_and_nodev_can_be_asked_for_either_way() {
        assert!(flags_noexec(MS_NOEXEC, ""));
        assert!(flags_noexec(0, "noexec"));
        assert!(flags_noexec(0, "rw,nosuid,noexec,relatime"));
        assert!(!flags_noexec(0, "rw,nosuid"));
        assert!(!flags_noexec(0, ""));

        assert!(flags_nodev(MS_NODEV, ""));
        assert!(flags_nodev(0, "nodev"));
        assert!(flags_nodev(0, "rw,nosuid,nodev,relatime"));
        assert!(!flags_nodev(0, "rw,nosuid"));
    }

    #[test]
    /// And a word that merely contains one is not one. `/proc/mounts` is a
    /// comma-separated list and the option is a whole element of it.
    fn a_word_that_merely_contains_the_option_is_not_the_option() {
        for data in ["noexecute", "xnoexec", "no-exec", "nodevice", "xnodev"] {
            assert!(!flags_noexec(0, data), "{:?} read as noexec", data);
            assert!(!flags_nodev(0, data), "{:?} read as nodev", data);
        }
    }

    #[test]
    /// A remount moves all four together. One left behind is a mount doing
    /// something its own line no longer says.
    fn a_remount_moves_the_new_options_too() {
        let state = MountState::from_options(MS_NOEXEC | MS_NODEV, "");
        assert!(state.is_noexec());
        assert!(state.is_nodev());
        state.apply_options(0, "rw");
        assert!(!state.is_noexec(), "noexec outlived the remount");
        assert!(!state.is_nodev(), "nodev outlived the remount");
        state.apply_options(0, "noexec,nodev");
        assert!(state.is_noexec());
        assert!(state.is_nodev());
        // One at a time, because moving them together is a weaker statement:
        // a remount that wired both to the same question would pass every
        // assertion above and still be wrong.
        state.apply_options(0, "noexec");
        assert!(state.is_noexec());
        assert!(!state.is_nodev(), "nodev followed noexec");
        state.apply_options(MS_NODEV, "");
        assert!(!state.is_noexec(), "noexec followed nodev");
        assert!(state.is_nodev());
    }

    #[test]
    /// The line says each of them once, whichever way they were asked for.
    fn the_options_line_says_the_new_options_once() {
        assert_eq!(
            build_options_string(MS_NOEXEC, "noexec"),
            "rw,noexec,relatime"
        );
        assert_eq!(build_options_string(MS_NODEV, "nodev"), "rw,nodev,relatime");
        assert_eq!(
            build_options_string(0, "rw,nosuid,nodev,noexec,relatime"),
            "rw,nosuid,nodev,noexec,relatime"
        );
        assert_eq!(
            build_options_string(MS_NOSUID | MS_NODEV | MS_NOEXEC, "relatime"),
            "rw,nosuid,nodev,noexec,relatime"
        );
    }

    // The atime half of the mount, written with the numbers rather than the
    // names: `include/uapi/linux/mount.h` (`MS_NOATIME` 1024, `MS_NODIRATIME`
    // 2048, `MS_RELATIME` 1 << 21, `MS_STRICTATIME` 1 << 24) and
    // `include/linux/statfs.h` (`ST_NOATIME` 0x400, `ST_NODIRATIME` 0x800,
    // `ST_RELATIME` 0x1000).

    #[test]
    /// `path_mount()`: "Default to relatime unless overriden". `statfs` and
    /// the line both say so, as Linux's do for every plain mount.
    fn a_plain_mount_is_relatime() {
        let state = MountState::from_options(0, "");
        assert_eq!(state.statfs_flags() & 0x1c00, 0x1000);
        assert_eq!(build_options_string(0, ""), "rw,relatime");
        assert_eq!(build_options_string(MS_RDONLY, ""), "ro,relatime");
        // `show_mnt_opts` order: nosuid, nodev, noexec, then the atime word,
        // then what the filesystem prints.
        assert_eq!(
            build_options_string(MS_NOSUID | MS_NODEV, "size=1m"),
            "rw,nosuid,nodev,relatime,size=1m"
        );
    }

    #[test]
    /// util-linux sends `-o noatime` as `MS_NOATIME` and not as the word, so
    /// the bit has to be read: it was dropped, and the line and `statfs` said
    /// nothing of a mount the caller had asked to keep no access times.
    fn ms_noatime_is_read_from_the_bit_and_from_the_word() {
        for (flags, data) in [(1024usize, ""), (0, "noatime"), (0, "rw,noatime")] {
            let state = MountState::from_options(flags, data);
            assert_eq!(
                state.statfs_flags() & 0x1c00,
                0x400,
                "({:#x}, {:?})",
                flags,
                data
            );
            let line = build_options_string(flags, data);
            assert!(line.split(',').any(|o| o == "noatime"), "{:?}", line);
            assert!(!line.split(',').any(|o| o == "relatime"), "{:?}", line);
        }
        assert_eq!(
            build_options_string(1024 | MS_NOSUID, ""),
            "rw,nosuid,noatime"
        );
    }

    #[test]
    /// `MS_STRICTATIME` clears relatime and noatime both (`mnt_flags &=
    /// ~(MNT_RELATIME | MNT_NOATIME)`), and `show_mnt_opts` has no word for
    /// it: the line says neither.
    fn strictatime_is_neither_word_and_neither_bit() {
        for (flags, data) in [
            (1usize << 24, ""),
            (0, "strictatime"),
            ((1 << 24) | 1024, ""),
            (1 << 24, "relatime"),
        ] {
            let state = MountState::from_options(flags, data);
            assert_eq!(
                state.statfs_flags() & 0x1400,
                0,
                "({:#x}, {:?})",
                flags,
                data
            );
            assert_eq!(
                build_options_string(flags, data),
                "rw",
                "({:#x}, {:?})",
                flags,
                data
            );
        }
        // `MS_RELATIME` itself is the default, asked for or not.
        assert_eq!(build_options_string(1 << 21, ""), "rw,relatime");
        assert_eq!(build_options_string(0, "relatime"), "rw,relatime");
    }

    #[test]
    /// `MNT_NODIRATIME` is a flag of its own, printed after `noatime` and
    /// before `relatime`.
    fn nodiratime_is_its_own_flag() {
        let state = MountState::from_options(2048, "");
        assert_eq!(state.statfs_flags() & 0x1c00, 0x800 | 0x1000);
        assert_eq!(build_options_string(2048, ""), "rw,nodiratime,relatime");
        assert_eq!(
            build_options_string(0, "nodiratime"),
            "rw,nodiratime,relatime"
        );
        assert_eq!(
            build_options_string(1024 | 2048, ""),
            "rw,noatime,nodiratime"
        );
    }

    #[test]
    /// A remount moves the atime mode with the rest: the flags it is given
    /// replace the mount's.
    fn a_remount_moves_the_atime_mode() {
        let state = MountState::from_options(0, "");
        state.apply_options(1024, "");
        assert_eq!(state.statfs_flags() & 0x1c00, 0x400);
        state.apply_options(0, "");
        assert_eq!(state.statfs_flags() & 0x1c00, 0x1000);
        state.apply_options(0, "nodiratime");
        assert_eq!(state.statfs_flags() & 0x1c00, 0x1800);
    }

    #[test]
    fn umount2_accepts_the_four_flags_it_knows() {
        for flags in [0, MNT_FORCE, MNT_DETACH, MNT_EXPIRE, UMOUNT_NOFOLLOW] {
            assert!(
                check_umount_flags(flags).is_ok(),
                "{:#x} should be accepted",
                flags
            );
        }
        assert!(check_umount_flags(MNT_FORCE | UMOUNT_NOFOLLOW).is_ok());
    }

    #[test]
    fn umount2_refuses_a_flag_it_does_not_know() {
        // `if (flags & ~(MNT_FORCE | MNT_DETACH | MNT_EXPIRE | UMOUNT_NOFOLLOW))
        // return -EINVAL`. Accepting an unknown bit is how a program comes to
        // believe the kernel did something it has never implemented.
        assert_eq!(check_umount_flags(16), Err(LxError::EINVAL));
        assert_eq!(check_umount_flags(usize::MAX), Err(LxError::EINVAL));
        assert_eq!(check_umount_flags(MNT_FORCE | 64), Err(LxError::EINVAL));
    }

    #[test]
    fn expiry_cannot_also_be_forced_or_lazy() {
        // `MNT_EXPIRE` means "unmount it if nobody has touched it since I last
        // asked", which is not a thing that can also be done forcibly or
        // lazily; Linux spells the pair out as EINVAL.
        assert_eq!(
            check_umount_flags(MNT_EXPIRE | MNT_FORCE),
            Err(LxError::EINVAL)
        );
        assert_eq!(
            check_umount_flags(MNT_EXPIRE | MNT_DETACH),
            Err(LxError::EINVAL)
        );
        assert!(check_umount_flags(MNT_EXPIRE | UMOUNT_NOFOLLOW).is_ok());
    }

    /// What a copy into a less privileged mount namespace locks
    /// (`lock_mnt_tree`): the mount itself, its access-time mode, and every
    /// one of the four flags **that is on**. A flag that is off is not
    /// locked, because there is nothing a sandbox could loosen about it.
    ///
    /// This is the half of the mount state that exists for security --
    /// without it a sandbox remounts read-write what the machine mounted
    /// read-only -- and it had no test of its own at all.
    #[test]
    fn a_copy_into_a_sandbox_locks_the_mount_its_atime_and_what_is_on() {
        let ro = MountState::from_options(MS_RDONLY | MS_NOSUID, "");
        ro.lock();
        let locks = ro.locks();
        assert!(locks & LOCKED != 0, "the mount goes only with its parent");
        assert!(locks & LOCK_ATIME != 0, "and its access-time mode is fixed");
        assert!(locks & LOCK_READONLY != 0, "read-only is locked");
        assert!(locks & LOCK_NOSUID != 0, "and so is nosuid");
        assert_eq!(
            locks & (LOCK_NODEV | LOCK_NOEXEC),
            0,
            "the two that are off are not"
        );

        let rw = MountState::from_options(0, "");
        rw.lock();
        assert_eq!(
            rw.locks(),
            LOCKED | LOCK_ATIME,
            "a mount with none of the four on locks only itself and its atime"
        );
    }

    /// A remount in the sandbox may change anything that is not locked, and
    /// may not clear a locked flag (`can_change_locked_flags`). The
    /// access-time mode counts: a locked one may be re-sent as it is, and
    /// not as another mode -- unless the filesystem keeps no access times at
    /// all, in which case there is nothing to change.
    #[test]
    fn a_remount_in_a_sandbox_cannot_loosen_a_locked_flag() {
        let state = MountState::from_options(MS_RDONLY | MS_NODEV, "");
        state.lock();
        assert!(
            state.remount_permitted(MS_RDONLY | MS_NODEV, ""),
            "the same options again"
        );
        assert!(
            state.remount_permitted(MS_RDONLY | MS_NODEV | MS_NOSUID, ""),
            "and tightening one that is not locked"
        );
        assert!(
            !state.remount_permitted(MS_NODEV, ""),
            "ro cannot be dropped"
        );
        assert!(!state.remount_permitted(MS_RDONLY, ""), "nor nodev");
        // The words are the same question as the bits.
        assert!(state.remount_permitted(0, "ro,nodev"));

        // The locked atime mode: relatime here, so another mode is refused.
        assert!(
            !state.remount_permitted(MS_RDONLY | MS_NODEV | MS_NOATIME, ""),
            "a locked relatime cannot become noatime"
        );
        assert!(
            !state.remount_permitted(MS_RDONLY | MS_NODEV | MS_STRICTATIME, ""),
            "nor strictatime"
        );
        // Unless the filesystem has no access times to move.
        let never = MountState::from_options(MS_RDONLY | MS_NODEV, "");
        never.set_keeps_no_atime();
        never.lock();
        assert!(
            never.remount_permitted(MS_RDONLY | MS_NODEV | MS_STRICTATIME, ""),
            "a filesystem that keeps no access times has no mode to lock"
        );
    }

    /// A bind takes the locks of what it binds (`clone_mnt`), and the caller
    /// takes [`LOCKED`] off the bind's own top -- only that one, because the
    /// rest are what the sandbox may not loosen.
    #[test]
    fn a_bind_takes_the_locks_of_what_it_binds_and_unlocks_only_its_own_top() {
        let source = MountState::from_options(MS_RDONLY | MS_NOEXEC, "");
        source.lock();
        let bind = MountState::from_options(0, "");
        bind.take_locks_from(&source);
        assert_eq!(bind.locks(), source.locks(), "every lock travels");
        assert!(bind.is_locked());
        bind.unlock_mount();
        assert!(!bind.is_locked(), "the top of a bind is not locked down");
        assert_eq!(
            bind.locks(),
            source.locks() & !LOCKED,
            "and nothing else was taken off with it"
        );
        assert!(bind.locks() & LOCK_READONLY != 0);
        assert!(bind.locks() & LOCK_ATIME != 0);
        // What it binds keeps its own.
        assert!(source.is_locked());
    }

    /// A bind takes the whole access-time half of what it binds, and
    /// `nodiratime` is part of it: through the line alone it would be read
    /// back from words, and a bind is not built from a line.
    #[test]
    fn a_bind_takes_the_nodiratime_of_what_it_binds() {
        let source = MountState::from_options(MS_NODIRATIME | MS_NOATIME, "");
        assert!(source.is_nodiratime());
        let bind = MountState::from_options(0, "");
        assert!(!bind.is_nodiratime());
        bind.take_atime_from(&source);
        assert!(bind.is_nodiratime(), "nodiratime travels with the mode");
        assert_eq!(bind.atime(), AtimeMode::Never);
    }

    /// `show_mnt_opts` prints the access-time words after `ro`/`rw` and the
    /// superblock's words and **before** everything the filesystem added, so
    /// where they go is a position in the line and not a count of the words
    /// that may precede them: a line whose filesystem options happen to
    /// repeat one of those words would otherwise push them further right
    /// every time it is rebuilt.
    #[test]
    fn the_atime_words_go_after_the_mount_flags_and_before_the_rest() {
        let state = MountState::from_options(MS_NOATIME, "");
        assert_eq!(
            state.line("rw,nosuid,nodev,errors=remount-ro"),
            "rw,nosuid,nodev,noatime,errors=remount-ro"
        );
        // A filesystem option that is one of the words `show_mnt_opts` puts
        // first does not move them: what comes before them stops at the
        // first word that is not one.
        assert_eq!(
            state.line("rw,nosuid,subvol=/home,nodev"),
            "rw,nosuid,noatime,subvol=/home,nodev",
            "the words go in at the first option that is not a mount flag"
        );
    }

    /// `-o key=value` is how a mount helper passes an option it was given as
    /// a word, and `nosuid=1` or `ro=true` is the same request as the word
    /// itself. Reading only `=1` leaves `ro=true` mounting read-write with a
    /// line that says `ro`.
    #[test]
    fn an_option_written_as_a_key_and_a_value_is_the_option() {
        for data in ["ro=1", "ro=true", "ro=TRUE", " ro = true "] {
            assert!(flags_read_only(0, data), "{:?} read as read-write", data);
        }
        for data in ["ro=0", "ro=false", "ro=yes", "ro="] {
            assert!(!flags_read_only(0, data), "{:?} read as read-only", data);
        }
        // And the key is the whole key, as the bare word is the whole word.
        for data in ["xro=1", "ro2=1", "readonly=true"] {
            assert!(!flags_read_only(0, data), "{:?} read as read-only", data);
        }
        assert!(flags_nosuid(0, "nosuid=true,nodev=0"));
        assert!(!flags_nodev(0, "nosuid=true,nodev=0"));
    }
}
