// core

use core::{cmp::min, mem::size_of};

// crate
use crate::error::{LxError, LxResult};
// use crate::net::Endpoint;

// smoltcp
pub use zcore_drivers::wire::{IpAddress, Ipv4Address, Ipv6Address};

use crate::net::*;
use kernel_hal::user::{UserInOutPtr, UserOutPtr};
// use numeric_enum_macro::numeric_enum;
use super::MsgHdr;

/// missing documentation
#[repr(C)]
#[derive(Clone, Copy)]
pub union SockAddr {
    /// missing documentation
    pub family: u16,
    /// missing documentation
    pub addr_in: SockAddrIn,
    /// missing documentation
    pub addr_in6: SockAddrIn6,
    /// missing documentation
    pub addr_un: SockAddrUn,
    /// missing documentation
    pub addr_ll: SockAddrLl,
    /// missing documentation
    pub addr_nl: SockAddrNl,
    /// missing documentation
    pub addr_ph: SockAddrPlaceholder,
}

/// missing documentation
#[derive(Clone, Copy)]
#[repr(C)]
pub struct SockAddrIn6 {
    pub sin6_family: u16,
    pub sin6_port: u16,
    pub sin6_flowinfo: u32,
    pub sin6_addr: [u8; 16],
    pub sin6_scope_id: u32,
}

/// missing documentation
#[derive(Clone, Copy)]
#[repr(C)]
pub struct SockAddrIn {
    /// missing documentation
    pub sin_family: u16,
    /// missing documentation
    pub sin_port: u16,
    /// missing documentation
    pub sin_addr: u32,
    /// missing documentation
    pub sin_zero: [u8; 8],
}

/// missing documentation
#[derive(Clone, Copy)]
#[repr(C)]
pub struct SockAddrUn {
    /// missing documentation
    pub sun_family: u16,
    /// missing documentation
    pub sun_path: [u8; 108],
}

/// missing documentation
#[derive(Clone, Copy)]
#[repr(C)]
pub struct SockAddrLl {
    /// missing documentation
    pub sll_family: u16,
    /// missing documentation
    pub sll_protocol: u16,
    /// missing documentation
    pub sll_ifindex: u32,
    /// missing documentation
    pub sll_hatype: u16,
    /// missing documentation
    pub sll_pkttype: u8,
    /// missing documentation
    pub sll_halen: u8,
    /// missing documentation
    pub sll_addr: [u8; 8],
}

/// missing documentation
#[derive(Clone, Copy)]
#[repr(C)]
pub struct SockAddrNl {
    nl_family: u16,
    nl_pad: u16,
    nl_pid: u32,
    nl_groups: u32,
}

/// missing documentation
#[derive(Clone, Copy)]
#[repr(C)]
pub struct SockAddrPlaceholder {
    /// missing documentation
    pub family: u16,
    /// missing documentation
    pub data: [u8; 14],
}

// ============= Endpoint =============

use zcore_drivers::wire::IpEndpoint;

/// missing documentation
#[derive(Clone, Debug)]
pub enum Endpoint {
    /// missing documentation
    Ip(IpEndpoint),
    /// missing documentation
    LinkLevel(LinkLevelEndpoint),
    /// missing documentation
    Netlink(NetlinkEndpoint),
    /// missing documentation
    Unix(alloc::string::String),
}

/// missing documentation
#[derive(Clone, Debug)]
pub struct LinkLevelEndpoint {
    /// missing documentation
    pub interface_index: usize,
    /// Hardware address (e.g. MAC)
    pub addr: [u8; 8],
    /// Hardware address length
    pub halen: u8,
    /// Protocol (host-endian)
    pub protocol: u16,
    /// `sll_pkttype` of a frame received: `PACKET_HOST` (0), or
    /// `PACKET_OUTGOING` (4) for one this machine sent.
    pub pkttype: u8,
    /// `sll_hatype`, when the interface says (`ARPHRD_NONE` for a TUN
    /// device); 0 lets the address tell Ethernet from the loopback.
    pub hatype: u16,
}

impl LinkLevelEndpoint {
    /// missing documentation
    pub fn new(ifindex: usize) -> Self {
        LinkLevelEndpoint {
            interface_index: ifindex,
            addr: [0; 8],
            halen: 0,
            protocol: 0,
            pkttype: 0,
            hatype: 0,
        }
    }
}

/// missing documentation
#[derive(Debug, Clone, Copy)]
pub struct NetlinkEndpoint {
    /// missing documentation
    pub port_id: u32,
    /// missing documentation
    pub multicast_groups_mask: u32,
}

impl NetlinkEndpoint {
    /// missing documentation
    pub fn new(port_id: u32, multicast_groups_mask: u32) -> Self {
        NetlinkEndpoint {
            port_id,
            multicast_groups_mask,
        }
    }
}

// ============= Endpoint =============

impl From<Endpoint> for SockAddr {
    fn from(endpoint: Endpoint) -> Self {
        #[allow(warnings)]
        if let Endpoint::Ip(ip) = endpoint {
            match ip.addr {
                IpAddress::Ipv4(ipv4) => SockAddr {
                    addr_in: SockAddrIn {
                        sin_family: AddressFamily::Internet.into(),
                        sin_port: u16::to_be(ip.port),
                        sin_addr: u32::to_be(u32::from_be_bytes(ipv4.0)),
                        sin_zero: [0; 8],
                    },
                },
                IpAddress::Ipv6(ipv6) => SockAddr {
                    addr_in6: SockAddrIn6 {
                        sin6_family: AddressFamily::Internet6.into(),
                        sin6_port: u16::to_be(ip.port),
                        sin6_flowinfo: 0,
                        sin6_addr: ipv6.0,
                        // Which link an address of a link is of, as
                        // Linux says it; of the others, nothing.
                        sin6_scope_id: if ipv6.is_link_local() {
                            crate::net::link_scope_index()
                        } else {
                            0
                        },
                    },
                },
                IpAddress::Unspecified | _ => SockAddr {
                    addr_in: SockAddrIn {
                        sin_family: AddressFamily::Internet.into(),
                        sin_port: u16::to_be(ip.port),
                        sin_addr: 0,
                        sin_zero: [0; 8],
                    },
                },
            }
        } else if let Endpoint::LinkLevel(link_level) = endpoint {
            let mut sll_addr = [0u8; 8];
            sll_addr.copy_from_slice(&link_level.addr);
            // What carries a hardware address is not the loopback,
            // whatever its index: on a machine whose card is listed
            // first, every frame `arping` read off `eth0` said it came by
            // a loopback, and it counted no answer.
            let hatype = if link_level.hatype != 0 {
                link_level.hatype
            } else if link_level.halen == 0 && link_level.interface_index == 1 {
                ARPHRD_LOOPBACK
            } else {
                ARPHRD_ETHER
            };
            SockAddr {
                addr_ll: SockAddrLl {
                    sll_family: AddressFamily::Packet.into(),
                    sll_protocol: link_level.protocol.to_be(),
                    sll_ifindex: link_level.interface_index as u32,
                    sll_hatype: hatype,
                    sll_pkttype: link_level.pkttype,
                    sll_halen: link_level.halen,
                    sll_addr,
                },
            }
        } else if let Endpoint::Netlink(netlink) = endpoint {
            SockAddr {
                addr_nl: SockAddrNl {
                    nl_family: AddressFamily::Netlink.into(),
                    nl_pad: 0,
                    nl_pid: netlink.port_id,
                    nl_groups: netlink.multicast_groups_mask,
                },
            }
        } else if let Endpoint::Unix(path) = endpoint {
            let mut addr_un = SockAddrUn {
                sun_family: AddressFamily::Unix.into(),
                sun_path: [0; 108],
            };
            // The bytes the name stands for: a `sun_path` that was not UTF-8
            // comes in carried with `user_path`'s escapes (below) and goes back
            // out in `getsockname`/`accept` as itself.
            let bytes = kernel_hal::user_path::path_to_bytes(&path);
            // `sun_path` is 108 bytes, but how many of them a name may use
            // depends on which kind of name it is. A PATHNAME socket is
            // NUL-terminated inside `sun_path`, so at most 107 characters fit.
            // An ABSTRACT one is not terminated at all -- its length travels in
            // `addrlen` -- so all 108 are usable: the leading NUL plus a name of
            // up to 107 bytes. Capping both at 107 silently dropped the last
            // byte of a maximal abstract name.
            let cap = if bytes.first() == Some(&0) { 108 } else { 107 };
            let len = min(bytes.len(), cap);
            addr_un.sun_path[..len].copy_from_slice(&bytes[..len]);
            SockAddr { addr_un }
        } else {
            // Fallback: return an unspecified address instead of panicking.
            warn!("[socket_address] From<Endpoint>: unrecognised endpoint variant, returning UNSPECIFIED");
            SockAddr {
                addr_ph: SockAddrPlaceholder {
                    family: 0,
                    data: [0; 14],
                },
            }
        }
    }
}

/// missing documentation
pub fn sockaddr_to_endpoint(addr: SockAddr, len: usize) -> Result<Endpoint, LxError> {
    if len < size_of::<u16>() {
        return Err(LxError::EINVAL);
    }
    // let addr = unsafe { vm.check_read_ptr(addr)? };
    if len < addr.len()? {
        return Err(LxError::EINVAL);
    }
    #[allow(unsafe_code)]
    unsafe {
        match AddressFamily::from(addr.family) {
            AddressFamily::Internet => {
                let port = u16::from_be(addr.addr_in.sin_port);
                let addr = IpAddress::from(Ipv4Address::from_bytes(
                    &u32::from_be(addr.addr_in.sin_addr).to_be_bytes()[..],
                ));
                Ok(Endpoint::Ip((addr, port).into()))
            }
            AddressFamily::Internet6 => {
                let port = u16::from_be(addr.addr_in6.sin6_port);
                let addr = IpAddress::Ipv6(Ipv6Address::from_bytes(&addr.addr_in6.sin6_addr));
                Ok(Endpoint::Ip((addr, port).into()))
            }
            AddressFamily::Packet => {
                let mut endpoint = LinkLevelEndpoint::new(addr.addr_ll.sll_ifindex as usize);
                endpoint.halen = addr.addr_ll.sll_halen;
                endpoint.addr.copy_from_slice(&addr.addr_ll.sll_addr);
                endpoint.protocol = u16::from_be(addr.addr_ll.sll_protocol);
                Ok(Endpoint::LinkLevel(endpoint))
            }
            AddressFamily::Netlink => Ok(Endpoint::Netlink(NetlinkEndpoint::new(
                addr.addr_nl.nl_pid,
                addr.addr_nl.nl_groups,
            ))),
            AddressFamily::Unix => {
                let path = {
                    // Number of `sun_path` bytes the caller actually supplied.
                    let avail = if len > 2 {
                        core::cmp::min(len - 2, 108)
                    } else {
                        0
                    };
                    let sun_path = &addr.addr_un.sun_path[..avail];
                    if avail == 0 {
                        // Autobind / unnamed socket.
                        alloc::string::String::new()
                    } else if sun_path[0] == 0 {
                        // Abstract-namespace socket: `sun_path[0]` is NUL and the
                        // name is the remaining `avail - 1` bytes (which are NOT
                        // NUL-terminated — their length comes from `addrlen`).
                        // Represent it with a leading NUL so it can never collide
                        // with a filesystem path (which never starts with NUL).
                        // X11 connects to `\0/tmp/.X11-unix/X0` by default, so
                        // getting this right is what lets `startx` reach the
                        // server.
                        let name = &sun_path[1..];
                        let mut s = alloc::string::String::from("\0");
                        // Bytes, as Linux compares them (`unix_find_abstract`):
                        // a lossy copy made two names that differ in a byte
                        // that is not UTF-8 one socket.
                        s.push_str(&kernel_hal::user_path::bytes_to_path(name));
                        s
                    } else {
                        // Pathname socket: NUL-terminated within `sun_path`.
                        let actual_len = sun_path
                            .iter()
                            .position(|&b| b == 0)
                            .unwrap_or(sun_path.len());
                        // A pathname, as `as_c_path` reads one: a lossy copy
                        // bound a socket at a name that is not the one asked.
                        kernel_hal::user_path::bytes_to_path(&sun_path[..actual_len]).into_owned()
                    }
                };
                Ok(Endpoint::Unix(path))
            }
            _ => Err(LxError::EINVAL),
        }
    }
}

impl SockAddr {
    fn len(&self) -> Result<usize, LxError> {
        #[allow(unsafe_code)]
        match AddressFamily::from(unsafe { self.family }) {
            AddressFamily::Internet => Ok(size_of::<SockAddrIn>()),
            // `SIN6_LEN_RFC2133`: `inet6_connect` and `inet6_bind` take a
            // `sockaddr_in6` without its `sin6_scope_id`.
            AddressFamily::Internet6 => Ok(24),
            AddressFamily::Packet => Ok(size_of::<SockAddrLl>()),
            AddressFamily::Netlink => Ok(size_of::<SockAddrNl>()),
            // Input-validation minimum: Linux accepts a `sockaddr_un` as short as
            // `sizeof(sa_family_t)` (2). For copying an address OUT, use
            // `output_len()` instead so the path is not dropped.
            AddressFamily::Unix => Ok(2),
            _ => Err(LxError::EINVAL),
        }
    }

    /// Serialized length for copying an address OUT to userspace
    /// (getsockname/getpeername/accept/recvfrom). Same as [`len`](Self::len) for
    /// fixed-size families, but for AF_UNIX returns `offsetof(sun_path) + path`
    /// so the bound/peer path is not truncated to just the 2-byte family.
    fn output_len(&self) -> Result<usize, LxError> {
        #[allow(unsafe_code)]
        if AddressFamily::from(unsafe { self.family }) == AddressFamily::Unix {
            const SUN_PATH_OFF: usize = 2; // offsetof(struct sockaddr_un, sun_path)
            #[allow(unsafe_code)]
            let sun_path = unsafe { &self.addr_un.sun_path };
            let path_len = if sun_path[0] == 0 {
                // Abstract namespace (leading NUL + name, not NUL-terminated) or
                // an unnamed socket (all zero). Extend to the last non-zero byte.
                match sun_path.iter().rposition(|&b| b != 0) {
                    Some(last) => last + 1,
                    None => 0,
                }
            } else {
                // Pathname socket: NUL-terminated; include the terminating NUL.
                let nul = sun_path
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(sun_path.len());
                (nul + 1).min(sun_path.len())
            };
            Ok(SUN_PATH_OFF + path_len)
        } else if AddressFamily::from(unsafe { self.family }) == AddressFamily::Internet6 {
            // What is given back is the whole `sockaddr_in6`, with its
            // `sin6_scope_id` (`inet6_getname`): the 24 is only the least
            // a caller may give.
            Ok(size_of::<SockAddrIn6>())
        } else {
            self.len()
        }
    }

    /// # Safety
    /// Write to user sockaddr
    /// Check mutability for user
    #[allow(dead_code)]
    pub fn write_to(
        self,
        addr: UserOutPtr<SockAddr>,
        mut addr_len: UserInOutPtr<u32>,
    ) -> SysResult {
        // Ignore NULL
        if addr.is_null() {
            return Ok(0);
        }
        let max_addr_len = addr_len.read()? as usize;
        let full_len = self.output_len()?;
        let written_len = min(max_addr_len, full_len);
        if written_len > 0 {
            #[allow(unsafe_code)]
            let source = unsafe {
                core::slice::from_raw_parts(&self as *const SockAddr as *const u8, written_len)
            };
            #[allow(unsafe_code)]
            let mut addr: UserOutPtr<u8> = unsafe { core::mem::transmute(addr) };
            addr.write_array(source)?;
        }
        addr_len.write(full_len as u32)?;
        Ok(0)
    }

    /// # Safety
    /// Write to user sockaddr
    /// Check mutability for user
    #[allow(dead_code)]
    pub fn write_to_inout(
        self,
        addr: UserInOutPtr<SockAddr>,
        mut addr_len: UserInOutPtr<u32>,
    ) -> SysResult {
        // Ignore NULL
        if addr.is_null() {
            return Ok(0);
        }

        let max_addr_len = addr_len.read()? as usize;
        let full_len = self.output_len()?;

        let written_len = min(max_addr_len, full_len);
        if written_len > 0 {
            #[allow(unsafe_code)]
            let source = unsafe {
                core::slice::from_raw_parts(&self as *const SockAddr as *const u8, written_len)
            };
            #[allow(unsafe_code)]
            let mut addr: UserOutPtr<u8> = unsafe { core::mem::transmute(addr) };
            addr.write_array(source)?;
        }
        addr_len.write(full_len as u32)?;
        Ok(0)
    }

    /// Write the address into a `recvmsg` caller's `msg_name` buffer, and
    /// hand back the length the kernel has to report --- which is the
    /// address's FULL length even when the buffer was shorter, because that
    /// is how a caller learns it was truncated.
    ///
    /// The reporting is the caller's to do, at the offset ITS ABI puts
    /// `msg_namelen` at. What this used to do instead was read the whole
    /// `struct msghdr` back out of user memory, change that one field and
    /// write all 56 bytes back ([`Self::write_to_msg`], still here for the
    /// native callers that have no ABI to ask): over a 32-bit caller's
    /// 28-byte structure that is twenty-eight bytes of whatever the caller
    /// keeps next to it, and even natively it is a read-modify-write of
    /// fields nobody touched.
    pub fn write_name_to(&self, name: UserInOutPtr<SockAddr>, max_len: usize) -> LxResult<u32> {
        let full_len = self.output_len()?;
        let written_len = min(max_len, full_len);
        if written_len > 0 && !name.is_null() {
            // `as_addr()` and `into()`, not `transmute_copy`: the pointer
            // wrapper already hands out its address, and going through it
            // asserts nothing about the wrapper's layout. The `unsafe` that
            // is left is the byte view of the address, and `written_len` is
            // `output_len()`, which never exceeds the union variant that
            // `From<Endpoint>` initialised whole --- so every byte read here
            // is an initialised one. None of the five variants has internal
            // padding (16, 28, 20, 12 bytes, and `sun_family` + `sun_path`),
            // which is what makes that true and is worth saying out loud,
            // because a variant that grew some would leak it.
            let mut addr_ptr: UserOutPtr<u8> = name.as_addr().into();
            #[allow(unsafe_code)]
            let source = unsafe {
                core::slice::from_raw_parts(self as *const SockAddr as *const u8, written_len)
            };
            addr_ptr.write_array(source)?;
        }
        Ok(full_len as u32)
    }

    pub fn write_to_msg(&self, mut msg: UserInOutPtr<MsgHdr>) -> SysResult {
        if msg.is_null() {
            return Ok(0);
        }
        let mut hdr = msg.read()?;

        let max_addr_len = hdr.msg_namelen as usize;
        let full_len = self.output_len()?;
        let written_len = min(max_addr_len, full_len);
        hdr.set_msg_name_len(full_len as u32);

        if written_len > 0 && !hdr.msg_name.is_null() {
            #[allow(unsafe_code)]
            unsafe {
                let source =
                    core::slice::from_raw_parts(self as *const SockAddr as *const u8, written_len);
                info!(
                    "write_to_msg: family={}, msg_namelen={}, written_len={}, source={:x?}",
                    self.family, hdr.msg_namelen, written_len, source
                );
                // Use transmute_copy to convert UserInOutPtr<SockAddr> to UserOutPtr<u8> for byte-wise writing
                let mut addr_ptr: UserOutPtr<u8> = core::mem::transmute_copy(&hdr.msg_name);
                addr_ptr.write_array(source)?;
            }
        }

        msg.write(hdr)?;
        Ok(0)
    }
}

/// A socket address on its way out to user space, with the length Linux
/// reports for it (`getsockname`, `getpeername`, `accept`, `recvfrom`,
/// `recvmsg`).
///
/// A [`SockAddr`] cannot carry that length for an AF_UNIX name: an
/// abstract name is as long as the `addrlen` it was bound with, trailing
/// NULs and all (`unix_bind_abstract` keeps `addr_len`), so counting to the
/// last non-zero byte gave 47 for gVisor's 110-byte names. And a nameless
/// unix socket is `sizeof(sa_family_t)` to `getsockname` but nothing at all
/// to `recvfrom` (`unix_copy_addr` sets `msg_namelen = 0`).
pub struct SockName {
    addr: SockAddr,
    len: usize,
}

impl SockName {
    /// The name of a socket itself or of its peer: a nameless unix socket
    /// is the 2-byte family alone (`unix_getname`).
    pub fn of(endpoint: Endpoint) -> LxResult<Self> {
        Self::with_nameless(endpoint, 2)
    }

    /// The sender of what was received: a nameless unix sender is no name
    /// at all, length 0 (`unix_copy_addr`).
    pub fn of_sender(endpoint: Endpoint) -> LxResult<Self> {
        Self::with_nameless(endpoint, 0)
    }

    fn with_nameless(endpoint: Endpoint, nameless: usize) -> LxResult<Self> {
        let unix_len = match &endpoint {
            Endpoint::Unix(path) => Some(unix_name_len(path, nameless)),
            _ => None,
        };
        let addr = SockAddr::from(endpoint);
        let len = match unix_len {
            Some(len) => len,
            None => addr.output_len()?,
        };
        Ok(SockName { addr, len })
    }

    /// The length the caller is told.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether that length is zero (a nameless sender).
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// `move_addr_to_user`: at most `*addr_len` bytes of the name, and the
    /// whole length back in `*addr_len`. A negative `*addr_len` is `EINVAL`.
    pub fn write_to(
        &self,
        addr: UserOutPtr<SockAddr>,
        mut addr_len: UserInOutPtr<u32>,
    ) -> SysResult {
        if addr.is_null() {
            return Ok(0);
        }
        let max = addr_len.read()? as i32;
        if max < 0 {
            return Err(LxError::EINVAL);
        }
        let mut name: UserOutPtr<u8> = addr.as_addr().into();
        self.write_bytes(&mut name, max as usize)?;
        addr_len.write(self.len as u32)?;
        Ok(0)
    }

    /// [`SockAddr::write_name_to`] with this length: the bytes into a
    /// `recvmsg` caller's `msg_name`, and the length to report.
    pub fn write_name_to(&self, name: UserInOutPtr<SockAddr>, max_len: usize) -> LxResult<u32> {
        if !name.is_null() {
            let mut name: UserOutPtr<u8> = name.as_addr().into();
            self.write_bytes(&mut name, max_len)?;
        }
        Ok(self.len as u32)
    }

    /// The name's bytes, `len` of them (`getsockopt(SO_PEERNAME)`).
    pub fn to_bytes(&self) -> alloc::vec::Vec<u8> {
        let n = min(self.len, size_of::<SockAddr>());
        // Every byte of the union is initialised, as in `write_bytes`.
        #[allow(unsafe_code)]
        let source =
            unsafe { core::slice::from_raw_parts(&self.addr as *const SockAddr as *const u8, n) };
        source.to_vec()
    }

    fn write_bytes(&self, name: &mut UserOutPtr<u8>, max: usize) -> LxResult<()> {
        let n = min(min(max, self.len), size_of::<SockAddr>());
        if n > 0 {
            // Every byte of the union is initialised: `From<Endpoint>`
            // writes its variant whole, and no variant has padding (see
            // `SockAddr::write_name_to`).
            #[allow(unsafe_code)]
            let source = unsafe {
                core::slice::from_raw_parts(&self.addr as *const SockAddr as *const u8, n)
            };
            name.write_array(source)?;
        }
        Ok(())
    }
}

/// The length Linux gives an AF_UNIX name `path` (as [`Endpoint::Unix`]
/// carries it): the family and every byte of an abstract name, the family
/// and a pathname with its NUL, or `nameless` for no name.
pub fn unix_name_len(path: &str, nameless: usize) -> usize {
    const SUN_PATH_OFF: usize = 2;
    let bytes = kernel_hal::user_path::path_to_bytes(path);
    if bytes.is_empty() {
        return nameless;
    }
    let len = if bytes[0] == 0 {
        bytes.len()
    } else {
        bytes.len() + 1
    };
    SUN_PATH_OFF + len.min(108)
}

/// missing documentation
#[macro_export]
macro_rules! enum_with_unknown {
    (
        $( #[$enum_attr:meta] )*
        pub enum $name:ident($ty:ty) {
            $( $variant:ident = $value:expr ),+ $(,)*
        }
    ) => {
        enum_with_unknown! {
            $( #[$enum_attr] )*
            pub doc enum $name($ty) {
                $( #[doc(shown)] $variant = $value ),+
            }
        }
    };
    (
        $( #[$enum_attr:meta] )*
        pub doc enum $name:ident($ty:ty) {
            $(
              $( #[$variant_attr:meta] )+
              $variant:ident = $value:expr $(,)*
            ),+
        }
    ) => {
        #[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
        $( #[$enum_attr] )*
        pub enum $name {
            $(
              $( #[$variant_attr] )*
              $variant
            ),*,
            /// missing documentation
            Unknown($ty)
        }

        impl ::core::convert::From<$ty> for $name {
            fn from(value: $ty) -> Self {
                match value {
                    $( $value => $name::$variant ),*,
                    other => $name::Unknown(other)
                }
            }
        }

        impl ::core::convert::From<$name> for $ty {
            fn from(value: $name) -> Self {
                match value {
                    $( $name::$variant => $value ),*,
                    $name::Unknown(other) => other
                }
            }
        }
    }
}

enum_with_unknown! {
    /// Address families
    pub doc enum AddressFamily(u16) {
        /// Unspecified
        Unspecified = 0,
        /// Unix domain sockets
        Unix = 1,
        /// Internet IP Protocol
        Internet = 2,
        /// IPv6 Internet IP Protocol
        Internet6 = 10,
        /// Netlink
        Netlink = 16,
        /// Packet family
        Packet = 17,
    }
}

/// missing documentation
#[repr(C)]
pub struct ArpReq {
    /// missing documentation
    pub arp_pa: SockAddrPlaceholder,
    /// missing documentation
    pub arp_ha: SockAddrPlaceholder,
    /// missing documentation
    pub arp_flags: u32,
    /// missing documentation
    pub arp_netmask: SockAddrPlaceholder,
    /// missing documentation
    pub arp_dev: [u8; 16],
}

#[cfg(test)]
mod sockaddr_tests {
    //! `struct sockaddr` is the boundary between userspace and every socket in
    //! the system, in both directions: `bind`/`connect`/`sendto` parse one that
    //! the process wrote, and `getsockname`/`accept`/`recvfrom` write one back.
    //! The two directions are separate code, so they can drift apart, and a
    //! byte-order or length slip does not fail -- it connects somewhere else,
    //! or hands back a path with its last character missing.
    //!
    //! One deliberate breakage survives these on purpose: dropping the
    //! `len < size_of::<u16>()` guard at the top of `sockaddr_to_endpoint`.
    //! Every family's own minimum is at least those two bytes, so the check
    //! right below it refuses the same addresses; the first one is there to
    //! refuse before reading `family` at all, which no in-process test can
    //! tell apart.

    use super::*;
    use alloc::string::{String, ToString};

    fn unix(path: &str) -> SockAddr {
        SockAddr::from(Endpoint::Unix(path.to_string()))
    }

    fn path_of(addr: SockAddr, len: usize) -> String {
        match sockaddr_to_endpoint(addr, len).expect("a unix address must parse") {
            Endpoint::Unix(p) => p,
            _ => panic!("AF_UNIX did not parse as a unix endpoint"),
        }
    }

    /// An address of a link says which link it is of, as Linux has it
    /// (`ipv6_iface_scope_id`): a resolver that asked `fe80::1%eth0`
    /// compares the whole `sockaddr_in6` of the answer with the one it
    /// sent to. The others say nothing.
    #[test]
    fn an_address_of_a_link_says_which_link_it_is_of() {
        // With no card in the device list every index is 0, and then every
        // assertion below compares 0 with 0 and the scope could be dropped
        // altogether without anything noticing. The machine is plugged in so
        // that the index of a link is a number no address that is not of a
        // link may carry.
        let _machine = crate::net::test_card::a_machine();
        let scope = |addr: IpAddress| {
            let addr = SockAddr::from(Endpoint::Ip(IpEndpoint::new(addr, 53)));
            #[allow(unsafe_code)]
            unsafe {
                addr.addr_in6.sin6_scope_id
            }
        };
        let card = crate::net::link_scope_index();
        assert_ne!(card, 0, "there is a card for an address to be of");
        assert_eq!(scope(IpAddress::v6(0xfe80, 0, 0, 0, 0, 0, 0, 0x99)), card);
        assert_eq!(scope(IpAddress::v6(0xfec0, 0, 0, 0, 0, 0, 0, 0x99)), 0);
        assert_eq!(scope(IpAddress::v6(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1)), 0);
        assert_eq!(scope(IpAddress::v6(0, 0, 0, 0, 0, 0, 0, 1)), 0);
        // The index is the one `SIOCGIFINDEX` gives the first interface
        // that is not the loopback.
        let cards = crate::net::get_net_device();
        let first = cards.iter().position(|iface| !iface.is_loopback());
        assert_eq!(card, first.map_or(0, |at| at as u32 + 1));
    }

    fn ip_of(addr: SockAddr, len: usize) -> IpEndpoint {
        match sockaddr_to_endpoint(addr, len).expect("an ip address must parse") {
            Endpoint::Ip(e) => e,
            _ => panic!("AF_INET did not parse as an ip endpoint"),
        }
    }

    #[test]
    fn an_ipv4_address_survives_the_round_trip() {
        let want = IpEndpoint::new(IpAddress::Ipv4(Ipv4Address::new(192, 168, 1, 42)), 8080);
        let addr = SockAddr::from(Endpoint::Ip(want));
        let got = ip_of(addr, size_of::<SockAddrIn>());
        assert_eq!(got.port, 8080);
        assert_eq!(got.addr, want.addr);
    }

    #[test]
    fn the_port_and_the_address_are_on_the_wire_big_endian() {
        // These two fields are network byte order in the struct, not host
        // order, and a missing swap is invisible on a round trip because the
        // other direction swaps it back. So look at the bytes.
        let addr = SockAddr::from(Endpoint::Ip(IpEndpoint::new(
            IpAddress::Ipv4(Ipv4Address::new(10, 0, 0, 1)),
            80,
        )));
        let raw = unsafe {
            core::slice::from_raw_parts(
                &addr as *const SockAddr as *const u8,
                size_of::<SockAddrIn>(),
            )
        };
        assert_eq!(
            &raw[2..4],
            &[0x00, 0x50],
            "port 80 must be 00 50 on the wire"
        );
        assert_eq!(&raw[4..8], &[10, 0, 0, 1], "the address is stored in order");
    }

    #[test]
    fn an_ipv6_address_survives_the_round_trip() {
        let v6 = Ipv6Address::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1);
        let want = IpEndpoint::new(IpAddress::Ipv6(v6), 443);
        let addr = SockAddr::from(Endpoint::Ip(want));
        assert_eq!(unsafe { addr.family }, AddressFamily::Internet6.into());
        let got = ip_of(addr, size_of::<SockAddrIn6>());
        assert_eq!(got.port, 443);
        assert_eq!(got.addr, IpAddress::Ipv6(v6));
    }

    #[test]
    fn a_pathname_socket_survives_the_round_trip() {
        let addr = unix("/run/user/1000/wayland-0");
        assert_eq!(
            path_of(addr, size_of::<SockAddrUn>()),
            "/run/user/1000/wayland-0"
        );
    }

    #[test]
    fn the_x11_abstract_socket_survives_the_round_trip() {
        // What every X client connects to by default. The leading NUL is what
        // marks it as living in the abstract namespace rather than on disk,
        // and losing it sends the client looking for a file that is not there.
        let name = "\0/tmp/.X11-unix/X0";
        let addr = unix(name);
        let len = 2 + name.len();
        assert_eq!(path_of(addr, len), name);
    }

    #[test]
    fn a_maximal_abstract_name_keeps_its_last_byte() {
        // `sun_path` is 108 bytes and an abstract name is NOT NUL-terminated --
        // its length comes from `addrlen` -- so a leading NUL plus 107 name
        // bytes is a legal, maximal address. A pathname socket needs room for
        // its terminator and so stops at 107, and capping both at 107 dropped
        // the last byte of exactly this address.
        let name = String::from("\0") + &"x".repeat(107);
        assert_eq!(name.len(), 108);
        let addr = SockAddr::from(Endpoint::Unix(name.clone()));
        assert_eq!(
            path_of(addr, 2 + 108),
            name,
            "the last byte of a maximal abstract name was dropped"
        );
    }

    #[test]
    fn a_maximal_pathname_still_leaves_room_for_its_terminator() {
        // The other side of the same rule: 107 characters plus the NUL fill
        // `sun_path` exactly, and the parse side finds the terminator.
        let path = "/".to_string() + &"a".repeat(106);
        assert_eq!(path.len(), 107);
        let addr = SockAddr::from(Endpoint::Unix(path.clone()));
        assert_eq!(
            unsafe { addr.addr_un.sun_path[107] },
            0,
            "no room for the NUL"
        );
        assert_eq!(path_of(addr, size_of::<SockAddrUn>()), path);
    }

    #[test]
    fn a_pathname_too_long_to_terminate_is_cut_short_of_the_last_byte() {
        // A pathname longer than `sun_path` can hold has to lose its tail --
        // there is no other choice -- but it must keep the terminator, because
        // everything downstream finds the end of a pathname by looking for it.
        // Letting the name fill all 108 bytes hands out an address that no
        // `strlen` ends: `output_len` then reports 111 for a 110-byte struct.
        let path = "/".to_string() + &"b".repeat(150);
        let addr = SockAddr::from(Endpoint::Unix(path.clone()));
        assert_eq!(
            unsafe { addr.addr_un.sun_path[107] },
            0,
            "the last byte of sun_path must stay a terminator"
        );
        let got = path_of(addr, size_of::<SockAddrUn>());
        assert_eq!(got.len(), 107, "the path was not cut to what fits");
        assert_eq!(got, path[..107], "and what fits is the start of the path");
        assert_eq!(
            addr.output_len().unwrap(),
            2 + 108,
            "the reported length must not run past the struct"
        );
    }

    #[test]
    fn an_unnamed_socket_is_an_empty_path_and_a_two_byte_address() {
        // `bind` with `addrlen == 2` is autobind, and `getsockname` on a
        // socket that was never bound answers with just the family. Reporting
        // a longer length would have the caller read uninitialised path bytes.
        let addr = unix("");
        assert_eq!(addr.output_len().unwrap(), 2);
        assert_eq!(path_of(addr, 2), "");
    }

    #[test]
    fn the_length_reported_back_matches_the_kind_of_name() {
        // `getsockname` returns this, and libraries compare it: too short
        // truncates the path, too long makes an abstract name compare unequal
        // against itself because of the trailing NULs.
        let pathname = unix("/tmp/s");
        assert_eq!(
            pathname.output_len().unwrap(),
            2 + "/tmp/s".len() + 1,
            "a pathname address includes its terminating NUL"
        );

        let abstract_name = unix("\0wayland-1");
        assert_eq!(
            abstract_name.output_len().unwrap(),
            2 + "\0wayland-1".len(),
            "an abstract address has no terminator to include"
        );
    }

    #[test]
    fn a_two_byte_address_is_enough_for_af_unix_and_not_for_af_inet() {
        // Linux accepts a `sockaddr_un` as short as the family field (that is
        // autobind) but requires a whole `sockaddr_in`. Requiring the full
        // struct for both would break autobind; accepting a short one for
        // AF_INET would read a port and an address out of whatever follows.
        let un = unix("");
        assert!(sockaddr_to_endpoint(un, 2).is_ok());

        let inet = SockAddr::from(Endpoint::Ip(IpEndpoint::new(
            IpAddress::Ipv4(Ipv4Address::new(1, 2, 3, 4)),
            1,
        )));
        assert!(matches!(
            sockaddr_to_endpoint(inet, size_of::<SockAddrIn>() - 1),
            Err(LxError::EINVAL)
        ));
        assert!(sockaddr_to_endpoint(inet, size_of::<SockAddrIn>()).is_ok());
    }

    /// gVisor `GetRemoteAddress`/`UnboundSenderAddr`: an abstract name is
    /// as long as it was bound, trailing NULs too; a pathname counts its
    /// NUL; no name is the family to `getsockname` and nothing to `recvfrom`.
    #[test]
    fn a_unix_name_is_as_long_as_linux_says() {
        let mut sa = [0u8; 110];
        sa[..2].copy_from_slice(&u16::from(AddressFamily::Unix).to_ne_bytes());
        sa[3..7].copy_from_slice(b"name");
        #[allow(unsafe_code)]
        let addr: SockAddr = unsafe { core::ptr::read_unaligned(sa.as_ptr() as *const SockAddr) };
        let ep = sockaddr_to_endpoint(addr, 110).unwrap();
        assert_eq!(SockName::of(ep.clone()).unwrap().len(), 110);
        assert_eq!(SockName::of_sender(ep).unwrap().len(), 110);
        let ep = sockaddr_to_endpoint(addr, 7).unwrap();
        assert_eq!(SockName::of(ep).unwrap().len(), 7);

        let path = Endpoint::Unix("/tmp/s".into());
        assert_eq!(SockName::of(path).unwrap().len(), 2 + 6 + 1);
        let none = Endpoint::Unix(String::new());
        assert_eq!(SockName::of(none.clone()).unwrap().len(), 2);
        assert!(SockName::of_sender(none).unwrap().is_empty());
    }

    #[test]
    fn an_address_too_short_to_hold_a_family_is_refused() {
        let addr = unix("/tmp/s");
        assert!(matches!(
            sockaddr_to_endpoint(addr, 0),
            Err(LxError::EINVAL)
        ));
        assert!(matches!(
            sockaddr_to_endpoint(addr, 1),
            Err(LxError::EINVAL)
        ));
    }

    #[test]
    fn an_unknown_family_is_refused_rather_than_guessed_at() {
        let addr = SockAddr {
            addr_ph: SockAddrPlaceholder {
                family: 0x7FFF,
                data: [0; 14],
            },
        };
        assert!(matches!(
            sockaddr_to_endpoint(addr, 16),
            Err(LxError::EINVAL)
        ));
    }

    #[test]
    fn a_netlink_address_survives_the_round_trip() {
        let addr = SockAddr::from(Endpoint::Netlink(NetlinkEndpoint::new(1234, 0xF)));
        match sockaddr_to_endpoint(addr, size_of::<SockAddrNl>()).unwrap() {
            Endpoint::Netlink(nl) => {
                assert_eq!(nl.port_id, 1234);
                assert_eq!(nl.multicast_groups_mask, 0xF);
            }
            _ => panic!("AF_NETLINK did not parse as a netlink endpoint"),
        }
    }

    #[test]
    fn a_link_level_address_survives_the_round_trip() {
        let mut want = LinkLevelEndpoint::new(3);
        want.addr = [0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0, 0];
        want.halen = 6;
        // ETH_P_IP, which is host-endian here and big-endian in the struct.
        want.protocol = 0x0800;
        let addr = SockAddr::from(Endpoint::LinkLevel(want.clone()));
        assert_eq!(
            unsafe { addr.addr_ll.sll_protocol },
            0x0800u16.to_be(),
            "the protocol is network byte order on the wire"
        );
        match sockaddr_to_endpoint(addr, size_of::<SockAddrLl>()).unwrap() {
            Endpoint::LinkLevel(got) => {
                assert_eq!(got.interface_index, 3);
                assert_eq!(got.addr, want.addr);
                assert_eq!(got.halen, 6);
                assert_eq!(got.protocol, 0x0800, "the protocol came back byte-swapped");
            }
            _ => panic!("AF_PACKET did not parse as a link-level endpoint"),
        }
    }

    #[test]
    fn the_loopback_interface_is_reported_as_loopback() {
        // `ifconfig` and friends read `sll_hatype` to decide whether an
        // interface has a hardware address at all; reporting ARPHRD_ETHER for
        // `lo` makes them print a MAC that does not exist.
        let lo = SockAddr::from(Endpoint::LinkLevel(LinkLevelEndpoint::new(1)));
        assert_eq!(unsafe { lo.addr_ll.sll_hatype }, ARPHRD_LOOPBACK);
        let eth = SockAddr::from(Endpoint::LinkLevel(LinkLevelEndpoint::new(2)));
        assert_eq!(unsafe { eth.addr_ll.sll_hatype }, ARPHRD_ETHER);
        // A frame that says which card sent it came by a card, also on
        // a machine that lists its card first.
        let mut first = LinkLevelEndpoint::new(1);
        first.addr[..6].copy_from_slice(&[0x52, 0x55, 0x0a, 0, 2, 2]);
        first.halen = 6;
        let first = SockAddr::from(Endpoint::LinkLevel(first));
        assert_eq!(unsafe { first.addr_ll.sll_hatype }, ARPHRD_ETHER);
    }

    /// `SIN6_LEN_RFC2133`: the length AF_INET6 asks for is 24 and not the
    /// 28 bytes of the struct, because `inet6_bind` and `inet6_connect`
    /// take a `sockaddr_in6` without its `sin6_scope_id`. Every test above
    /// hands over the whole struct, which is long enough either way; what
    /// tells the two apart is the 24 a program written to RFC 2133 sends,
    /// and refusing that is a `connect` that fails for no reason the
    /// program can see.
    /// What `accept`, `getsockname` and `getpeername` give back of an
    /// IPv6 address is the whole struct, 28 bytes: packetdrill asserts it.
    #[test]
    fn an_ipv6_name_given_back_is_the_whole_struct() {
        let v6 = Ipv6Address::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1);
        let name = SockName::of(Endpoint::Ip(IpEndpoint::new(IpAddress::Ipv6(v6), 443))).unwrap();
        assert_eq!(name.len(), 28);
    }

    #[test]
    fn an_ipv6_address_without_its_scope_is_long_enough() {
        let v6 = Ipv6Address::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1);
        let addr = SockAddr::from(Endpoint::Ip(IpEndpoint::new(IpAddress::Ipv6(v6), 443)));
        assert_eq!(size_of::<SockAddrIn6>(), 28, "the struct is the longer one");
        let got = ip_of(addr, 24);
        assert_eq!(got.port, 443);
        assert_eq!(got.addr, IpAddress::Ipv6(v6));
        // And one byte shorter is refused, so 24 is the bound and not a
        // length nothing is checked against.
        assert!(matches!(
            sockaddr_to_endpoint(addr, 23),
            Err(LxError::EINVAL)
        ));
    }

    /// An unknown family is refused on the way OUT as well, which is the
    /// arm of `len` no test of the way in reaches: `output_len` answers
    /// with `len` for every family but AF_UNIX, and a length answered for a
    /// family nothing knows is a `getsockname` that writes bytes nobody
    /// filled in instead of the `EINVAL` Linux gives.
    #[test]
    fn an_unknown_family_has_no_length_to_write_back_either() {
        let addr = SockAddr {
            addr_ph: SockAddrPlaceholder {
                family: 0x7FFF,
                data: [0; 14],
            },
        };
        assert!(matches!(addr.output_len(), Err(LxError::EINVAL)));
        // And a family that is known does have one, so what is refused is
        // the family and not every address.
        assert!(unix("/tmp/s").output_len().is_ok());
    }

    /// A pathname that fills `sun_path` with no NUL in it at all. The name
    /// is then as long as what the caller supplied, which is what
    /// `addrlen` says, and a reader that gave up on finding a terminator
    /// would bind the socket at the empty name -- every such client on one
    /// name, and `connect` reaching whichever of them bound first.
    #[test]
    fn a_pathname_that_fills_sun_path_has_no_terminator_to_find() {
        let mut addr = SockAddr {
            addr_un: SockAddrUn {
                sun_family: AddressFamily::Unix.into(),
                sun_path: [b'a'; 108],
            },
        };
        let path = path_of(addr, 2 + 108);
        assert_eq!(
            path.len(),
            108,
            "the name was cut at a NUL that is not there"
        );
        assert!(path.bytes().all(|b| b == b'a'));
        // The same bytes with a terminator in the middle stop there, so the
        // length above is the supplied one and not the whole array always.
        #[allow(unsafe_code)]
        unsafe {
            addr.addr_un.sun_path[8] = 0;
        }
        assert_eq!(path_of(addr, 2 + 108).len(), 8);
    }
}
