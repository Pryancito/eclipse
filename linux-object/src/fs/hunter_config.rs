//! Boot-time loader for hunter's `/etc/hunter/` policy files.
//!
//! The kernel reads (never writes) three optional files from the root
//! filesystem at boot:
//!
//! * `/etc/hunter/whitelist` — trusted programs that may always run.
//! * `/etc/hunter/blacklist` — denied programs that must never run.
//! * `/etc/hunter/hashes` — pinned SHA-384 digests, in `sha384sum` format
//!   (`<sha384>  <path>`), so `sha384sum /bin/* > /etc/hunter/hashes` writes it.
//! * `/etc/hunter/signatures` — the operator's own antivirus signatures
//!   (`hash:<sha256>:<Name>` / `bytes:<hex>:<Name>`).
//! * `/etc/hunter/keys` — `feed-key <name> <base64>` lines: the ML-DSA-87 keys
//!   signed feeds are checked with (see `hunter::feed`).
//! * `/etc/hunter/ports` — the listening ports the network monitor expects,
//!   in `hunter::netmon`'s language (`expect tcp 22 /usr/sbin/sshd`).
//! * `/etc/hunter/firewall` — the per-application firewall's rules
//!   (`allow /usr/bin/curl out`, `deny /usr/bin/nc`; see `hunter::firewall`),
//!   which lunarhunter appends to when the person answers a question.
//! * `/etc/hunter/boot` — golden digests of the boot itself (`<sha256>  kernel`,
//!   `cmdline`, ...; see `hunter::boot`), compared against what the loader
//!   measured once `policy.conf` has set the mode.
//! * `/etc/hunter/policy.conf` — a script in hunter's control language
//!   (`mode exec enforce`, `learning off`, `seal`, ...; see
//!   `hunter::control`), applied after the lists so it can override the
//!   learning default below and seal the result.
//! * `/etc/hunter/signatures.d/*` — the feeds `hunterctl update-signatures`
//!   downloads, each verified against its `.sig` when it has one (see
//!   `hunter_feeds`). Last, after the keys and after policy.conf, which may
//!   say `require-signed-feeds on`; a feed only ever adds signatures, so the
//!   seal does not stand in its way.
//!
//! Each non-empty, non-`#` line is one entry. A trailing `/` makes it a
//! directory prefix (everything beneath it); otherwise it is an exact program
//! path. Missing files are fine — the lists simply stay empty.
//!
//! * `/var/lib/hunter/learned` — the programs learned on earlier boots, one
//!   exact path per line, read after the two lists and before `policy.conf`.
//! * `/var/lib/hunter/settings` — the switches (`mode`, `learning`,
//!   `media-lock`, ...) changed on the running system, which hunterd saves;
//!   applied right after `policy.conf` (see `hunter::settings`).
//!
//! Learned programs (trust-on-first-use) live in kernel memory and are surfaced
//! at `/proc/hunter`. The kernel deliberately does not write the FS: `hunterd`
//! (`hunterctl daemon`) copies them to `/var/lib/hunter/learned`, and this
//! module hands them back to `hunter::policy` as learned at the next boot.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use rcore_fs::vfs::INode;

/// Largest config file we will read (1 MiB), bounding boot-time memory.
const MAX_CONFIG_BYTES: usize = 1 << 20;

/// Loads `/etc/hunter/{whitelist,blacklist}` from `root` into hunter's policy
/// and enables exec learning so safe programs are auto-trusted without denial.
pub fn load(root: &Arc<dyn INode>) {
    // Learning on by default: a "whitelist that never denies" which builds
    // itself from observed-safe execs. The blacklist remains the only deny.
    hunter::policy::set_exec_learning(true);
    let n_white = load_list(root, "/etc/hunter/whitelist", List::Whitelist);
    let n_black = load_list(root, "/etc/hunter/blacklist", List::Blacklist);
    // After the blacklist, so a program denied since it was learned stays
    // denied; before policy.conf, whose `seal` would refuse every one of them.
    let n_learned = load_list(root, LEARNED_FILE, List::Learned);
    kernel_hal::klog_info!(
        "hunter: loaded /etc/hunter (whitelist={}, blacklist={}, learned={}, learning=on)",
        n_white,
        n_black,
        n_learned
    );
    if n_learned > 0 {
        hunter::event_log::record(
            0,
            hunter::Severity::Notice,
            "CONTROL",
            "CONFIG",
            alloc::format!(
                "restored {} learned programs from {}",
                n_learned,
                LEARNED_FILE
            ),
        );
    }
    let n_hash = load_hashes(root, HASHES_FILE);
    if n_hash > 0 {
        kernel_hal::klog_info!("hunter: pinned {} SHA-256 digests", n_hash);
    }
    let mut n_sig = load_signatures(root, SIGNATURES_FILE);
    // The ports before policy.conf, so a `seal` there finds the rules in place.
    let n_ports = load_ports(root, PORTS_FILE);
    if n_ports > 0 {
        kernel_hal::klog_info!("hunter: {} netmon rule(s) from {}", n_ports, PORTS_FILE);
    }
    // The firewall's rules before policy.conf too, so a `seal` there seals them.
    let n_net = load_firewall(root, FIREWALL_FILE);
    if n_net > 0 {
        kernel_hal::klog_info!("hunter: loaded {} firewall rules", n_net);
    }
    // The keys before the feeds they verify; policy.conf before them too, for
    // `require-signed-feeds`.
    load_policy(root, KEYS_FILE);
    load_policy(root, POLICY_CONF);
    // What the operator wrote is in: the switches changed live from here on
    // are the ones hunterd saves. Then the ones saved on earlier boots, after
    // policy.conf so a choice made live outlasts the reboot, and before the
    // feeds, which `require-signed-feeds` may be one of.
    hunter::settings::mark_baseline();
    load_script(root, SETTINGS_FILE, hunter::settings::restore);
    n_sig += super::hunter_feeds::load_all(root);
    if n_sig > 0 {
        kernel_hal::klog_info!("hunter: loaded {} antivirus signatures", n_sig);
    }
    // Last: the appraisal runs under the operator's integrity mode, which is
    // `policy.conf`'s to set, and under `enforce` a tampered boot seals
    // hunter -- after which nothing above could have been loaded.
    let n_boot = load_boot_pins(root, BOOT_FILE);
    let verdict = hunter::boot::appraise();
    kernel_hal::klog_info!(
        "hunter: boot integrity {} ({} item(s) pinned)",
        verdict.as_str(),
        n_boot
    );
}

/// The golden digests of the boot (see `hunter::boot`).
const BOOT_FILE: &str = "/etc/hunter/boot";

/// Reads `/etc/hunter/boot` and pins every item in it. Line by line, like
/// `hashes`: a line that does not parse leaves one item unpinned and says so.
fn load_boot_pins(root: &Arc<dyn INode>, path: &str) -> usize {
    let mut count = 0;
    for_each_line(root, path, |i, line| {
        match hunter::boot::parse_pin_line(line) {
            Ok(Some((item, digest))) => match hunter::boot::pin(item, digest) {
                Ok(()) => count += 1,
                Err(e) => kernel_hal::klog_info!("hunter: {}:{}: skipped: {}", path, i, e),
            },
            Ok(None) => {}
            Err(e) => kernel_hal::klog_info!("hunter: {}:{}: skipped: {}", path, i, e),
        }
    });
    count
}

/// The listeners the network monitor expects (see `hunter::netmon`).
const PORTS_FILE: &str = "/etc/hunter/ports";

/// Reads `/etc/hunter/ports`, line by line like the signatures: a bad line
/// loses one rule, said by name, and the listener it meant to allow is
/// reported -- the same as with no rule at all. Read before `policy.conf`, so
/// a `seal` there finds the rules in place instead of refusing them.
fn load_ports(root: &Arc<dyn INode>, path: &str) -> usize {
    let mut count = 0;
    for_each_line(root, path, |i, line| {
        match hunter::netmon::parse_line(line) {
            Ok(Some(d)) => {
                hunter::netmon::apply(&d, 0);
                count += 1;
            }
            Ok(None) => {}
            Err(e) => kernel_hal::klog_info!("hunter: {}:{}: skipped: {}", path, i, e),
        }
    });
    count
}

/// The per-application firewall's rules (see `hunter::firewall`).
const FIREWALL_FILE: &str = "/etc/hunter/firewall";

/// Reads `/etc/hunter/firewall`, line by line like the lists: a bad line loses
/// one rule, said by number, and the program it was about is asked about
/// again -- which is what it would be with no file at all. Loaded before
/// `policy.conf`, so a `seal` there seals these rules too.
fn load_firewall(root: &Arc<dyn INode>, path: &str) -> usize {
    let mut count = 0;
    for_each_line(
        root,
        path,
        |i, line| match hunter::firewall::parse_rules_line(line) {
            Ok(Some(d)) => {
                hunter::firewall::apply(&d);
                count += 1;
            }
            Ok(None) => {}
            Err(e) => kernel_hal::klog_info!("hunter: {}:{}: skipped: {}", path, i, e),
        },
    );
    count
}

/// Where `hunterd` keeps the learned set between boots.
const LEARNED_FILE: &str = "/var/lib/hunter/learned";

/// Which of hunter's lists a file feeds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum List {
    Whitelist,
    Blacklist,
    /// Programs learned on an earlier boot: exact paths only, each one held
    /// to the test it passed to be learned (see
    /// `hunter::policy::restore_learned_exec_path`).
    Learned,
}

/// The operator's own antivirus signatures (see `hunter::av`).
const SIGNATURES_FILE: &str = "/etc/hunter/signatures";
/// Trusted feed keys, as `feed-key` directives.
const KEYS_FILE: &str = "/etc/hunter/keys";

/// Reads `/etc/hunter/signatures` into the antivirus database, line by line:
/// a bad line loses one signature, said by name, not the database.
fn load_signatures(root: &Arc<dyn INode>, path: &str) -> usize {
    let mut count = 0;
    for_each_line(root, path, |i, line| {
        match hunter::av::parse_signature(line) {
            Ok(Some(sig)) => {
                if hunter::feed::add_local(sig) {
                    count += 1;
                }
            }
            Ok(None) => {}
            Err(e) => kernel_hal::klog_info!("hunter: {}:{}: skipped: {}", path, i, e),
        }
    });
    count
}

/// Calls `f(line_number, line)` for each UTF-8 line of the file at `path`
/// (up to [`MAX_CONFIG_BYTES`]; a cut last line is dropped, a line that is not
/// UTF-8 is skipped by number). A missing file has no lines.
fn for_each_line(root: &Arc<dyn INode>, path: &str, mut f: impl FnMut(usize, &str)) {
    let inode = match root.lookup(path) {
        Ok(i) => i,
        Err(_) => return,
    };
    let full_size = match inode.metadata() {
        Ok(m) => m.size,
        Err(_) => return,
    };
    let mut buf = vec![0u8; full_size.min(MAX_CONFIG_BYTES)];
    let n = read_all(inode.as_ref(), &mut buf);
    let mut lines: alloc::vec::Vec<&[u8]> = buf[..n].split(|b| *b == b'\n').collect();
    if full_size > n && lines.last().map(|l| !l.is_empty()).unwrap_or(false) {
        lines.pop();
    }
    for (i, raw) in lines.into_iter().enumerate() {
        match core::str::from_utf8(raw) {
            Ok(line) => f(i + 1, line),
            Err(_) => kernel_hal::klog_info!("hunter: {}:{}: skipped: not UTF-8", path, i + 1),
        }
    }
}

/// The operator's pinned digests (see `hunter::integrity`).
const HASHES_FILE: &str = "/etc/hunter/hashes";

/// Reads `/etc/hunter/hashes` and pins every digest in it. Returns how many.
///
/// Line by line, like the lists and unlike `policy.conf`: a pin is a check,
/// so a line that does not parse leaves one program unpinned -- which is what
/// it would be with no file at all -- and is said by name. A file cut at
/// [`MAX_CONFIG_BYTES`] drops its last line, as the lists do.
fn load_hashes(root: &Arc<dyn INode>, path: &str) -> usize {
    let inode = match root.lookup(path) {
        Ok(i) => i,
        Err(_) => return 0,
    };
    let full_size = match inode.metadata() {
        Ok(m) => m.size,
        Err(_) => return 0,
    };
    let size = full_size.min(MAX_CONFIG_BYTES);
    let mut buf = vec![0u8; size];
    let n = read_all(inode.as_ref(), &mut buf);
    let mut lines: alloc::vec::Vec<&[u8]> = buf[..n].split(|b| *b == b'\n').collect();
    if (full_size > n) && lines.last().map(|l| !l.is_empty()).unwrap_or(false) {
        lines.pop();
    }
    let mut count = 0;
    for (i, raw) in lines.into_iter().enumerate() {
        let parsed = core::str::from_utf8(raw)
            .map_err(|_| alloc::string::String::from("not UTF-8"))
            .and_then(hunter::integrity::parse_sums_line);
        match parsed {
            Ok(Some((digest, program))) => {
                hunter::integrity::add_exec_hash(&program, digest);
                count += 1;
            }
            Ok(None) => {}
            Err(e) => kernel_hal::klog_info!("hunter: {}:{}: skipped: {}", path, i + 1, e),
        }
    }
    count
}

/// Appraises an image about to be executed against the pinned digests:
/// `names` are the program's paths, `vmo` the image the loader maps. Shared by
/// `execve`, the `PT_INTERP` / `#!` interpreters and the boot-time spawn, so
/// all of them hash the bytes that will actually run.
///
/// Two questions of the same bytes: is it the program that was pinned
/// (`integrity`), and is it malware (`av`).
pub fn appraise(names: &[&str], vmo: &zircon_object::vm::VmObject) -> bool {
    use zircon_object::object::KernelObject;
    appraise_bytes(names, vmo, vmo.id(), vmo.content_size())
}

/// [`appraise`] of the first `len` bytes of `vmo`, with the verdicts kept
/// under `image_id` (0 keeps none). For an image that is the file's page
/// cache, which outlives a write to the file and is longer than the file: its
/// id would hand a rewritten program the digest of the old one.
pub fn appraise_bytes(
    names: &[&str],
    vmo: &zircon_object::vm::VmObject,
    image_id: u64,
    len: usize,
) -> bool {
    use crate::loader::exec_stats;
    // What each check read, for the `exec hunter` line of /proc/perf/kernel.
    let mut bytes = 0u64;
    let mut read = |off: usize, buf: &mut [u8]| {
        bytes += buf.len() as u64;
        vmo.read(off, buf).is_ok()
    };
    let from = exec_stats::now();
    let integrity = hunter::check_exec_integrity(names, image_id, len, &mut read);
    let integrity_took = exec_stats::since(from);
    let mut av_bytes = 0u64;
    let mut av_took = core::time::Duration::ZERO;
    let ok = integrity && {
        let mut read = |off: usize, buf: &mut [u8]| {
            av_bytes += buf.len() as u64;
            vmo.read(off, buf).is_ok()
        };
        let from = exec_stats::now();
        let ok = hunter::check_exec_av(names, image_id, len, &mut read);
        av_took = exec_stats::since(from);
        ok
    };
    exec_stats::note_appraisal(integrity_took, bytes, av_took, av_bytes);
    ok
}

/// The operator's stance: modes, learning, heuristics, extra entries, seal.
const POLICY_CONF: &str = "/etc/hunter/policy.conf";

/// Reads and applies `policy.conf`. A missing file leaves the defaults.
///
/// Unlike the lists, a policy that is not all there is not applied at all: a
/// script is all or nothing (see `hunter::control`), and a cut one is a script
/// nobody wrote. So a file over [`MAX_CONFIG_BYTES`], a short read, or bytes
/// that are not UTF-8 are rejected whole -- recorded as a `Critical` hunter
/// event, so the refusal is in `/proc/hunter` and on the console, not only in a
/// boot log line nobody reads.
fn load_policy(root: &Arc<dyn INode>, path: &str) {
    load_script(root, path, |text, path| {
        hunter::control::apply_script(text, path, 0)
    });
}

/// The switches hunterd saved from the running system (see `hunter::settings`).
const SETTINGS_FILE: &str = hunter::settings::SETTINGS_FILE;

/// Reads `path` whole and hands it to `apply`, with [`load_policy`]'s
/// all-or-nothing refusals: a saved settings file cut short is no more a
/// stance somebody chose than a cut `policy.conf` is.
fn load_script(
    root: &Arc<dyn INode>,
    path: &str,
    apply: fn(&str, &str) -> Result<usize, hunter::control::ParseError>,
) {
    let inode = match root.lookup(path) {
        Ok(i) => i,
        Err(_) => return,
    };
    let size = match inode.metadata() {
        Ok(m) => m.size,
        Err(_) => return,
    };
    if size > MAX_CONFIG_BYTES {
        reject_policy(path, "larger than 1 MiB");
        return;
    }
    let mut buf = vec![0u8; size];
    if read_all(inode.as_ref(), &mut buf) < size {
        reject_policy(path, "short read");
        return;
    }
    let text = match core::str::from_utf8(&buf) {
        Ok(t) => t,
        Err(_) => {
            reject_policy(path, "not UTF-8");
            return;
        }
    };
    match apply(text, path) {
        Ok(n) => kernel_hal::klog_info!("hunter: applied {} ({} directives)", path, n),
        Err(e) => kernel_hal::klog_info!(
            "hunter: {} REJECTED at line {}: {}",
            path,
            e.line,
            e.message
        ),
    }
}

fn reject_policy(path: &str, why: &str) {
    hunter::event_log::record(
        0,
        hunter::Severity::Critical,
        "CONTROL",
        "REJECTED",
        alloc::format!("{}: {}; nothing applied", path, why),
    );
    kernel_hal::klog_info!("hunter: {} REJECTED: {}", path, why);
}

/// Reads one list file and registers its entries. Returns how many were added.
/// A missing file yields `0` without error.
///
/// All three ways this used to give up failed **open**, which for a deny list is
/// the wrong direction, and all three were silent: the `klog` line says
/// `blacklist=0`, which reads as "no list configured" and not as "your list was
/// thrown away".
///
/// * `from_utf8` ran over the **whole** buffer, so one byte that is not UTF-8
///   anywhere in the file discarded every entry in it — an accented path in
///   latin-1 was enough. Each line is decoded on its own now, and only the line
///   that will not decode is dropped, by name in the log.
/// * A single `read_at` was taken for the whole file, so a short read lost the
///   tail without a word: the last programs in the deny list simply were not in
///   it. It reads in a loop now.
/// * The file is cut at [`MAX_CONFIG_BYTES`], and the cut can land in the
///   middle of a line. Half a path is not a shorter path, it is a **different**
///   one: `/usr/bin/evilprog` cut to `/usr/bin/evil` left the real program
///   unlisted, and a cut that lands just after a `/` turns the entry into a
///   directory prefix — `/usr/bin/foo` cut to `/usr/` in the whitelist trusts
///   the whole tree. A truncated file drops its last, incomplete line.
fn load_list(root: &Arc<dyn INode>, path: &str, list: List) -> usize {
    let inode = match root.lookup(path) {
        Ok(i) => i,
        Err(_) => return 0,
    };
    let full_size = match inode.metadata() {
        Ok(m) => m.size,
        Err(_) => return 0,
    };
    let size = full_size.min(MAX_CONFIG_BYTES);
    if size == 0 {
        return 0;
    }
    let mut buf = vec![0u8; size];
    let n = read_all(inode.as_ref(), &mut buf);
    register_entries(
        &buf[..n],
        full_size > MAX_CONFIG_BYTES || n < full_size,
        path,
        list,
    )
}

/// Fills `buf` from the start of `inode`, and answers how many bytes it got.
///
/// One `read_at` was taken for the whole file. A short read is a normal answer
/// --- nothing in the `vfs` trait promises otherwise --- and it lost the tail of
/// the policy file without a word, which for a deny list means the last programs
/// in it were simply not denied.
fn read_all(inode: &dyn INode, buf: &mut [u8]) -> usize {
    let mut n = 0;
    while n < buf.len() {
        match inode.read_at(n, &mut buf[n..]) {
            Ok(0) | Err(_) => break,
            Ok(got) => n += got,
        }
    }
    n
}

/// Registers the entries of one already-read policy file.
///
/// `cut` says the bytes are not all of it (the file was longer than
/// [`MAX_CONFIG_BYTES`], or the read stopped short), in which case the last line
/// has no terminator of its own and is not known to be whole.
fn register_entries(bytes: &[u8], cut: bool, path: &str, list: List) -> usize {
    let mut lines: alloc::vec::Vec<&[u8]> = bytes.split(|b| *b == b'\n').collect();
    // `split` always yields a last element; when the bytes end in a newline it
    // is empty, and then nothing was cut in half whatever `cut` says.
    if cut && lines.last().map(|l| !l.is_empty()).unwrap_or(false) {
        kernel_hal::klog_info!(
            "hunter: {} is longer than {} bytes; dropping its last, incomplete line",
            path,
            MAX_CONFIG_BYTES
        );
        lines.pop();
    }
    let mut count = 0;
    for raw in lines {
        let line = match core::str::from_utf8(raw) {
            Ok(t) => t.trim(),
            Err(_) => {
                // Not the whole file: just this line, and said out loud.
                kernel_hal::klog_info!("hunter: {}: skipping a line that is not UTF-8", path);
                continue;
            }
        };
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let is_prefix = line.ends_with('/');
        let entry = String::from(line);
        match (list, is_prefix) {
            (List::Whitelist, false) => hunter::policy::add_trusted_exec_path(entry),
            (List::Whitelist, true) => hunter::policy::add_trusted_exec_prefix(entry),
            (List::Blacklist, false) => hunter::policy::add_blacklisted_exec_path(entry),
            (List::Blacklist, true) => hunter::policy::add_blacklisted_exec_prefix(entry),
            // Learning never learns a directory, so a prefix in this file was
            // written by someone other than hunterd and is not taken.
            (List::Learned, true) => {
                kernel_hal::klog_info!("hunter: {}: skipped directory {}", path, line);
                continue;
            }
            (List::Learned, false) => {
                if !hunter::policy::restore_learned_exec_path(line) {
                    continue;
                }
            }
        }
        count += 1;
    }
    count
}

#[cfg(test)]
mod hunter_config_tests {
    //! `load_list` gave up in three ways and every one of them failed **open**:
    //! it threw away the whole file over one byte that is not UTF-8, it took a
    //! short read for the whole file, and it registered the half of a line that
    //! the 1 MiB cut left behind.
    //!
    //! hunter's policy lives in process-wide globals and its reset is not
    //! visible from here, so every test below uses a path prefix of its own and
    //! asks only about its own entries: the lists are additive and nothing a
    //! neighbouring test adds can make one of these pass or fail.

    use super::*;

    /// A line that is not UTF-8: a lone `0xff`, which is what a latin-1
    /// accented path looks like to `from_utf8`.
    const BAD: &[u8] = b"/usr/bin/caf\xff";

    fn bytes(lines: &[&[u8]]) -> alloc::vec::Vec<u8> {
        let mut v = alloc::vec::Vec::new();
        for l in lines {
            v.extend_from_slice(l);
            v.push(b'\n');
        }
        v
    }

    #[test]
    fn one_byte_that_is_not_utf8_no_longer_throws_away_the_whole_list() {
        // This is the one that matters: with `from_utf8` over the whole buffer
        // the deny list came out EMPTY, and the boot log said `blacklist=0`,
        // which reads as "none configured".
        let file = bytes(&[b"/a1/denied-one", BAD, b"/a1/denied-two"]);
        let added = register_entries(&file, false, "/etc/hunter/blacklist", List::Blacklist);
        assert_eq!(added, 2, "the two good lines, and only the bad one dropped");
        assert!(hunter::policy::is_exec_blacklisted("/a1/denied-one"));
        assert!(
            hunter::policy::is_exec_blacklisted("/a1/denied-two"),
            "the line AFTER the bad byte is the one that used to disappear"
        );
    }

    #[test]
    fn a_cut_file_drops_its_last_incomplete_line() {
        // `/a2/evilprog` cut to `/a2/evil` is not a shorter path, it is a
        // different one: the real program ends up unlisted and a program that
        // does not exist gets denied instead.
        let mut file = bytes(&[b"/a2/whole"]);
        file.extend_from_slice(b"/a2/evil");
        let added = register_entries(&file, true, "/etc/hunter/blacklist", List::Blacklist);
        assert_eq!(added, 1);
        assert!(hunter::policy::is_exec_blacklisted("/a2/whole"));
        assert!(
            !hunter::policy::is_exec_blacklisted("/a2/evil"),
            "half a path was registered as an entry of its own"
        );
    }

    #[test]
    fn a_cut_that_lands_after_a_slash_does_not_become_a_directory_prefix() {
        // The worst shape of the same cut, and it is the whitelist that pays:
        // `/a3/bin/tool` cut to `/a3/` ends with a slash, so it used to be read
        // as a directory prefix and trusted the entire tree.
        let mut file = bytes(&[b"/a3/kept"]);
        file.extend_from_slice(b"/a3/");
        assert_eq!(
            register_entries(&file, true, "/etc/hunter/whitelist", List::Whitelist),
            1
        );
        assert!(hunter::policy::is_exec_listed("/a3/kept"));
        assert!(
            !hunter::policy::is_exec_listed("/a3/anything-at-all"),
            "the cut turned one entry into trust for a whole directory"
        );
    }

    #[test]
    fn a_whole_file_is_not_treated_as_cut_and_keeps_its_last_line() {
        // `cut` is about the bytes, not about the file: a file that ends in a
        // newline has no half line whatever the caller says, and one that is
        // not cut keeps its last line even without a terminator.
        let ending_in_newline = bytes(&[b"/a4/first", b"/a4/last"]);
        assert_eq!(
            register_entries(
                &ending_in_newline,
                true,
                "/etc/hunter/blacklist",
                List::Blacklist
            ),
            2,
            "a trailing newline means nothing was cut in half"
        );
        assert!(hunter::policy::is_exec_blacklisted("/a4/last"));

        let no_terminator = alloc::vec::Vec::from(&b"/a5/only"[..]);
        assert_eq!(
            register_entries(
                &no_terminator,
                false,
                "/etc/hunter/blacklist",
                List::Blacklist
            ),
            1
        );
        assert!(hunter::policy::is_exec_blacklisted("/a5/only"));
    }

    #[test]
    fn comments_blank_lines_and_prefixes_still_read_the_same() {
        let file = bytes(&[
            b"# a comment",
            b"",
            b"   ",
            b"  /a6/spaced  ",
            b"/a6/tree/",
            b"\t# indented comment",
        ]);
        assert_eq!(
            register_entries(&file, false, "/etc/hunter/whitelist", List::Whitelist),
            2
        );
        assert!(hunter::policy::is_exec_listed("/a6/spaced"));
        assert!(hunter::policy::is_exec_listed("/a6/tree/anything"));
        assert!(!hunter::policy::is_exec_listed("/a6/a-comment"));
    }

    #[test]
    fn the_learned_file_restores_programs_as_learned_and_nothing_more() {
        hunter::policy::add_blacklisted_exec_path(String::from("/a7/denied-since"));
        let file = bytes(&[
            b"# written by hunterd",
            b"/a7/editor",
            b"/a7/whole-tree/",
            b"/a7/denied-since",
            b"/tmp/a7-dropper",
        ]);
        assert_eq!(
            register_entries(&file, false, LEARNED_FILE, List::Learned),
            1,
            "only the plain program comes back"
        );
        assert!(hunter::policy::learned_exec_paths().contains(&String::from("/a7/editor")));
        assert!(
            !hunter::policy::is_exec_listed("/a7/whole-tree/anything"),
            "learning never learns a directory, so the file cannot trust one"
        );
        assert!(!hunter::policy::is_exec_listed("/a7/denied-since"));
        assert!(!hunter::policy::is_exec_listed("/tmp/a7-dropper"));
    }

    /// A root with `/etc/hunter/policy.conf` holding `text`. The filesystem
    /// is leaked: a ramfs inode only holds it weakly, and the lookup path asks
    /// for it.
    fn root_with_policy(text: &[u8]) -> Arc<dyn INode> {
        use rcore_fs::vfs::FileType;
        let root = leaked_root();
        let etc = root.create("etc", FileType::Dir, 0o755).unwrap();
        let dir = etc.create("hunter", FileType::Dir, 0o755).unwrap();
        let conf = dir.create("policy.conf", FileType::File, 0o644).unwrap();
        conf.write_at(0, text).unwrap();
        root
    }

    #[test]
    fn policy_conf_is_applied_at_boot() {
        // Tightening only, on paths of its own: the stance is global.
        let root = root_with_policy(b"# boot policy\ndeny /a9/boot-denied\n");
        load_policy(&root, POLICY_CONF);
        assert!(hunter::policy::is_exec_blacklisted("/a9/boot-denied"));
    }

    #[test]
    fn a_policy_conf_with_a_typo_applies_nothing() {
        // The first line is fine and would be applied by a line-at-a-time
        // reader; the second is a typo, and the whole file must be refused.
        let root = root_with_policy(b"deny /a10/never\nmode exec enforcing\n");
        load_policy(&root, POLICY_CONF);
        assert!(!hunter::policy::is_exec_blacklisted("/a10/never"));
    }

    fn leaked_root() -> Arc<dyn INode> {
        let fs = rcore_fs_ramfs::RamFS::new();
        let root = rcore_fs::vfs::FileSystem::root_inode(&*fs);
        core::mem::forget(fs);
        root
    }

    #[test]
    fn hashes_load_line_by_line_in_sha256sum_format() {
        use rcore_fs::vfs::FileType;
        let root = leaked_root();
        let etc = root.create("etc", FileType::Dir, 0o755).unwrap();
        let dir = etc.create("hunter", FileType::Dir, 0o755).unwrap();
        let file = dir.create("hashes", FileType::File, 0o644).unwrap();
        let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let text = alloc::format!("# pinned\n{abc}  /a11/one\nnot a line\n{abc} */a11/two\n");
        file.write_at(0, text.as_bytes()).unwrap();
        // Nothing in this crate's tests seals hunter, so the pins are taken.
        assert_eq!(
            load_hashes(&root, HASHES_FILE),
            2,
            "the bad line, and only it, skipped"
        );
        let d = hunter::integrity::Pin::parse(abc);
        assert_eq!(hunter::integrity::pinned("/a11/one"), d);
        assert_eq!(hunter::integrity::pinned("/a11/two"), d);
    }

    #[test]
    fn firewall_rules_load_line_by_line() {
        use hunter::firewall::{rule, Action, Direction};
        use rcore_fs::vfs::FileType;
        let root = leaked_root();
        let etc = root.create("etc", FileType::Dir, 0o755).unwrap();
        let dir = etc.create("hunter", FileType::Dir, 0o755).unwrap();
        let file = dir.create("firewall", FileType::File, 0o644).unwrap();
        file.write_at(
            0,
            b"# lunarhunter\nallow /a14/curl out\nfrobnicate /a14/x\ndeny /a14/My App\n",
        )
        .unwrap();
        assert_eq!(
            load_firewall(&root, FIREWALL_FILE),
            2,
            "the bad line skipped"
        );
        assert_eq!(rule("/a14/curl", Direction::Out), Some(Action::Allow));
        assert_eq!(rule("/a14/curl", Direction::In), None);
        assert_eq!(rule("/a14/My App", Direction::In), Some(Action::Deny));
    }

    #[test]
    fn boot_pins_load_line_by_line_and_skip_unknown_items() {
        use rcore_fs::vfs::FileType;
        let root = leaked_root();
        let etc = root.create("etc", FileType::Dir, 0o755).unwrap();
        let dir = etc.create("hunter", FileType::Dir, 0o755).unwrap();
        let file = dir.create("boot", FileType::File, 0o644).unwrap();
        let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let text = alloc::format!("# golden\n{abc}  rboot.conf\n{abc}  bootloader\n");
        file.write_at(0, text.as_bytes()).unwrap();
        assert_eq!(
            load_boot_pins(&root, BOOT_FILE),
            1,
            "an item hunter does not know is a typo, not a pin"
        );
        assert_eq!(
            hunter::boot::pinned("rboot.conf"),
            hunter::integrity::parse_hex(abc)
        );
    }

    #[test]
    fn signatures_load_from_the_file_and_from_every_feed() {
        use rcore_fs::vfs::FileType;
        let root = leaked_root();
        let etc = root.create("etc", FileType::Dir, 0o755).unwrap();
        let dir = etc.create("hunter", FileType::Dir, 0o755).unwrap();
        let own = dir.create("signatures", FileType::File, 0o644).unwrap();
        own.write_at(
            0,
            b"# local\nbytes:a12a12a12a12:Test.Local\nnot a signature\n",
        )
        .unwrap();
        let feeds = dir.create("signatures.d", FileType::Dir, 0o755).unwrap();
        let feed = feeds.create("bazaar", FileType::File, 0o644).unwrap();
        feed.write_at(0, b"bytes:a12a12a12a13:Test.Feed\n").unwrap();
        let n = load_signatures(&root, SIGNATURES_FILE);
        assert_eq!(n, 1, "the bad line, and only it, skipped");
        // A feed is all or nothing, and it is whole.
        assert_eq!(super::super::hunter_feeds::load_all(&root), 1);
        // Ask after its own two signatures, by their patterns, and not after a
        // delta on `stats()`: the signature database belongs to the process and
        // other tests add to it from other threads, so that delta counts
        // everybody's. `remove_signature` matches a pattern and says whether it
        // was there, which is the only question this test has.
        //
        // Taking them out again leaves the database as it was only because
        // these two patterns are THIS test's: nothing else in the tree writes
        // `a12a12a12a12` or `a12a12a12a13`. A test that reused one would both
        // satisfy this assertion without this test having loaded anything and
        // lose its own signature here, so they are reserved -- pick another.
        for line in [
            "bytes:a12a12a12a12:Test.Local",
            "bytes:a12a12a12a13:Test.Feed",
        ] {
            let sig = hunter::av::parse_signature(line)
                .expect("the test's own line parses")
                .expect("and it is a signature, not a comment");
            assert!(
                hunter::av::remove_signature(&sig),
                "loading did not put `{}` in the database",
                line
            );
        }
    }

    #[test]
    fn a_missing_policy_conf_is_not_an_error() {
        let root = leaked_root();
        load_policy(&root, POLICY_CONF);
    }

    /// An inode that answers every read with at most `chunk` bytes, which is
    /// what the old single `read_at` took for the whole file.
    struct ShortReader {
        content: alloc::vec::Vec<u8>,
        chunk: usize,
    }

    impl rcore_fs::vfs::INode for ShortReader {
        fn read_at(&self, offset: usize, buf: &mut [u8]) -> rcore_fs::vfs::Result<usize> {
            if offset >= self.content.len() {
                return Ok(0);
            }
            let len = (self.content.len() - offset).min(buf.len()).min(self.chunk);
            buf[..len].copy_from_slice(&self.content[offset..offset + len]);
            Ok(len)
        }
        fn write_at(&self, _offset: usize, _buf: &[u8]) -> rcore_fs::vfs::Result<usize> {
            Err(rcore_fs::vfs::FsError::NotSupported)
        }
        fn poll(&self) -> rcore_fs::vfs::Result<rcore_fs::vfs::PollStatus> {
            Err(rcore_fs::vfs::FsError::NotSupported)
        }
        fn metadata(&self) -> rcore_fs::vfs::Result<rcore_fs::vfs::Metadata> {
            Err(rcore_fs::vfs::FsError::NotSupported)
        }
        fn as_any_ref(&self) -> &dyn core::any::Any {
            self
        }
    }

    #[test]
    fn a_short_read_no_longer_loses_the_tail_of_the_file() {
        // Seven bytes at a time over a file of three entries: the old code kept
        // whatever the first read happened to give and dropped the rest.
        let content = bytes(&[b"/a7/one", b"/a7/two", b"/a7/three"]);
        let dev = ShortReader {
            content: content.clone(),
            chunk: 7,
        };
        let mut buf = alloc::vec::Vec::from(&[0u8][..]).repeat(content.len());
        assert_eq!(read_all(&dev, &mut buf), content.len());
        assert_eq!(buf, content);

        assert_eq!(
            register_entries(&buf, false, "/etc/hunter/blacklist", List::Blacklist),
            3
        );
        assert!(hunter::policy::is_exec_blacklisted("/a7/three"));
    }

    #[test]
    fn a_reader_that_stops_early_is_reported_as_short_and_not_as_whole() {
        // `read_all` answering less than the buffer is what tells `load_list`
        // the bytes are cut, so the half line at the end is dropped rather than
        // registered.
        let dev = ShortReader {
            content: alloc::vec::Vec::from(&b"/a8/kept\n/a8/half"[..]),
            chunk: 64,
        };
        let mut buf = [0u8; 40];
        let n = read_all(&dev, &mut buf);
        assert_eq!(n, 17, "the file is shorter than the buffer");
        assert!(n < buf.len(), "which is how the caller learns it is cut");
        assert_eq!(
            register_entries(&buf[..n], true, "/etc/hunter/blacklist", List::Blacklist),
            1
        );
        assert!(!hunter::policy::is_exec_blacklisted("/a8/half"));
    }
}
