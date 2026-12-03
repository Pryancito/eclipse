//! Pathnames as bytes, carried in a `str`.
//!
//! On Linux a pathname is a byte string: only NUL ends it and only `/`
//! separates its components (`getname()` -> `strncpy_from_user`,
//! `link_path_walk`). The same holds for `argv` and `envp` (`copy_strings`),
//! for the names `getdents64` hands out and for what `readlink` reads. Python
//! (`surrogateescape`), glib and coreutils all count on it: a Latin-1 name
//! from an old tarball, a CP437 one out of a zip, an NFS export from an old
//! host are ordinary files there.
//!
//! The VFS here names files with `str` (the rcore-fs `INode` trait, the
//! dcache, the mount table, every `lookup_inode*`), and taking that to
//! `&[u8]` would touch some 150 implementations for nothing a valid name
//! needs. Instead a name is mapped to a `str` losslessly where it comes in
//! from user space or off a disk, and back to its bytes where it leaves
//! ("UTF-8b", the same idea as Python's `surrogateescape`, whose lone
//! surrogates a Rust `str` cannot hold):
//!
//! - [`bytes_to_path`]: every byte of a sequence that is not UTF-8 becomes
//!   the code point `U+10FF00 + byte`, in the private use area of plane 16.
//!   Such a byte is always `0x80..=0xFF` (an ASCII byte is valid UTF-8 on its
//!   own), so the escapes are the 128 code points [`ESCAPE_FIRST`]`..=`
//!   [`ESCAPE_LAST`].
//! - A real name may already hold one of those 128 code points, encoded as
//!   valid UTF-8 (`F4 8F BE xx` / `F4 8F BF xx`). Taken as it is, it would
//!   read back as the single byte it stands for, and two different files
//!   would have one name. So it is escaped too, byte by byte: its four bytes
//!   are all `>= 0x80`, and four escapes give the same four bytes back. That
//!   keeps the map injective, and a name's `str` form is equal to another's
//!   exactly when their bytes are: the dcache, which hashes and compares the
//!   `str`, sees the same equality Linux's sees on the bytes.
//! - [`path_to_bytes`]: every escape becomes its byte again, every other
//!   character its UTF-8.
//!
//! A name that is valid UTF-8 with none of those 128 code points (every name
//! on an ordinary system) is borrowed both ways, with no allocation, and is
//! the same `str` it always was: nothing changes for it.
//!
//! The one string that does not survive the trip is a `str` nobody got from
//! [`bytes_to_path`] that holds escapes standing for valid UTF-8, such as
//! `"\u{10FFC3}\u{10FFA9}"`: its bytes are `"é"`, which comes back as `"é"`.
//! Every name from user space or off a disk goes through [`bytes_to_path`],
//! so such a string can only be one the kernel made up itself.
//!
//! Who uses it: the kernel (`kernel_hal::user_path`, at every syscall that
//! takes or gives a name, and the served-filesystem wire), this crate's walk
//! (a symlink's target), and the btrfs/EclipseFS server process
//! (`tools/eclipse-btrfs`, which compiles this very file), so all of them
//! agree on the one map.

use alloc::{borrow::Cow, string::String, vec::Vec};

/// What the escapes count from: byte `b`'s is `ESCAPE_BASE + b`.
const ESCAPE_BASE: u32 = 0x10_FF00;
/// The first escape: the one for byte `0x80`.
pub const ESCAPE_FIRST: char = '\u{10FF80}';
/// The last escape: the one for byte `0xFF`.
pub const ESCAPE_LAST: char = '\u{10FFFF}';

fn is_escape(c: char) -> bool {
    (ESCAPE_FIRST..=ESCAPE_LAST).contains(&c)
}

/// Whether the UTF-8 in `b` encodes an escape anywhere: `F4 8F BE xx` or
/// `F4 8F BF xx`, the only encodings of `U+10FF80..=U+10FFFF`. `F4` only
/// ever starts a sequence, so a match is a whole character.
fn has_escape(b: &[u8]) -> bool {
    b.windows(3)
        .any(|w| w[0] == 0xF4 && w[1] == 0x8F && (w[2] == 0xBE || w[2] == 0xBF))
}

fn push_escaped(out: &mut String, byte: u8) {
    match char::from_u32(ESCAPE_BASE + byte as u32) {
        // Always: `0x10FF00..=0x10FFFF` are all scalar values.
        Some(c) if byte >= 0x80 => out.push(c),
        // An ASCII byte is never part of an invalid sequence; keep it
        // anyway, as itself, should one ever be handed in.
        _ => out.push(byte as char),
    }
}

/// The `str` a pathname (or an argument, or an environment string) of raw
/// bytes is carried in. See the [module documentation](self).
pub fn bytes_to_path(bytes: &[u8]) -> Cow<'_, str> {
    if let Ok(s) = core::str::from_utf8(bytes) {
        if !has_escape(bytes) {
            return Cow::Borrowed(s);
        }
    }
    let mut out = String::with_capacity(bytes.len() + bytes.len() / 2);
    let mut rest = bytes;
    while !rest.is_empty() {
        let (valid, bad) = match core::str::from_utf8(rest) {
            Ok(s) => (s, 0),
            Err(e) => {
                let up_to = e.valid_up_to();
                // `from_utf8` just said this much is valid.
                let s = core::str::from_utf8(&rest[..up_to]).unwrap_or("");
                (s, e.error_len().unwrap_or(rest.len() - up_to))
            }
        };
        for c in valid.chars() {
            if is_escape(c) {
                let mut buf = [0u8; 4];
                for &b in c.encode_utf8(&mut buf).as_bytes() {
                    push_escaped(&mut out, b);
                }
            } else {
                out.push(c);
            }
        }
        let after = valid.len();
        for &b in &rest[after..after + bad] {
            push_escaped(&mut out, b);
        }
        rest = &rest[after + bad..];
    }
    Cow::Owned(out)
}

/// The bytes a pathname carried as [`bytes_to_path`] made it stands for:
/// what goes back out to user space, onto a disk, or over a wire.
pub fn path_to_bytes(path: &str) -> Cow<'_, [u8]> {
    if !has_escape(path.as_bytes()) {
        return Cow::Borrowed(path.as_bytes());
    }
    let mut out = Vec::with_capacity(path.len());
    for c in path.chars() {
        if is_escape(c) {
            out.push((c as u32 - ESCAPE_BASE) as u8);
        } else {
            let mut buf = [0u8; 4];
            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
        }
    }
    Cow::Owned(out)
}

/// How many bytes [`path_to_bytes`] gives for `path`, without making them:
/// the length Linux measures a name by (`NAME_MAX`, `PATH_MAX`, the size a
/// `getdents64` record or a `readlink` answer takes).
pub fn path_byte_len(path: &str) -> usize {
    if !has_escape(path.as_bytes()) {
        return path.len();
    }
    path.chars()
        .map(|c| if is_escape(c) { 1 } else { c.len_utf8() })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round(b: &[u8]) {
        let p = bytes_to_path(b);
        assert_eq!(&*path_to_bytes(&p), b, "{:x?} -> {:?}", b, p);
        assert_eq!(path_byte_len(&p), b.len());
    }

    #[test]
    fn valid_utf8_is_borrowed_both_ways() {
        for s in ["", "/tmp/a", "café", "日本語/ü", "\u{10FF41}", "\u{10FF7F}"] {
            assert!(matches!(bytes_to_path(s.as_bytes()), Cow::Borrowed(_)));
            assert!(matches!(path_to_bytes(s), Cow::Borrowed(_)));
        }
    }

    #[test]
    fn invalid_bytes_become_plane_16_escapes() {
        assert_eq!(bytes_to_path(b"caf\xe9"), "caf\u{10FFE9}");
        assert_eq!(bytes_to_path(b"\xff\xfe"), "\u{10FFFF}\u{10FFFE}");
        assert_eq!(&*path_to_bytes("caf\u{10FFE9}"), b"caf\xe9");
    }

    #[test]
    fn every_string_of_up_to_two_bytes_round_trips() {
        round(b"");
        for a in 0..=255u8 {
            round(&[a]);
            for b in 0..=255u8 {
                round(&[a, b]);
            }
        }
    }

    #[test]
    fn three_byte_strings_round_trip() {
        // All 16M is too slow for a unit test in debug; every lead byte with
        // every continuation and a spread of third bytes covers each branch.
        for a in 0..=255u8 {
            for b in 0x7Eu8..=0xC2 {
                for c in [
                    0x00u8, 0x2F, 0x41, 0x7F, 0x80, 0x8F, 0xBE, 0xBF, 0xC0, 0xF4, 0xFF,
                ] {
                    round(&[a, b, c]);
                }
            }
        }
    }

    #[test]
    fn a_name_that_already_holds_an_escape_is_not_confused_with_the_byte() {
        // `U+10FF81` written as valid UTF-8 is a different name from the
        // single byte `0x81`, and must stay one.
        let literal = b"\xf4\x8f\xbe\x81";
        let lone = b"\x81";
        assert_ne!(bytes_to_path(literal), bytes_to_path(lone));
        round(literal);
        round(b"a\xf4\x8f\xbf\xbfb\xff");
        // Below the escapes, plane 16 is an ordinary character.
        assert_eq!(bytes_to_path(b"\xf4\x8f\xbd\x81"), "\u{10FF41}");
        round(b"\xf4\x8f\xbd\x81");
    }

    #[test]
    fn truncated_and_overlong_sequences_round_trip() {
        for b in [
            &b"\xe2\x82"[..],
            b"\xf0\x9f\x98",
            b"\xc0\xaf",
            b"\xed\xa0\x80",
            b"\xf4\x90\x80\x80",
            b"x\xe2\x82y",
        ] {
            round(b);
        }
    }
}
