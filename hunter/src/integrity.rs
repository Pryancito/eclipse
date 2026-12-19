//! Exec integrity: SHA-384 appraisal of the image about to run, against a set
//! of digests the operator pinned (IMA-style, without the TPM).
//!
//! The exec domain answers *where* a program may run from and *which* names
//! are trusted; neither can tell `/usr/bin/ssh` from a file of the same name
//! that someone with write access to `/usr/bin` replaced. That is this
//! domain's question, and the only one it asks:
//!
//! * a program with a pinned digest runs only if its bytes still hash to it;
//! * with `require-hash on`, a program with **no** pinned digest does not run
//!   either (the integrity analogue of a deny-by-default allowlist).
//!
//! Both are decided by [`policy::integrity_mode`]: `Report` records a mismatch
//! and lets it run, `Enforce` blocks it. With nothing pinned the domain checks
//! nothing at all, so the default costs one lock and a map miss per exec.
//!
//! ## What is hashed
//!
//! The kernel hands over the **image** it is about to map -- the same VMO the
//! loader reads the segments from -- not the file. A check that re-read the file
//! would race a writer swapping it between the hash and the load; hashing the
//! mapped bytes leaves no such window.
//!
//! ## Cost
//!
//! Only images with a pinned digest (or every image, under `require-hash`) are
//! hashed, and each image is hashed once: the digest is cached by the image's
//! kernel object id. Ids are never reused, and an exec'd image is a private
//! copy of the file that nothing writes, so a cached digest cannot go stale.
//! The kernel's own image cache hands the same VMO to every exec of an
//! unchanged binary, so a shell running `ls` a thousand times hashes it once.
//!
//! ## Which hash
//!
//! SHA-384, the one CNSA 2.0 asks for, is what `hunterctl hash` pins. A
//! SHA-256 pin, what it wrote before, is still honoured ([`Pin`]): under
//! `require-hash` an upgrade that forgot them would leave the machine unable
//! to run anything. The antivirus goes on matching files by SHA-256
//! ([`Digest`]), which is how the world names malware, and so does the boot,
//! which is measured by rboot.
//!
//! ## Names
//!
//! A program is looked up by every name the caller passes, canonicalized: the
//! name as executed and the path it resolves to through links. A digest pinned
//! as `/bin/ls` and one pinned as `/bin/busybox` both apply to `ls` when one is
//! a link to the other, and if both are pinned both must match.

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use lock::Mutex;
use sha2::{Sha256, Sha384};

use crate::event_log::{record, Severity};
use crate::policy::{self, Mode};

/// A SHA-256 digest.
pub type Digest = [u8; 32];

/// The digest a program is pinned to. Which hash it is shows in its length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pin {
    /// What pins are made with.
    Sha384([u8; 48]),
    /// What they were made with.
    Sha256(Digest),
}

impl Pin {
    /// 96 hex digits, or 64, in either case.
    pub fn parse(s: &str) -> Option<Pin> {
        if s.len() == 96 {
            // 32 bytes and 16, the second filled up to be read as the first.
            let (head, tail) = (s.get(..64)?, s.get(64..)?);
            let (head, tail) = (parse_hex(head)?, parse_hex(&format!("{tail:0<64}"))?);
            let mut d = [0u8; 48];
            d[..32].copy_from_slice(&head);
            d[32..].copy_from_slice(&tail[..16]);
            return Some(Pin::Sha384(d));
        }
        parse_hex(s).map(Pin::Sha256)
    }

    /// Lower-case hex, for the audit trail.
    pub fn to_hex(&self) -> String {
        let d: &[u8] = match self {
            Pin::Sha384(d) => d,
            Pin::Sha256(d) => d,
        };
        d.iter().map(|b| format!("{:02x}", b)).collect()
    }

    /// The name of the hash.
    fn hash(&self) -> &'static str {
        match self {
            Pin::Sha384(_) => "SHA-384",
            Pin::Sha256(_) => "SHA-256",
        }
    }

    /// The digest of an image, by the same hash as this one (see
    /// [`sha256_image`] for `read`).
    fn of_image(&self, len: usize, read: &mut dyn FnMut(usize, &mut [u8]) -> bool) -> Option<Pin> {
        match self {
            Pin::Sha384(_) => digest_image::<Sha384>(len, read).map(|d| Pin::Sha384(d.into())),
            Pin::Sha256(_) => sha256_image(len, read).map(Pin::Sha256),
        }
    }
}

/// Cap on pinned digests, bounding kernel memory against a runaway list.
const MAX_HASHES: usize = 65_536;

/// Cap on cached image digests. Kernel object ids only grow, so evicting the
/// smallest key evicts the oldest image.
const MAX_CACHED: usize = 512;

/// Bytes hashed per read of the image: heap, not stack -- this runs on the
/// guard-page-less coroutine stack of every `execve`.
const CHUNK: usize = 64 * 1024;

lazy_static::lazy_static! {
    /// Pinned digests by canonical program path.
    static ref HASHES: Mutex<BTreeMap<String, Pin>> = Mutex::new(BTreeMap::new());
    /// Digests already computed, by image (kernel object) id and hash: an
    /// image is hashed twice only if it is pinned both ways.
    static ref CACHE: Mutex<BTreeMap<(u64, &'static str), Pin>> = Mutex::new(BTreeMap::new());
}

/// Whether a program with no pinned digest is a violation too.
static REQUIRE_HASH: AtomicBool = AtomicBool::new(false);

/// Lower-case hex of a digest, for the audit trail.
pub fn to_hex(d: &Digest) -> String {
    let mut s = String::with_capacity(64);
    for b in d {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

/// Parses 64 hex digits (either case) into a digest.
pub fn parse_hex(s: &str) -> Option<Digest> {
    let s = s.as_bytes();
    if s.len() != 64 {
        return None;
    }
    let nibble = |c: u8| -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    };
    let mut out = [0u8; 32];
    for (i, pair) in s.chunks(2).enumerate() {
        out[i] = (nibble(pair[0])? << 4) | nibble(pair[1])?;
    }
    Some(out)
}

/// Parses one line of `sha384sum` output -- `<hex>  <path>`, or `<hex> *<path>`
/// in binary mode -- which is the format of `/etc/hunter/hashes`, so the file
/// can be written by `sha384sum` itself, or by `sha256sum` (see [`Pin`]). `Ok(None)` for a blank line or a
/// comment.
pub fn parse_sums_line(line: &str) -> Result<Option<(Pin, String)>, String> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return Ok(None);
    }
    let (hex, rest) = line
        .split_once(char::is_whitespace)
        .ok_or_else(|| format!("expected '<sha384> <path>': {}", line))?;
    let digest =
        Pin::parse(hex).ok_or_else(|| format!("not a SHA-384 or SHA-256 digest: {}", hex))?;
    let path = rest.trim_start();
    let path = path.strip_prefix('*').unwrap_or(path);
    if !path.starts_with('/') {
        return Err(format!("path must be absolute: {}", path));
    }
    Ok(Some((digest, String::from(path))))
}

/// Pins `digest` for the program at `path`, replacing any earlier pin.
///
/// Gated by the tighten-only latch whatever it replaces: a new pin under
/// `require-hash` admits a program, and a changed one admits different bytes
/// under an old name -- both relax the policy.
pub fn add_exec_hash(path: &str, digest: Pin) {
    if !policy::allow_relaxing("pin exec hash") {
        return;
    }
    let canon = policy::canonicalize(path);
    let mut map = HASHES.lock();
    if map.len() >= MAX_HASHES && !map.contains_key(&canon) {
        record(
            0,
            Severity::Warning,
            "CONTROL",
            "WARNING",
            format!(
                "exec hash list full ({}); not pinned: {}",
                MAX_HASHES, canon
            ),
        );
        return;
    }
    if map.insert(canon.clone(), digest) != Some(digest) {
        record(
            0,
            Severity::Notice,
            "CONTROL",
            "CONFIG",
            format!("exec hash pinned: {} {}", digest.to_hex(), canon),
        );
    }
}

/// Number of pinned digests.
pub fn exec_hash_count() -> usize {
    HASHES.lock().len()
}

/// The digest pinned for `path`, if any.
pub fn pinned(path: &str) -> Option<Pin> {
    HASHES.lock().get(&policy::canonicalize(path)).copied()
}

/// Turns `require-hash` on or off. Off is a relaxation and refused once sealed.
pub fn set_require_hash(on: bool) {
    if !on && !policy::allow_relaxing("require-hash off") {
        return;
    }
    if REQUIRE_HASH.swap(on, Ordering::SeqCst) != on {
        record(
            0,
            Severity::Notice,
            "CONTROL",
            "CONFIG",
            format!("require-hash {}", if on { "on" } else { "off" }),
        );
    }
}

/// Whether a program with no pinned digest is a violation.
pub fn require_hash() -> bool {
    REQUIRE_HASH.load(Ordering::SeqCst)
}

/// SHA-256 of an image of `len` bytes, read through `read(offset, buf)`,
/// which fills `buf` from `offset` and answers whether it could.
pub fn sha256_image(len: usize, read: &mut dyn FnMut(usize, &mut [u8]) -> bool) -> Option<Digest> {
    digest_image::<Sha256>(len, read).map(Into::into)
}

fn digest_image<H: sha2::Digest>(
    len: usize,
    read: &mut dyn FnMut(usize, &mut [u8]) -> bool,
) -> Option<sha2::digest::Output<H>> {
    let mut hasher = H::new();
    let mut buf = vec![0u8; CHUNK.min(len.max(1))];
    let mut off = 0;
    while off < len {
        let n = (len - off).min(buf.len());
        if !read(off, &mut buf[..n]) {
            return None;
        }
        hasher.update(&buf[..n]);
        off += n;
    }
    Some(hasher.finalize())
}

/// The exec hook: appraises the image about to run.
///
/// `names` are the program's paths (as executed, and resolved through links);
/// `image_id` the kernel object id of the image, used to hash each image once
/// (`0` disables the cache); `len` and `read` give its bytes. Returns `true`
/// if execution may proceed under [`policy::integrity_mode`].
pub fn check_exec_integrity(
    names: &[&str],
    image_id: u64,
    len: usize,
    read: &mut dyn FnMut(usize, &mut [u8]) -> bool,
) -> bool {
    let mode = policy::integrity_mode();
    if mode == Mode::Off {
        return true;
    }
    let expected: Vec<(String, Pin)> = {
        let map = HASHES.lock();
        if map.is_empty() && !require_hash() {
            return true;
        }
        names
            .iter()
            .map(|n| policy::canonicalize(n))
            .filter_map(|c| map.get(&c).map(|d| (c, *d)))
            .collect()
    };
    let shown = names.first().copied().unwrap_or("?");
    if expected.is_empty() {
        if !require_hash() {
            return true;
        }
        return violation(mode, format!("no pinned digest (require-hash): {}", shown));
    }
    for (path, want) in &expected {
        let actual = match cached(image_id, want.hash()) {
            Some(d) => d,
            None => match want.of_image(len, read) {
                Some(d) => {
                    remember(image_id, d);
                    d
                }
                None => return violation(mode, format!("image unreadable for hashing: {}", shown)),
            },
        };
        if *want != actual {
            return violation(
                mode,
                format!(
                    "{} mismatch: {} is {} but {} was pinned",
                    want.hash(),
                    path,
                    actual.to_hex(),
                    want.to_hex()
                ),
            );
        }
    }
    true
}

fn cached(image_id: u64, hash: &'static str) -> Option<Pin> {
    if image_id == 0 {
        return None;
    }
    CACHE.lock().get(&(image_id, hash)).copied()
}

fn remember(image_id: u64, d: Pin) {
    if image_id == 0 {
        return;
    }
    let mut cache = CACHE.lock();
    if cache.len() >= MAX_CACHED {
        cache.pop_first();
    }
    cache.insert((image_id, d.hash()), d);
}

/// Drop every digest kept under `image_id`: the bytes it stood for may not be
/// the ones that were hashed.
pub fn forget_image(image_id: u64) {
    if image_id == 0 {
        return;
    }
    let mut cache = CACHE.lock();
    let stale: Vec<(u64, &'static str)> = cache
        .range((image_id, "")..)
        .take_while(|((id, _), _)| *id == image_id)
        .map(|(k, _)| *k)
        .collect();
    for key in stale {
        cache.remove(&key);
    }
}

/// Records an integrity violation and answers whether the exec may proceed.
fn violation(mode: Mode, what: String) -> bool {
    if mode == Mode::Enforce {
        warn!("hunter: BLOCKED exec ({})", what);
        record(0, Severity::Critical, "INTEGRITY", "BLOCKED", what);
        false
    } else {
        warn!("hunter: integrity violation (report): {}", what);
        record(0, Severity::Warning, "INTEGRITY", "WARNING", what);
        true
    }
}

/// Test-only: forget every pin, every cached digest and `require-hash`.
#[cfg(test)]
pub(crate) fn reset_for_test() {
    HASHES.lock().clear();
    CACHE.lock().clear();
    REQUIRE_HASH.store(false, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SHA-256("abc"), FIPS 180-2 appendix B.1.
    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    /// SHA-384("abc"), FIPS 180-2 appendix D.1.
    const ABC384: &str = "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed\
                          8086072ba1e7cc2358baeca134c825a7";

    fn pin(hex: &str) -> Pin {
        Pin::parse(hex).unwrap()
    }

    fn reader(bytes: &'static [u8]) -> impl FnMut(usize, &mut [u8]) -> bool {
        move |off, buf| {
            buf.copy_from_slice(&bytes[off..off + buf.len()]);
            true
        }
    }

    fn check(names: &[&str], id: u64, bytes: &'static [u8]) -> bool {
        check_exec_integrity(names, id, bytes.len(), &mut reader(bytes))
    }

    #[test]
    fn the_digest_is_sha256() {
        assert_eq!(to_hex(&sha256_image(3, &mut reader(b"abc")).unwrap()), ABC);
        assert_eq!(parse_hex(ABC).map(|d| to_hex(&d)).as_deref(), Some(ABC));
        assert_eq!(parse_hex(&ABC.to_uppercase()), parse_hex(ABC));
        assert!(parse_hex(&ABC[1..]).is_none());
        assert!(parse_hex(&ABC.replace('a', "g")).is_none());
    }

    #[test]
    fn a_pin_is_sha384_or_the_sha256_it_was() {
        for (hex, hash) in [(ABC384, "SHA-384"), (ABC, "SHA-256")] {
            let p = pin(hex);
            assert_eq!((p.hash(), p.to_hex().as_str()), (hash, hex));
            assert_eq!(p.of_image(3, &mut reader(b"abc")), Some(p));
            assert_eq!(pin(&hex.to_uppercase()), p);
            assert!(Pin::parse(&hex[2..]).is_none());
            assert!(Pin::parse(&hex.replace('c', "g")).is_none());
        }
        // 96 bytes that are not 96 digits, cut where a character is not.
        assert!(Pin::parse(&"ñ".repeat(48)).is_none());
    }

    /// A machine upgraded with its old pins and one new: each is asked by
    /// its own hash, and the cache does not answer one with the other.
    #[test]
    fn both_kinds_of_pin_hold_at_once() {
        let _g = crate::test_globals::lock();
        policy::reset_for_test();
        policy::set_integrity_mode(Mode::Enforce);
        add_exec_hash("/bin/old", pin(ABC));
        add_exec_hash("/bin/new", pin(ABC384));
        for _ in 0..2 {
            assert!(check(&["/bin/old", "/bin/new"], 77, b"abc"));
            assert!(!check(&["/bin/new"], 78, b"abd"));
            assert!(!check(&["/bin/old"], 78, b"abd"));
        }
        policy::reset_for_test();
    }

    #[test]
    fn sha256sum_lines_parse_in_both_modes() {
        let text = format!("{}  /bin/abc", ABC);
        assert_eq!(
            parse_sums_line(&text).unwrap(),
            Some((pin(ABC), String::from("/bin/abc")))
        );
        let binary = format!("{} */bin/abc", ABC);
        assert_eq!(
            parse_sums_line(&binary).unwrap(),
            parse_sums_line(&text).unwrap()
        );
        assert_eq!(parse_sums_line("  # comment").unwrap(), None);
        assert!(parse_sums_line(&format!("{}  bin/abc", ABC)).is_err());
        assert!(parse_sums_line("deadbeef  /bin/abc").is_err());
    }

    #[test]
    fn nothing_pinned_checks_nothing() {
        let _g = crate::test_globals::lock();
        policy::reset_for_test();
        policy::set_integrity_mode(Mode::Enforce);
        // The reader would panic if it were ever asked for a byte.
        assert!(check_exec_integrity(
            &["/bin/x"],
            1,
            10,
            &mut |_, _| panic!()
        ));
        policy::reset_for_test();
    }

    #[test]
    fn a_pinned_program_runs_only_with_its_own_bytes() {
        let _g = crate::test_globals::lock();
        policy::reset_for_test();
        add_exec_hash("/bin/abc", pin(ABC));

        assert!(check(&["/bin/abc"], 0, b"abc"));
        // Report: a swapped binary is recorded but still runs.
        assert!(check(&["/bin/abc"], 0, b"abd"));
        policy::set_integrity_mode(Mode::Enforce);
        assert!(!check(&["/bin/abc"], 0, b"abd"));
        assert!(check(&["/bin/abc"], 0, b"abc"));
        // Through a non-canonical name, and through a link whose target is pinned.
        assert!(!check(&["/bin/../bin/abc"], 0, b"abd"));
        assert!(!check(&["/usr/local/bin/link", "/bin/abc"], 0, b"abd"));
        // An unpinned program is none of this domain's business by default.
        assert!(check(&["/bin/other"], 0, b"anything"));
        policy::reset_for_test();
    }

    #[test]
    fn require_hash_denies_the_unpinned() {
        let _g = crate::test_globals::lock();
        policy::reset_for_test();
        policy::set_integrity_mode(Mode::Enforce);
        set_require_hash(true);
        assert!(!check(&["/bin/other"], 0, b"anything"));
        add_exec_hash("/bin/abc", pin(ABC));
        assert!(check(&["/bin/abc"], 0, b"abc"));
        policy::reset_for_test();
    }

    #[test]
    fn each_image_is_hashed_once() {
        let _g = crate::test_globals::lock();
        policy::reset_for_test();
        policy::set_integrity_mode(Mode::Enforce);
        add_exec_hash("/bin/abc", pin(ABC));
        let mut reads = 0;
        let mut count = |off: usize, buf: &mut [u8]| {
            reads += 1;
            buf.copy_from_slice(&b"abc"[off..off + buf.len()]);
            true
        };
        assert!(check_exec_integrity(&["/bin/abc"], 42, 3, &mut count));
        assert!(check_exec_integrity(&["/bin/abc"], 42, 3, &mut count));
        assert_eq!(reads, 1, "the second exec of the same image read it again");
        policy::reset_for_test();
    }

    #[test]
    fn an_unreadable_image_is_a_violation() {
        let _g = crate::test_globals::lock();
        policy::reset_for_test();
        policy::set_integrity_mode(Mode::Enforce);
        add_exec_hash("/bin/abc", pin(ABC));
        assert!(!check_exec_integrity(&["/bin/abc"], 0, 3, &mut |_, _| {
            false
        }));
        policy::reset_for_test();
    }

    #[test]
    fn the_latch_stops_new_pins_and_require_hash_off() {
        let _g = crate::test_globals::lock();
        policy::reset_for_test();
        set_require_hash(true);
        policy::seal_tighten_only();
        add_exec_hash("/bin/abc", pin(ABC));
        assert_eq!(
            exec_hash_count(),
            0,
            "a pin after the seal admits new bytes"
        );
        set_require_hash(false);
        assert!(require_hash());
        policy::reset_for_test();
    }
}
