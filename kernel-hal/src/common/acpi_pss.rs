//! The processor's `_PSS` (performance supported states) from the AML of
//! the DSDT and SSDTs, without an AML interpreter.
//!
//! Linux evaluates `_PSS` with ACPICA. This kernel has no interpreter, so it
//! reads the two shapes firmware writes it in, which between them cover
//! what Intel and AMD reference firmware generates:
//!
//! * `Name (_PSS, Package () { Package () { freq, power, lat, lat, ctl, st }, ... })`
//! * `Method (_PSS) { ... Return (XPSS) ... }` with `Name (XPSS, Package ...)`
//!   somewhere in the tables (the first `Return` of the method is taken).
//!
//! Every element must be a package of six integer constants, as ACPI 6.5
//! §8.4.5.2 requires; anything else (a computed value, a reference) and the
//! table is not trusted. `_PSS` objects that are loaded at run time with
//! `Load`/`LoadTable` (Intel's `Cpu0Ist`, loaded from `_PDC`/`_OSC`) are not
//! in the XSDT and are not seen: on such a machine `acpi-cpufreq` does not
//! load, which is also what Linux does when `_PSS` cannot be evaluated.
//!
//! The first `_PSS` found is used for every CPU: firmware gives every
//! processor object the same table.

use alloc::vec::Vec;

const NAME_OP: u8 = 0x08;
const PACKAGE_OP: u8 = 0x12;
const METHOD_OP: u8 = 0x14;
const RETURN_OP: u8 = 0xA4;
const ZERO_OP: u8 = 0x00;
const ONE_OP: u8 = 0x01;
const ONES_OP: u8 = 0xFF;
const BYTE_PREFIX: u8 = 0x0A;
const WORD_PREFIX: u8 = 0x0B;
const DWORD_PREFIX: u8 = 0x0C;
const QWORD_PREFIX: u8 = 0x0E;
const DUAL_NAME_PREFIX: u8 = 0x2E;
const MULTI_NAME_PREFIX: u8 = 0x2F;
const ROOT_CHAR: u8 = b'\\';
const PARENT_PREFIX_CHAR: u8 = b'^';

/// One raw `_PSS` entry: `(CoreFrequency MHz, Control, TransitionLatency µs)`.
pub type RawState = (u32, u64, u32);

/// `PkgLength` at `at`: `(length, bytes it took)`. The length counts its own
/// bytes, as the encoding does.
fn pkg_length(aml: &[u8], at: usize) -> Option<(usize, usize)> {
    let lead = *aml.get(at)?;
    let follow = (lead >> 6) as usize;
    if follow == 0 {
        return Some(((lead & 0x3f) as usize, 1));
    }
    let mut len = (lead & 0x0f) as usize;
    for i in 0..follow {
        len |= (*aml.get(at + 1 + i)? as usize) << (4 + 8 * i);
    }
    Some((len, 1 + follow))
}

/// An integer constant at `at`: `(value, bytes it took)`.
fn integer(aml: &[u8], at: usize) -> Option<(u64, usize)> {
    let le = |n: usize| -> Option<u64> {
        let b = aml.get(at + 1..at + 1 + n)?;
        Some(b.iter().rev().fold(0u64, |v, &x| (v << 8) | x as u64))
    };
    Some(match *aml.get(at)? {
        ZERO_OP => (0, 1),
        ONE_OP => (1, 1),
        ONES_OP => (u64::MAX, 1),
        BYTE_PREFIX => (le(1)?, 2),
        WORD_PREFIX => (le(2)?, 3),
        DWORD_PREFIX => (le(4)?, 5),
        QWORD_PREFIX => (le(8)?, 9),
        _ => return None,
    })
}

/// A `Package` at `at` whose elements are all `Package`s of six integers:
/// the `_PSS` states, or `None` for anything else.
fn pss_package(aml: &[u8], at: usize) -> Option<Vec<RawState>> {
    if *aml.get(at)? != PACKAGE_OP {
        return None;
    }
    let (len, lb) = pkg_length(aml, at + 1)?;
    let end = at + 1 + len;
    if end > aml.len() {
        return None;
    }
    let count = *aml.get(at + 1 + lb)? as usize;
    let mut p = at + 2 + lb;
    let mut out = Vec::new();
    for _ in 0..count {
        if *aml.get(p)? != PACKAGE_OP {
            return None;
        }
        let (elen, elb) = pkg_length(aml, p + 1)?;
        let eend = p + 1 + elen;
        if eend > end || *aml.get(p + 1 + elb)? != 6 {
            return None;
        }
        let mut q = p + 2 + elb;
        let mut v = [0u64; 6];
        for slot in v.iter_mut() {
            let (x, n) = integer(aml, q)?;
            *slot = x;
            q += n;
        }
        if q != eend {
            return None;
        }
        out.push((
            v[0].min(u32::MAX as u64) as u32,
            v[4],
            v[2].min(u32::MAX as u64) as u32,
        ));
        p = eend;
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// The last name segment of the `NameString` at `at`, and its length.
fn name_string(aml: &[u8], at: usize) -> Option<([u8; 4], usize)> {
    let mut p = at;
    while matches!(aml.get(p), Some(&ROOT_CHAR) | Some(&PARENT_PREFIX_CHAR)) {
        p += 1;
    }
    let (segs, start) = match *aml.get(p)? {
        DUAL_NAME_PREFIX => (2, p + 1),
        MULTI_NAME_PREFIX => (*aml.get(p + 1)? as usize, p + 2),
        0 => return None,
        _ => (1, p),
    };
    if segs == 0 {
        return None;
    }
    let last = start + 4 * (segs - 1);
    let seg = aml.get(last..last + 4)?;
    if !seg
        .iter()
        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_')
    {
        return None;
    }
    let mut out = [0u8; 4];
    out.copy_from_slice(seg);
    Some((out, start + 4 * segs - at))
}

/// Every `Name (<seg>, Package ...)` that reads as a `_PSS` table.
fn named_package(tables: &[&[u8]], seg: &[u8; 4]) -> Option<Vec<RawState>> {
    for aml in tables {
        let mut i = 0;
        while let Some(off) = find(&aml[i..], seg) {
            let at = i + off;
            i = at + 1;
            // `NameOp` directly before the segment, or before a path ending
            // in it; only the plain and the rooted forms are looked for.
            let named = at >= 1 && aml[at - 1] == NAME_OP
                || at >= 2 && aml[at - 1] == ROOT_CHAR && aml[at - 2] == NAME_OP;
            if !named {
                continue;
            }
            if let Some(states) = pss_package(aml, at + 4) {
                return Some(states);
            }
        }
    }
    None
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// The `_PSS` states in `tables` (the AML bodies of the DSDT and SSDTs).
pub fn find_pss(tables: &[&[u8]]) -> Option<Vec<RawState>> {
    // `Name (_PSS, Package ...)`.
    if let Some(s) = named_package(tables, b"_PSS") {
        return Some(s);
    }
    // `Method (_PSS) { Return (XPSS) }`.
    for aml in tables {
        let mut i = 0;
        while let Some(off) = aml[i..].iter().position(|&b| b == METHOD_OP) {
            let at = i + off;
            i = at + 1;
            let Some((len, lb)) = pkg_length(aml, at + 1) else {
                continue;
            };
            let name_at = at + 1 + lb;
            if aml.get(name_at..name_at + 4) != Some(&b"_PSS"[..]) {
                continue;
            }
            let end = (at + 1 + len).min(aml.len());
            // NameString, then the one-byte MethodFlags.
            let body = name_at + 5;
            if body >= end {
                continue;
            }
            let Some(ret) = aml[body..end].iter().position(|&b| b == RETURN_OP) else {
                continue;
            };
            let Some((seg, _)) = name_string(aml, body + ret + 1) else {
                continue;
            };
            if let Some(s) = named_package(tables, &seg) {
                return Some(s);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dword(v: u32) -> Vec<u8> {
        let mut o = vec![DWORD_PREFIX];
        o.extend_from_slice(&v.to_le_bytes());
        o
    }

    /// `Package (6) { freq, power, lat, lat, ctl, st }`.
    fn state(mhz: u32, ctl: u32) -> Vec<u8> {
        let mut body = vec![6u8];
        for v in [mhz, 35000, 10, 10, ctl, ctl] {
            body.extend(dword(v));
        }
        let mut o = vec![PACKAGE_OP, (body.len() + 1) as u8];
        o.extend(body);
        o
    }

    /// `Package (n) { states }`, with a two-byte PkgLength when needed.
    fn package(states: &[Vec<u8>]) -> Vec<u8> {
        let mut body = vec![states.len() as u8];
        for s in states {
            body.extend_from_slice(s);
        }
        let len = body.len() + 2;
        let mut o = vec![PACKAGE_OP, 0x40 | (len & 0x0f) as u8, (len >> 4) as u8];
        o.extend(body);
        o
    }

    fn intel_states() -> Vec<Vec<u8>> {
        vec![
            state(3601, 0x2a00),
            state(3600, 0x2400),
            state(2800, 0x1c00),
            state(800, 0x0800),
        ]
    }

    #[test]
    fn a_named_pss_is_read() {
        let mut aml = vec![0x10, 0x00, b'P', b'R', b'0', b'0'];
        aml.push(NAME_OP);
        aml.extend_from_slice(b"_PSS");
        aml.extend(package(&intel_states()));
        let s = find_pss(&[&aml]).unwrap();
        assert_eq!(s.len(), 4);
        assert_eq!(s[0], (3601, 0x2a00, 10));
        assert_eq!(s[3], (800, 0x0800, 10));
    }

    #[test]
    fn a_method_returning_a_name_is_followed() {
        // Method (_PSS, 0) { Return (SPSS) } in one table, the name in another.
        let mut m = vec![METHOD_OP, 0x0B];
        m.extend_from_slice(b"_PSS");
        m.push(0x00);
        m.push(RETURN_OP);
        m.extend_from_slice(b"SPSS");
        let mut n = vec![NAME_OP];
        n.extend_from_slice(b"SPSS");
        n.extend(package(&intel_states()));
        let s = find_pss(&[&m, &n]).unwrap();
        assert_eq!(s.len(), 4);
        assert_eq!(s[1], (3600, 0x2400, 10));
        // A rooted path to it works as well.
        let mut m2 = vec![METHOD_OP, 0x11];
        m2.extend_from_slice(b"_PSS");
        m2.push(0x00);
        m2.push(RETURN_OP);
        m2.extend_from_slice(b"\\\x2e_PR_SPSS");
        assert_eq!(find_pss(&[&m2, &n]).unwrap().len(), 4);
    }

    #[test]
    fn anything_but_six_integers_is_refused() {
        // A state of five.
        let mut bad = vec![5u8];
        for v in [3600u32, 1, 10, 10, 0x2400] {
            bad.extend(dword(v));
        }
        let mut st = vec![PACKAGE_OP, (bad.len() + 1) as u8];
        st.extend(bad);
        let mut aml = vec![NAME_OP];
        aml.extend_from_slice(b"_PSS");
        aml.extend(package(&[st]));
        assert_eq!(find_pss(&[&aml]), None);
        // A reference where a number should be.
        let mut aml = vec![NAME_OP];
        aml.extend_from_slice(b"_PSS");
        aml.extend(package(&[vec![
            PACKAGE_OP, 0x08, 6, b'F', b'R', b'E', b'Q', 0,
        ]]));
        assert_eq!(find_pss(&[&aml]), None);
        // Truncated.
        let mut aml = vec![NAME_OP];
        aml.extend_from_slice(b"_PSS");
        let p = package(&intel_states());
        aml.extend_from_slice(&p[..p.len() - 3]);
        assert_eq!(find_pss(&[&aml]), None);
        assert_eq!(find_pss(&[]), None);
    }

    #[test]
    fn small_integer_encodings() {
        assert_eq!(integer(&[ZERO_OP], 0), Some((0, 1)));
        assert_eq!(integer(&[ONE_OP], 0), Some((1, 1)));
        assert_eq!(integer(&[BYTE_PREFIX, 0x7f], 0), Some((0x7f, 2)));
        assert_eq!(integer(&[WORD_PREFIX, 0x34, 0x12], 0), Some((0x1234, 3)));
        assert_eq!(pkg_length(&[0x3f], 0), Some((0x3f, 1)));
        assert_eq!(pkg_length(&[0x45, 0x12], 0), Some((0x125, 2)));
    }
}
