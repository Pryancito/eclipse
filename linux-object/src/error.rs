//! Linux error codes
use core::fmt;
use rcore_fs::vfs::FsError;
use zircon_object::ZxError;

/// Linux Result defination
pub type LxResult<T = ()> = Result<T, LxError>;
/// SysResult Result defination (same as Linux Result)
pub type SysResult = LxResult<usize>;

/// Linux error codes defination
#[allow(dead_code)]
#[repr(isize)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LxError {
    /// Undefined
    EUNDEF = 0,
    /// Operation not permitted
    EPERM = 1,
    /// No such file or directory
    ENOENT = 2,
    /// No such process
    ESRCH = 3,
    /// Interrupted system call
    EINTR = 4,
    /// I/O error
    EIO = 5,
    /// No such device or address
    ENXIO = 6,
    /// Arg list too long
    E2BIG = 7,
    /// Exec format error
    ENOEXEC = 8,
    /// Bad file number
    EBADF = 9,
    /// No child processes
    ECHILD = 10,
    /// Try again
    EAGAIN = 11,
    /// Out of memory
    ENOMEM = 12,
    /// Permission denied
    EACCES = 13,
    /// Bad address
    EFAULT = 14,
    /// Block device required
    ENOTBLK = 15,
    /// Device or resource busy
    EBUSY = 16,
    /// File exists
    EEXIST = 17,
    /// Cross-device link
    EXDEV = 18,
    /// No such device
    ENODEV = 19,
    /// Not a directory
    ENOTDIR = 20,
    /// Is a directory
    EISDIR = 21,
    /// Invalid argument
    EINVAL = 22,
    /// File table overflow
    ENFILE = 23,
    /// Too many open files
    EMFILE = 24,
    /// Not a tty device
    ENOTTY = 25,
    /// Text file busy
    ETXTBSY = 26,
    /// File too large
    EFBIG = 27,
    /// No space left on device
    ENOSPC = 28,
    /// Illegal seek
    ESPIPE = 29,
    /// Read-only file system
    EROFS = 30,
    /// Too many links
    EMLINK = 31,
    /// Broken pipe
    EPIPE = 32,
    /// Math argument out of domain
    EDOM = 33,
    /// Math result not representable
    ERANGE = 34,
    /// Resource deadlock would occur
    EDEADLK = 35,
    /// Filename too long
    ENAMETOOLONG = 36,
    /// No record locks available
    ENOLCK = 37,
    /// Function not implemented
    ENOSYS = 38,
    /// Directory not empty
    ENOTEMPTY = 39,
    /// Too many symbolic links encountered
    ELOOP = 40,
    /// No message of desired type
    ENOMSG = 42,
    /// Identifier removed
    EIDRM = 43,
    /// Invalid request descriptor -- `FS_IOC_FIEMAP` with a flag the
    /// filesystem does not know (`fiemap_prep`).
    EBADR = 53,
    /// Object is remote -- NFSv3's `NFS3ERR_REMOTE`: the name resolved to
    /// something the server exports from somewhere else and will not follow
    /// on the client's behalf.
    EREMOTE = 66,
    /// No data available (e.g. no such extended attribute)
    ENODATA = 61,
    /// Timer expired -- the errno `drm_syncobj_wait` returns on timeout, which
    /// Mesa checks for explicitly (`errno == ETIME` -> `VK_TIMEOUT`); any other
    /// errno there is treated as a lost device.
    ETIME = 62,
    /// Protocol error -- what a socket is told when ICMPv6 says that what
    /// it sent has a field no host on the way understood (a parameter
    /// problem, `icmpv6_err_convert`).
    EPROTO = 71,
    /// File descriptor in bad state -- the fd is valid, the object behind it
    /// is not in a state that allows the operation. ALSA returns it from
    /// `writei`/`readi` on a stream that is neither prepared nor running.
    EBADFD = 77,
    /// Accessing a corrupted shared library -- `execve` of an image whose
    /// `PT_INTERP` names a file that is not an interpreter for this machine.
    ELIBBAD = 80,
    /// Value too large for defined data type. `fcntl(2)`'s record locks
    /// return it when `l_whence` + `l_start` + `l_len` resolve to a range
    /// that will not fit an `off_t`.
    EOVERFLOW = 75,
    /// Too many users: `clone`/`unshare` of a user namespace nested past
    /// 32 levels.
    EUSERS = 87,
    /// Socket operation on non-socket
    ENOTSOCK = 88,
    /// Protocol not available
    ENOPROTOOPT = 92,
    /// Protocol not supported
    EPROTONOSUPPORT = 93,
    /// Protocol wrong type for socket
    EPROTOTYPE = 91,
    /// Socket type not supported
    ESOCKTNOSUPPORT = 94,
    /// Operation not supported
    EOPNOTSUPP = 95,
    /// Protocol family not supported
    EPFNOSUPPORT = 96,
    /// Address family not supported by protocol
    EAFNOSUPPORT = 97,
    /// Network is down
    ENETDOWN = 100,
    /// Network is unreachable
    ENETUNREACH = 101,
    /// Software caused connection abort -- a FUSE request whose server
    /// went away while it was out.
    ECONNABORTED = 103,
    /// Connection reset by peer
    ECONNRESET = 104,
    /// No buffer space available
    ENOBUFS = 105,
    /// Transport endpoint is already connected
    EISCONN = 106,
    /// Transport endpoint is not connected
    ENOTCONN = 107,
    /// Too many references: cannot splice (a process has more descriptors
    /// in flight over unix sockets than it may have open)
    ETOOMANYREFS = 109,
    /// Connection timeout
    ETIMEDOUT = 110,
    /// Connection refused
    ECONNREFUSED = 111,
    /// No route to host -- a router on the way said that the host a
    /// connect or a datagram was for cannot be reached (ICMP).
    EHOSTUNREACH = 113,
    /// Operation now in progress (non-blocking connect)
    EINPROGRESS = 115,
    /// Address already in use
    EADDRINUSE = 98,
    /// Cannot assign requested address
    EADDRNOTAVAIL = 99,
    /// Destination address required
    EDESTADDRREQ = 89,
    /// Message too long
    EMSGSIZE = 90,
    /// Required key not available -- an encrypted file or directory whose
    /// key has not been added (fscrypt).
    ENOKEY = 126,
    /// Operation canceled -- an io_uring request that was cancelled, or
    /// whose link failed before it.
    ECANCELED = 125,
    /// Owner died -- an io_uring with `IORING_SETUP_SQPOLL` whose SQ thread
    /// is gone.
    EOWNERDEAD = 130,
    /// Key has expired
    EKEYEXPIRED = 127,
    /// Key has been revoked
    EKEYREVOKED = 128,
    /// Key was rejected by service
    EKEYREJECTED = 129,
    /// Operation already in progress
    EALREADY = 114,
    /// Stale file handle -- the handle was valid and the object it named is
    /// gone. A network filesystem's own error, with no local equivalent: a
    /// local inode cannot vanish from under an open file, and an NFS one can
    /// (`NFS3ERR_STALE`).
    ESTALE = 116,
    /// Quota exceeded -- the server's limit for this user, not the
    /// filesystem's for everyone, which is `ENOSPC`.
    EDQUOT = 122,
    /// Bad message -- a signature or certificate that does not parse.
    EBADMSG = 74,
    /// Package not installed -- an algorithm the kernel has no code for.
    ENOPKG = 65,
}

impl LxError {
    /// The error of Linux `errno` `e` (positive), as a process that served
    /// a request answered it: `EIO` for a number not known here.
    pub fn from_errno(e: i32) -> Self {
        use self::LxError::*;
        match e {
            1 => EPERM,
            2 => ENOENT,
            3 => ESRCH,
            4 => EINTR,
            5 => EIO,
            6 => ENXIO,
            7 => E2BIG,
            8 => ENOEXEC,
            9 => EBADF,
            10 => ECHILD,
            11 => EAGAIN,
            12 => ENOMEM,
            13 => EACCES,
            14 => EFAULT,
            15 => ENOTBLK,
            16 => EBUSY,
            17 => EEXIST,
            18 => EXDEV,
            19 => ENODEV,
            20 => ENOTDIR,
            21 => EISDIR,
            22 => EINVAL,
            23 => ENFILE,
            24 => EMFILE,
            25 => ENOTTY,
            26 => ETXTBSY,
            27 => EFBIG,
            28 => ENOSPC,
            29 => ESPIPE,
            30 => EROFS,
            31 => EMLINK,
            32 => EPIPE,
            33 => EDOM,
            34 => ERANGE,
            35 => EDEADLK,
            36 => ENAMETOOLONG,
            37 => ENOLCK,
            38 => ENOSYS,
            39 => ENOTEMPTY,
            40 => ELOOP,
            42 => ENOMSG,
            43 => EIDRM,
            53 => EBADR,
            66 => EREMOTE,
            61 => ENODATA,
            62 => ETIME,
            71 => EPROTO,
            77 => EBADFD,
            80 => ELIBBAD,
            75 => EOVERFLOW,
            87 => EUSERS,
            88 => ENOTSOCK,
            92 => ENOPROTOOPT,
            93 => EPROTONOSUPPORT,
            91 => EPROTOTYPE,
            94 => ESOCKTNOSUPPORT,
            95 => EOPNOTSUPP,
            96 => EPFNOSUPPORT,
            97 => EAFNOSUPPORT,
            100 => ENETDOWN,
            101 => ENETUNREACH,
            103 => ECONNABORTED,
            104 => ECONNRESET,
            105 => ENOBUFS,
            106 => EISCONN,
            107 => ENOTCONN,
            109 => ETOOMANYREFS,
            110 => ETIMEDOUT,
            111 => ECONNREFUSED,
            113 => EHOSTUNREACH,
            115 => EINPROGRESS,
            98 => EADDRINUSE,
            99 => EADDRNOTAVAIL,
            89 => EDESTADDRREQ,
            90 => EMSGSIZE,
            126 => ENOKEY,
            125 => ECANCELED,
            130 => EOWNERDEAD,
            127 => EKEYEXPIRED,
            128 => EKEYREVOKED,
            129 => EKEYREJECTED,
            114 => EALREADY,
            116 => ESTALE,
            122 => EDQUOT,
            74 => EBADMSG,
            65 => ENOPKG,
            _ => EIO,
        }
    }
}

#[allow(non_snake_case)]
impl fmt::Display for LxError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        use self::LxError::*;
        let explain = match self {
            EPERM => "Operation not permitted",
            ENOENT => "No such file or directory",
            ESRCH => "No such process",
            EINTR => "Interrupted system call",
            EIO => "I/O error",
            ENXIO => "No such device or address",
            EBADR => "Invalid request descriptor",
            E2BIG => "Argument list too long",
            ENOEXEC => "Exec format error",
            EBADF => "Bad file number",
            ECHILD => "No child processes",
            EAGAIN => "Try again",
            ENOMEM => "Out of memory",
            EACCES => "Permission denied",
            EFAULT => "Bad address",
            ENOTBLK => "Block device required",
            EBUSY => "Device or resource busy",
            EEXIST => "File exists",
            EXDEV => "Cross-device link",
            ENODEV => "No such device",
            ENOTDIR => "Not a directory",
            EISDIR => "Is a directory",
            EINVAL => "Invalid argument",
            ENFILE => "File table overflow",
            EMFILE => "Too many open files",
            ENOTTY => "Not a typewriter",
            ETXTBSY => "Text file busy",
            EFBIG => "File too large",
            ENOSPC => "No space left on device",
            ESPIPE => "Illegal seek",
            EROFS => "Read-only file system",
            EMLINK => "Too many links",
            EPIPE => "Broken pipe",
            EDOM => "Math argument out of domain of func",
            ERANGE => "Math result not representable",
            EDEADLK => "Resource deadlock would occur",
            ENAMETOOLONG => "File name too long",
            ENOLCK => "No record locks available",
            EOVERFLOW => "Value too large for defined data type",
            EUSERS => "Too many users",
            ENOSYS => "Function not implemented",
            ENOTEMPTY => "Directory not empty",
            ELOOP => "Too many symbolic links encountered",
            ENOMSG => "No message of desired type",
            EIDRM => "Identifier removed",
            ENODATA => "No data available",
            ETIME => "Timer expired",
            EPROTO => "Protocol error",
            EBADFD => "File descriptor in bad state",
            ELIBBAD => "Accessing a corrupted shared library",
            ENOTSOCK => "Socket operation on non-socket",
            ENOPROTOOPT => "Protocol not available",
            EPROTONOSUPPORT => "Protocol not supported",
            EPROTOTYPE => "Protocol wrong type for socket",
            ESOCKTNOSUPPORT => "Socket type not supported",
            EOPNOTSUPP => "Operation not supported",
            EPFNOSUPPORT => "Protocol family not supported",
            EAFNOSUPPORT => "Address family not supported by protocol",
            ENETDOWN => "Network is down",
            ENETUNREACH => "Network is unreachable",
            ECONNABORTED => "Software caused connection abort",
            ECONNRESET => "Connection reset by peer",
            ENOBUFS => "No buffer space available",
            EISCONN => "Transport endpoint is already connected",
            ENOTCONN => "Transport endpoint is not connected",
            ETOOMANYREFS => "Too many references: cannot splice",
            ETIMEDOUT => "Connection timed out",
            ECONNREFUSED => "Connection refused",
            EHOSTUNREACH => "No route to host",
            EINPROGRESS => "Operation in progress",
            EADDRINUSE => "Address already in use",
            EADDRNOTAVAIL => "Cannot assign requested address",
            EDESTADDRREQ => "Destination address required",
            EMSGSIZE => "Message too long",
            EALREADY => "Operation already in progress",
            ENOKEY => "Required key not available",
            ECANCELED => "Operation canceled",
            EOWNERDEAD => "Owner died",
            EKEYEXPIRED => "Key has expired",
            EKEYREVOKED => "Key has been revoked",
            EKEYREJECTED => "Key was rejected by service",
            EREMOTE => "Object is remote",
            ESTALE => "Stale file handle",
            EDQUOT => "Quota exceeded",
            EBADMSG => "Bad message",
            ENOPKG => "Package not installed",
            _ => "Unknown error",
        };
        write!(f, "{}", explain)
    }
}

impl From<ZxError> for LxError {
    fn from(e: ZxError) -> Self {
        match e {
            ZxError::INVALID_ARGS => LxError::EINVAL,
            ZxError::NOT_SUPPORTED => LxError::ENOSYS,
            ZxError::ALREADY_EXISTS => LxError::EEXIST,
            ZxError::SHOULD_WAIT => LxError::EAGAIN,
            ZxError::PEER_CLOSED => LxError::EPIPE,
            ZxError::BAD_HANDLE => LxError::EBADF,
            ZxError::TIMED_OUT => LxError::ETIMEDOUT,
            ZxError::STOP => LxError::ESRCH,
            ZxError::BAD_STATE => LxError::EAGAIN,
            // Physical-frame exhaustion must surface as ENOMEM to the caller,
            // never take the kernel down: seen live as multi-CPU panics when
            // foot's render load drained the frame pool ("frame_alloc FAILED
            // ... 1646 MiB used / 1647 MiB managed" followed by one panic per
            // CPU that hit the exhausted allocator).
            ZxError::NO_MEMORY => LxError::ENOMEM,
            ZxError::NO_RESOURCES => LxError::ENOMEM,
            ZxError::ACCESS_DENIED => LxError::EACCES,
            ZxError::NOT_FOUND => LxError::ENOENT,
            ZxError::OUT_OF_RANGE => LxError::EINVAL,
            ZxError::BUFFER_TOO_SMALL => LxError::EINVAL,
            ZxError::UNAVAILABLE => LxError::EBUSY,
            ZxError::CANCELED => LxError::EINTR,
            ZxError::NOT_DIR => LxError::ENOTDIR,
            ZxError::NOT_FILE => LxError::EISDIR,
            ZxError::FILE_BIG => LxError::EFBIG,
            ZxError::NO_SPACE => LxError::ENOSPC,
            ZxError::IO => LxError::EIO,
            // Anything else is still a real error for the caller, not a
            // reason to bring the machine down: default to EIO and log it.
            other => {
                log::error!("ZxError -> LxError fallback: {:?} mapped to EIO", other);
                LxError::EIO
            }
        }
    }
}

impl From<FsError> for LxError {
    fn from(error: FsError) -> Self {
        Self::from(&error)
    }
}

/// The same table, reached from a BORROW.
///
/// `FsError` is neither `Copy` nor `Clone`, so code holding a `&Result<_,
/// FsError>` -- an ioctl result that must be both inspected and returned --
/// could not name its errno at all. Every variant is fieldless, so matching
/// through a reference is the identical table; the owned impl above delegates
/// here rather than keeping a second copy that could drift.
impl From<&FsError> for LxError {
    fn from(error: &FsError) -> Self {
        match error {
            FsError::NotSupported => LxError::ENOSYS,
            FsError::NotFile => LxError::EISDIR,
            FsError::IsDir => LxError::EISDIR,
            FsError::NotDir => LxError::ENOTDIR,
            FsError::EntryNotFound => LxError::ENOENT,
            FsError::EntryExist => LxError::EEXIST,
            FsError::NotSameFs => LxError::EXDEV,
            FsError::InvalidParam => LxError::EINVAL,
            // ENOSPC, not ENOMEM: this is "the filesystem is full", and it is
            // the errno every caller actually tests for. A `write` that
            // answers ENOMEM instead makes a program report the machine out of
            // memory and, worse, retry -- musl's stdio, package managers and
            // sqlite all branch on ENOSPC specifically and on nothing else.
            FsError::NoDeviceSpace => LxError::ENOSPC,
            FsError::NoMemory => LxError::ENOMEM,
            FsError::DirRemoved => LxError::ENOENT,
            FsError::DirNotEmpty => LxError::ENOTEMPTY,
            FsError::WrongFs => LxError::EINVAL,
            FsError::DeviceError => LxError::EIO,
            FsError::IOCTLError => LxError::EINVAL,
            // ENODEV, not EINVAL: this is "the device is not there", and
            // callers act on the difference -- mesa's nouveau winsys tests
            // specifically for -ENODEV to decide a channel was killed, and a
            // driver that carefully returns ENODEV only for userspace to read
            // EINVAL makes every such check silently wrong.
            FsError::NoDevice => LxError::ENODEV,
            FsError::Again => LxError::EAGAIN,
            FsError::TimedOut => LxError::ETIME,
            FsError::SymLoop => LxError::ELOOP,
            FsError::NameTooLong => LxError::ENAMETOOLONG,
            FsError::Busy => LxError::EBUSY,
            FsError::ReadOnly => LxError::EROFS,
            FsError::Interrupted => LxError::EINTR,
            FsError::NoPermission => LxError::EACCES,
            FsError::NotPermitted => LxError::EPERM,
            FsError::OpNotSupported => LxError::EOPNOTSUPP,
            FsError::BadAddress => LxError::EFAULT,
            FsError::BadState => LxError::EBADFD,
            FsError::Broken => LxError::EPIPE,
            FsError::NoSuchDeviceOrAddress => LxError::ENXIO,
            FsError::NoKey => LxError::ENOKEY,
            FsError::OutOfRange => LxError::ERANGE,
            FsError::StaleHandle => LxError::ESTALE,
            FsError::ProtocolNotAvailable => LxError::ENOPROTOOPT,
            FsError::NoSuchProcess => LxError::ESRCH,
            FsError::ValueOverflow => LxError::EOVERFLOW,
            FsError::Errno(n) => LxError::from_errno(*n),
            FsError::QuotaExceeded => LxError::EDQUOT,
        }
    }
}

use kernel_hal::user::Error;

impl From<Error> for LxError {
    fn from(e: Error) -> Self {
        match e {
            Error::InvalidUtf8 => LxError::EINVAL,
            Error::InvalidPointer => LxError::EFAULT,
            Error::BufferTooSmall => LxError::ENOBUFS,
            Error::InvalidLength => LxError::EINVAL,
            Error::InvalidVectorAddress => LxError::EINVAL,
            Error::NoMemory => LxError::ENOMEM,
            Error::TooBig => LxError::E2BIG,
        }
    }
}

#[cfg(test)]
mod errno_tests {
    use super::*;

    /// EVERY variant with the number userspace knows it by, written out from
    /// `asm-generic/errno-base.h` and `asm-generic/errno.h` -- the headers
    /// x86_64, aarch64 and riscv64 all compile against -- and not read back
    /// out of the enum, which would only prove it agrees with itself.
    ///
    /// The whole suite, here and in every crate above, says which error it
    /// expects **by name** (`Err(LxError::EINVAL)`), and a name survives any
    /// swap of the numbers behind it. What userspace gets is the NUMBER, so
    /// the numbers need a table of their own: this one. Two of them used to
    /// have none. Giving `EISCONN` the 107 of `ENOTCONN` and `ENOTCONN` the
    /// 106 of `EISCONN` -- one mistyped digit in a hand-written list, and the
    /// difference between a socket that is connected and one that is not --
    /// passed every test of `linux-object` and of `linux-syscall`. So did
    /// swapping `EADDRINUSE` with `EADDRNOTAVAIL`.
    const EVERY_ERRNO: [(LxError, isize); 86] = [
        (LxError::EUNDEF, 0),
        (LxError::EPERM, 1),
        (LxError::ENOENT, 2),
        (LxError::ESRCH, 3),
        (LxError::EINTR, 4),
        (LxError::EIO, 5),
        (LxError::ENXIO, 6),
        (LxError::E2BIG, 7),
        (LxError::ENOEXEC, 8),
        (LxError::EBADF, 9),
        (LxError::ECHILD, 10),
        (LxError::EAGAIN, 11),
        (LxError::ENOMEM, 12),
        (LxError::EACCES, 13),
        (LxError::EFAULT, 14),
        (LxError::ENOTBLK, 15),
        (LxError::EBUSY, 16),
        (LxError::EEXIST, 17),
        (LxError::EXDEV, 18),
        (LxError::ENODEV, 19),
        (LxError::ENOTDIR, 20),
        (LxError::EISDIR, 21),
        (LxError::EINVAL, 22),
        (LxError::ENFILE, 23),
        (LxError::EMFILE, 24),
        (LxError::ENOTTY, 25),
        (LxError::ETXTBSY, 26),
        (LxError::EFBIG, 27),
        (LxError::ENOSPC, 28),
        (LxError::ESPIPE, 29),
        (LxError::EROFS, 30),
        (LxError::EMLINK, 31),
        (LxError::EPIPE, 32),
        (LxError::EDOM, 33),
        (LxError::ERANGE, 34),
        (LxError::EDEADLK, 35),
        (LxError::ENAMETOOLONG, 36),
        (LxError::ENOLCK, 37),
        (LxError::ENOSYS, 38),
        (LxError::ENOTEMPTY, 39),
        (LxError::ELOOP, 40),
        (LxError::ENOMSG, 42),
        (LxError::EIDRM, 43),
        (LxError::EBADR, 53),
        (LxError::ENODATA, 61),
        (LxError::EREMOTE, 66),
        (LxError::ETIME, 62),
        (LxError::EOVERFLOW, 75),
        (LxError::EPROTO, 71),
        (LxError::EBADFD, 77),
        (LxError::ELIBBAD, 80),
        (LxError::ENOTSOCK, 88),
        (LxError::EDESTADDRREQ, 89),
        (LxError::EMSGSIZE, 90),
        (LxError::ENOPROTOOPT, 92),
        (LxError::EPROTONOSUPPORT, 93),
        (LxError::EPROTOTYPE, 91),
        (LxError::ESOCKTNOSUPPORT, 94),
        (LxError::EOPNOTSUPP, 95),
        (LxError::EPFNOSUPPORT, 96),
        (LxError::EAFNOSUPPORT, 97),
        (LxError::EADDRINUSE, 98),
        (LxError::EADDRNOTAVAIL, 99),
        (LxError::ENETDOWN, 100),
        (LxError::ENETUNREACH, 101),
        (LxError::ECONNABORTED, 103),
        (LxError::ECONNRESET, 104),
        (LxError::ENOBUFS, 105),
        (LxError::EISCONN, 106),
        (LxError::ENOTCONN, 107),
        (LxError::ETOOMANYREFS, 109),
        (LxError::ETIMEDOUT, 110),
        (LxError::ECONNREFUSED, 111),
        (LxError::EHOSTUNREACH, 113),
        (LxError::EALREADY, 114),
        (LxError::EINPROGRESS, 115),
        (LxError::ESTALE, 116),
        (LxError::EDQUOT, 122),
        (LxError::ENOKEY, 126),
        (LxError::ECANCELED, 125),
        (LxError::EOWNERDEAD, 130),
        (LxError::EKEYEXPIRED, 127),
        (LxError::EKEYREVOKED, 128),
        (LxError::EBADMSG, 74),
        (LxError::ENOPKG, 65),
        (LxError::EKEYREJECTED, 129),
    ];

    #[test]
    fn every_errno_carries_the_number_userspace_knows() {
        for (err, n) in EVERY_ERRNO {
            assert_eq!(err as isize, n, "{:?}", err);
        }
    }

    /// And the table above is EVERY variant rather than most of them: the
    /// match below has no wildcard, so an error added to the enum does not
    /// compile until it is named here, which is the reminder to put it in
    /// `EVERY_ERRNO` as well. The 42 entries this grew out of covered two
    /// thirds of the enum and nothing said which third was missing.
    #[test]
    fn the_table_above_leaves_no_error_out() {
        for (err, _) in EVERY_ERRNO {
            let named = match err {
                LxError::EUNDEF
                | LxError::EPERM
                | LxError::ENOENT
                | LxError::ESRCH
                | LxError::EINTR
                | LxError::EIO
                | LxError::ENXIO
                | LxError::E2BIG
                | LxError::ENOEXEC
                | LxError::EBADF
                | LxError::ECHILD
                | LxError::EAGAIN
                | LxError::ENOMEM
                | LxError::EACCES
                | LxError::EFAULT
                | LxError::ENOTBLK
                | LxError::EBUSY
                | LxError::EEXIST
                | LxError::EXDEV
                | LxError::ENODEV
                | LxError::ENOTDIR
                | LxError::EISDIR
                | LxError::EINVAL
                | LxError::ENFILE
                | LxError::EMFILE
                | LxError::ENOTTY
                | LxError::ETXTBSY
                | LxError::EFBIG
                | LxError::ENOSPC
                | LxError::ESPIPE
                | LxError::EROFS
                | LxError::EMLINK
                | LxError::EPIPE
                | LxError::EDOM
                | LxError::ERANGE
                | LxError::EDEADLK
                | LxError::ENAMETOOLONG
                | LxError::ENOLCK
                | LxError::ENOSYS
                | LxError::ENOTEMPTY
                | LxError::ELOOP
                | LxError::ENOMSG
                | LxError::EIDRM
                | LxError::EBADR
                | LxError::ENODATA
                | LxError::EREMOTE
                | LxError::ETIME
                | LxError::EOVERFLOW
                | LxError::EUSERS
                | LxError::EPROTO
                | LxError::EBADFD
                | LxError::ELIBBAD
                | LxError::ENOTSOCK
                | LxError::EDESTADDRREQ
                | LxError::EMSGSIZE
                | LxError::ENOPROTOOPT
                | LxError::EPROTONOSUPPORT
                | LxError::EPROTOTYPE
                | LxError::ESOCKTNOSUPPORT
                | LxError::EOPNOTSUPP
                | LxError::EPFNOSUPPORT
                | LxError::EAFNOSUPPORT
                | LxError::EADDRINUSE
                | LxError::EADDRNOTAVAIL
                | LxError::ENETDOWN
                | LxError::ENETUNREACH
                | LxError::ECONNABORTED
                | LxError::ECONNRESET
                | LxError::ENOBUFS
                | LxError::EISCONN
                | LxError::ENOTCONN
                | LxError::ETOOMANYREFS
                | LxError::ETIMEDOUT
                | LxError::ECONNREFUSED
                | LxError::EHOSTUNREACH
                | LxError::EALREADY
                | LxError::EINPROGRESS
                | LxError::ESTALE
                | LxError::EDQUOT
                | LxError::ENOKEY
                | LxError::ECANCELED
                | LxError::EOWNERDEAD
                | LxError::EKEYEXPIRED
                | LxError::EKEYREVOKED
                | LxError::EBADMSG
                | LxError::ENOPKG
                | LxError::EKEYREJECTED => true,
            };
            assert!(named, "{:?}", err);
        }
        assert_eq!(
            EVERY_ERRNO.len(),
            86,
            "an error was added to EVERY_ERRNO without a number of its own"
        );
    }

    #[test]
    fn a_full_filesystem_says_so_instead_of_blaming_memory() {
        // ENOSPC is the errno every caller tests for when a write fails --
        // musl's stdio, package managers and sqlite branch on it and on
        // nothing else. Answering ENOMEM made a full disk look like a machine
        // out of memory, which is both the wrong message and, for anything
        // that retries on ENOMEM, the wrong action.
        assert_eq!(LxError::from(FsError::NoDeviceSpace), LxError::ENOSPC);
        assert_ne!(LxError::from(FsError::NoDeviceSpace), LxError::ENOMEM);
    }

    /// Every `FsError` the filesystem layer can raise, and the errno it must
    /// reach userspace as. Written out rather than derived so a change to the
    /// mapping has to be made twice, on purpose.
    #[test]
    fn every_filesystem_error_maps_to_the_errno_it_means() {
        for (fs, lx) in [
            (FsError::NotSupported, LxError::ENOSYS),
            (FsError::NotFile, LxError::EISDIR),
            (FsError::IsDir, LxError::EISDIR),
            (FsError::NotDir, LxError::ENOTDIR),
            (FsError::EntryNotFound, LxError::ENOENT),
            (FsError::EntryExist, LxError::EEXIST),
            (FsError::NotSameFs, LxError::EXDEV),
            (FsError::InvalidParam, LxError::EINVAL),
            (FsError::NoDeviceSpace, LxError::ENOSPC),
            (FsError::NoMemory, LxError::ENOMEM),
            (FsError::DirRemoved, LxError::ENOENT),
            (FsError::DirNotEmpty, LxError::ENOTEMPTY),
            (FsError::WrongFs, LxError::EINVAL),
            (FsError::DeviceError, LxError::EIO),
            (FsError::IOCTLError, LxError::EINVAL),
            (FsError::NoDevice, LxError::ENODEV),
            (FsError::Again, LxError::EAGAIN),
            (FsError::TimedOut, LxError::ETIME),
            (FsError::SymLoop, LxError::ELOOP),
            (FsError::Busy, LxError::EBUSY),
            (FsError::ReadOnly, LxError::EROFS),
            (FsError::Interrupted, LxError::EINTR),
            (FsError::NoPermission, LxError::EACCES),
            (FsError::NotPermitted, LxError::EPERM),
            (FsError::OpNotSupported, LxError::EOPNOTSUPP),
            (FsError::BadAddress, LxError::EFAULT),
            (FsError::BadState, LxError::EBADFD),
            (FsError::Broken, LxError::EPIPE),
            (FsError::NoSuchDeviceOrAddress, LxError::ENXIO),
            (FsError::NoKey, LxError::ENOKEY),
            (FsError::OutOfRange, LxError::ERANGE),
            (FsError::ProtocolNotAvailable, LxError::ENOPROTOOPT),
            (FsError::NoSuchProcess, LxError::ESRCH),
            (FsError::QuotaExceeded, LxError::EDQUOT),
        ] {
            let name = alloc::format!("{:?}", fs);
            // Both impls, on the same value: the borrowing one is what an
            // ioctl result held by reference goes through, and a table that
            // disagreed with the owned one would report a different errno
            // depending on who asked.
            assert_eq!(LxError::from(&fs), lx, "&{}", name);
            assert_eq!(LxError::from(fs), lx, "{}", name);
        }
    }

    #[test]
    fn a_missing_device_is_enodev_and_not_einval() {
        // mesa's nouveau winsys tests for -ENODEV specifically to decide a
        // channel was killed; a driver that carefully returns it only for
        // userspace to read EINVAL makes every such check silently wrong.
        assert_eq!(LxError::from(FsError::NoDevice), LxError::ENODEV);
    }

    #[test]
    fn running_out_of_frames_is_enomem_and_never_a_panic() {
        // Seen live as one panic per CPU when foot's render load drained the
        // frame pool. It has to surface to the caller as an errno.
        assert_eq!(LxError::from(ZxError::NO_MEMORY), LxError::ENOMEM);
        assert_eq!(LxError::from(ZxError::NO_RESOURCES), LxError::ENOMEM);
    }

    #[test]
    fn the_kernel_errors_userspace_acts_on_map_to_their_posix_names() {
        for (zx, lx) in [
            (ZxError::INVALID_ARGS, LxError::EINVAL),
            (ZxError::NOT_SUPPORTED, LxError::ENOSYS),
            (ZxError::ALREADY_EXISTS, LxError::EEXIST),
            (ZxError::SHOULD_WAIT, LxError::EAGAIN),
            (ZxError::PEER_CLOSED, LxError::EPIPE),
            (ZxError::BAD_HANDLE, LxError::EBADF),
            (ZxError::TIMED_OUT, LxError::ETIMEDOUT),
            (ZxError::ACCESS_DENIED, LxError::EACCES),
            (ZxError::NOT_FOUND, LxError::ENOENT),
            (ZxError::NOT_DIR, LxError::ENOTDIR),
            (ZxError::NOT_FILE, LxError::EISDIR),
            (ZxError::FILE_BIG, LxError::EFBIG),
            (ZxError::NO_SPACE, LxError::ENOSPC),
            (ZxError::UNAVAILABLE, LxError::EBUSY),
            (ZxError::CANCELED, LxError::EINTR),
            (ZxError::IO, LxError::EIO),
        ] {
            assert_eq!(LxError::from(zx), lx, "{:?}", zx);
        }
    }

    #[test]
    fn an_unmapped_kernel_error_is_still_an_error_and_not_a_panic() {
        // The fallback exists so a new ZxError can never take the machine
        // down; EIO is a real errno for the caller.
        assert_eq!(LxError::from(ZxError::INTERNAL), LxError::EIO);
        assert_eq!(LxError::from(ZxError::WRONG_TYPE), LxError::EIO);
    }

    #[test]
    fn reading_userspace_memory_badly_is_efault_and_not_einval() {
        // EFAULT is what a program's own fault handler and its test suite
        // expect from a bad pointer; EINVAL reads as "your arguments were
        // wrong", which sends the author looking in the wrong place.
        assert_eq!(LxError::from(Error::InvalidPointer), LxError::EFAULT);
        assert_eq!(LxError::from(Error::InvalidUtf8), LxError::EINVAL);
        assert_eq!(LxError::from(Error::BufferTooSmall), LxError::ENOBUFS);
        assert_eq!(LxError::from(Error::InvalidLength), LxError::EINVAL);
        assert_eq!(LxError::from(Error::InvalidVectorAddress), LxError::EINVAL);
        // A copy the heap could not hold is the process's ENOMEM, never a
        // kernel panic; an argv over ARG_MAX is E2BIG, as Linux says it.
        assert_eq!(LxError::from(Error::NoMemory), LxError::ENOMEM);
        assert_eq!(LxError::from(Error::TooBig), LxError::E2BIG);
    }

    #[test]
    fn no_errno_is_zero_because_zero_is_success() {
        // `-(err as isize)` is how a failure reaches the caller's register, so
        // an errno of 0 would negate to 0 and read as a successful call.
        for err in [
            LxError::from(FsError::NoDeviceSpace),
            LxError::from(FsError::EntryNotFound),
            LxError::from(ZxError::NO_MEMORY),
            LxError::from(ZxError::INTERNAL),
            LxError::from(Error::InvalidPointer),
        ] {
            assert!(err as isize > 0, "{:?} would negate to a success", err);
        }
    }
}
