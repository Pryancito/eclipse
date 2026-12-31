//! btrfs mount options, as Linux's `btrfs_parse_param` takes them and
//! `btrfs_show_options` prints them: a mount or a remount is read on top of
//! what the mount had, a word that names a btrfs option with a value that
//! means nothing is `EINVAL`, and `/proc/mounts` says what the mount is in
//! the canonical spelling (`compress` reads `compress=zlib:3`). Words that
//! are not btrfs's (`ro`, `noatime`, `x-...`) are left to the VFS.
//!
//! Of all of them the volume acts on `compress=` / `compress-force=`
//! (`btrfs::fs::compress`); the rest are kept and shown.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use btrfs::fs::compress::Compression;
use btrfs::structs::{COMPRESS_LZO, COMPRESS_ZLIB, COMPRESS_ZSTD};

use crate::error::{LxError, LxResult};

/// `BTRFS_DEFAULT_MAX_INLINE`.
const DEFAULT_MAX_INLINE: u64 = 2048;
/// `BTRFS_DEFAULT_COMMIT_INTERVAL`, seconds.
const DEFAULT_COMMIT: u32 = 30;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BtrfsOpts {
    pub degraded: bool,
    pub nodatasum: bool,
    pub nodatacow: bool,
    pub nobarrier: bool,
    pub max_inline: u64,
    pub thread_pool: Option<u32>,
    pub compress: Option<Compression>,
    pub ssd: bool,
    pub ssd_spread: bool,
    pub nossd: bool,
    pub notreelog: bool,
    pub nologreplay: bool,
    pub usebackuproot: bool,
    pub ignorebadroots: bool,
    pub ignoredatacsums: bool,
    pub ignoremetacsums: bool,
    pub ignoresuperflags: bool,
    pub flushoncommit: bool,
    pub discard_sync: bool,
    pub discard_async: bool,
    pub noacl: bool,
    pub nospace_cache: bool,
    /// `space_cache=v2` said in words: a volume without a free space tree
    /// gets one.
    pub space_cache_v2: bool,
    pub rescan_uuid_tree: bool,
    pub clear_cache: bool,
    pub user_subvol_rm_allowed: bool,
    pub enospc_debug: bool,
    pub autodefrag: bool,
    pub skip_balance: bool,
    pub metadata_ratio: u32,
    pub ref_verify: bool,
    pub fatal_panic: bool,
    pub commit: u32,
}

impl Default for BtrfsOpts {
    fn default() -> Self {
        BtrfsOpts {
            degraded: false,
            nodatasum: false,
            nodatacow: false,
            nobarrier: false,
            max_inline: DEFAULT_MAX_INLINE,
            thread_pool: None,
            compress: None,
            ssd: false,
            ssd_spread: false,
            nossd: false,
            notreelog: false,
            nologreplay: false,
            usebackuproot: false,
            ignorebadroots: false,
            ignoredatacsums: false,
            ignoremetacsums: false,
            ignoresuperflags: false,
            flushoncommit: false,
            discard_sync: false,
            discard_async: false,
            noacl: false,
            nospace_cache: false,
            space_cache_v2: false,
            rescan_uuid_tree: false,
            clear_cache: false,
            user_subvol_rm_allowed: false,
            enospc_debug: false,
            autodefrag: false,
            skip_balance: false,
            metadata_ratio: 0,
            ref_verify: false,
            fatal_panic: false,
            commit: DEFAULT_COMMIT,
        }
    }
}

/// `compress=` / `compress-force=` with `v` after it (`None`: the word
/// alone, which is zlib). `Ok(None)` is `no`/`none`: off.
fn parse_compress(v: Option<&str>, force: bool) -> LxResult<Option<Compression>> {
    let v = v.unwrap_or("zlib");
    if v == "no" || v == "none" {
        return Ok(None);
    }
    let (name, level) = match v.split_once(':') {
        Some((n, l)) => (n, Some(l)),
        None => (v, None),
    };
    let (kind, default, max) = match name {
        "zlib" => (COMPRESS_ZLIB, 3, 9),
        "lzo" => (COMPRESS_LZO, 0, 0),
        "zstd" => (COMPRESS_ZSTD, 3, 15),
        _ => return Err(LxError::EINVAL),
    };
    let level = match level {
        None => default,
        Some(l) => {
            let n: i64 = l.parse().map_err(|_| LxError::EINVAL)?;
            // Out of range is the nearest one (`btrfs_compress_set_level`),
            // 0 the default; lzo has none.
            match n {
                _ if max == 0 => 0,
                n if n <= 0 => default,
                n => n.min(max) as u8,
            }
        }
    };
    Ok(Some(Compression { kind, level, force }))
}

fn number<T: core::str::FromStr>(v: Option<&str>) -> LxResult<T> {
    v.ok_or(LxError::EINVAL)?
        .trim()
        .parse()
        .map_err(|_| LxError::EINVAL)
}

/// A size as `memparse` reads it: digits and an optional k/m/g.
fn size(v: Option<&str>) -> LxResult<u64> {
    let v = v.ok_or(LxError::EINVAL)?.trim();
    let (digits, shift) = match v.as_bytes().last() {
        Some(b'k' | b'K') => (&v[..v.len() - 1], 10),
        Some(b'm' | b'M') => (&v[..v.len() - 1], 20),
        Some(b'g' | b'G') => (&v[..v.len() - 1], 30),
        _ => (v, 0),
    };
    let n: u64 = digits.parse().map_err(|_| LxError::EINVAL)?;
    Ok(n << shift)
}

impl BtrfsOpts {
    /// `data`'s words read on top of `self` (a remount) or of the defaults
    /// (a mount), `read_only` being what the mount will be. Returns the
    /// words that are not btrfs's, for the VFS.
    pub(crate) fn apply(&mut self, data: &str, read_only: bool) -> LxResult<Vec<String>> {
        let mut rest = Vec::new();
        let mut next = self.clone();
        // One-shot options are not carried over by a remount.
        next.clear_cache = false;
        for word in data.split(',').map(str::trim).filter(|w| !w.is_empty()) {
            let (key, val) = match word.split_once('=') {
                Some((k, v)) => (k, Some(v)),
                None => (word, None),
            };
            let o = &mut next;
            match key {
                "degraded" => o.degraded = true,
                "nodatasum" => o.nodatasum = true,
                "datasum" => {
                    o.nodatasum = false;
                    o.nodatacow = false;
                }
                "nodatacow" => {
                    o.compress = None;
                    o.nodatacow = true;
                    o.nodatasum = true;
                }
                "datacow" => o.nodatacow = false,
                "compress" | "compress-force" => {
                    o.compress = parse_compress(val, key == "compress-force")?;
                    if o.compress.is_some() {
                        o.nodatacow = false;
                        o.nodatasum = false;
                    }
                }
                "barrier" => o.nobarrier = false,
                "nobarrier" => o.nobarrier = true,
                "max_inline" => o.max_inline = size(val)?,
                "thread_pool" => {
                    let n: u32 = number(val)?;
                    if n == 0 {
                        return Err(LxError::EINVAL);
                    }
                    o.thread_pool = Some(n);
                }
                "ssd" => {
                    o.ssd = true;
                    o.nossd = false;
                }
                "ssd_spread" => {
                    o.ssd = true;
                    o.ssd_spread = true;
                    o.nossd = false;
                }
                "nossd" => {
                    o.nossd = true;
                    o.ssd = false;
                    o.ssd_spread = false;
                }
                "nossd_spread" => o.ssd_spread = false,
                "acl" => o.noacl = false,
                "noacl" => o.noacl = true,
                "treelog" => o.notreelog = false,
                "notreelog" => o.notreelog = true,
                "nologreplay" | "norecovery" => o.nologreplay = true,
                "usebackuproot" | "recovery" => o.usebackuproot = true,
                "rescue" => {
                    for r in val.ok_or(LxError::EINVAL)?.split(':') {
                        match r {
                            "nologreplay" => o.nologreplay = true,
                            "usebackuproot" => o.usebackuproot = true,
                            "ignorebadroots" | "ibadroots" => o.ignorebadroots = true,
                            "ignoredatacsums" | "idatacsums" => o.ignoredatacsums = true,
                            "ignoremetacsums" | "imetacsums" => o.ignoremetacsums = true,
                            "ignoresuperflags" | "isuperflags" => o.ignoresuperflags = true,
                            "all" => {
                                o.nologreplay = true;
                                o.ignorebadroots = true;
                                o.ignoredatacsums = true;
                                o.ignoremetacsums = true;
                                o.ignoresuperflags = true;
                            }
                            _ => return Err(LxError::EINVAL),
                        }
                    }
                }
                "flushoncommit" => o.flushoncommit = true,
                "noflushoncommit" => o.flushoncommit = false,
                "discard" => match val {
                    None | Some("sync") => {
                        o.discard_sync = true;
                        o.discard_async = false;
                    }
                    Some("async") => {
                        o.discard_async = true;
                        o.discard_sync = false;
                    }
                    _ => return Err(LxError::EINVAL),
                },
                "nodiscard" => {
                    o.discard_sync = false;
                    o.discard_async = false;
                }
                "space_cache" => match val {
                    None | Some("v1") => {
                        o.nospace_cache = false;
                        o.space_cache_v2 = false;
                    }
                    Some("v2") => {
                        o.nospace_cache = false;
                        o.space_cache_v2 = true;
                    }
                    _ => return Err(LxError::EINVAL),
                },
                "nospace_cache" => {
                    o.nospace_cache = true;
                    o.space_cache_v2 = false;
                }
                "rescan_uuid_tree" => o.rescan_uuid_tree = true,
                "clear_cache" => o.clear_cache = true,
                "user_subvol_rm_allowed" => o.user_subvol_rm_allowed = true,
                "enospc_debug" => o.enospc_debug = true,
                "noenospc_debug" => o.enospc_debug = false,
                "autodefrag" => o.autodefrag = true,
                "noautodefrag" => o.autodefrag = false,
                "skip_balance" => o.skip_balance = true,
                "metadata_ratio" => o.metadata_ratio = number(val)?,
                "ref_verify" => o.ref_verify = true,
                "fatal_errors" => match val {
                    Some("panic") => o.fatal_panic = true,
                    Some("bug") => o.fatal_panic = false,
                    _ => return Err(LxError::EINVAL),
                },
                "commit" => {
                    let n: u32 = number(val)?;
                    o.commit = if n == 0 { DEFAULT_COMMIT } else { n };
                }
                // Only in a kernel built for debugging (`CONFIG_BTRFS_DEBUG`).
                "fragment" => return Err(LxError::EINVAL),
                // Read by the mount itself (`btrfs_subvol_mount`, the devices).
                "subvol" | "subvolid" | "subvolrootid" | "device" => rest.push(word.to_string()),
                _ => rest.push(word.to_string()),
            }
        }
        // The rescue options only on a read-only mount.
        let rescue = next.nologreplay
            || next.ignorebadroots
            || next.ignoredatacsums
            || next.ignoremetacsums
            || next.ignoresuperflags;
        if rescue && !read_only {
            return Err(LxError::EINVAL);
        }
        *self = next;
        Ok(rest)
    }

    /// What `btrfs_show_options` prints, in its order, without the
    /// subvolume (the caller's).
    pub(crate) fn show(&self) -> String {
        let mut out: Vec<String> = Vec::new();
        let mut put = |s: &str| out.push(s.to_string());
        if self.degraded {
            put("degraded");
        }
        if self.nodatasum {
            put("nodatasum");
        }
        if self.nodatacow {
            put("nodatacow");
        }
        if self.nobarrier {
            put("nobarrier");
        }
        if self.max_inline != DEFAULT_MAX_INLINE {
            put(&format!("max_inline={}", self.max_inline));
        }
        if let Some(n) = self.thread_pool {
            put(&format!("thread_pool={}", n));
        }
        if let Some(c) = self.compress {
            let word = if c.force {
                "compress-force"
            } else {
                "compress"
            };
            put(&match c.kind {
                COMPRESS_LZO => format!("{}=lzo", word),
                COMPRESS_ZSTD => format!("{}=zstd:{}", word, c.level),
                _ => format!("{}=zlib:{}", word, c.level),
            });
        }
        if self.nossd {
            put("nossd");
        }
        if self.ssd_spread {
            put("ssd_spread");
        } else if self.ssd {
            put("ssd");
        }
        if self.notreelog {
            put("notreelog");
        }
        let mut rescue: Vec<&str> = Vec::new();
        for (on, name) in [
            (self.nologreplay, "nologreplay"),
            (self.usebackuproot, "usebackuproot"),
            (self.ignorebadroots, "ignorebadroots"),
            (self.ignoredatacsums, "ignoredatacsums"),
            (self.ignoremetacsums, "ignoremetacsums"),
            (self.ignoresuperflags, "ignoresuperflags"),
        ] {
            if on {
                rescue.push(name);
            }
        }
        if !rescue.is_empty() {
            put(&format!("rescue={}", rescue.join(":")));
        }
        if self.flushoncommit {
            put("flushoncommit");
        }
        if self.discard_sync {
            put("discard");
        }
        if self.discard_async {
            put("discard=async");
        }
        if self.noacl {
            put("noacl");
        }
        put(if self.nospace_cache {
            "nospace_cache"
        } else {
            "space_cache=v2"
        });
        for (on, name) in [
            (self.rescan_uuid_tree, "rescan_uuid_tree"),
            (self.clear_cache, "clear_cache"),
            (self.user_subvol_rm_allowed, "user_subvol_rm_allowed"),
            (self.enospc_debug, "enospc_debug"),
            (self.autodefrag, "autodefrag"),
            (self.skip_balance, "skip_balance"),
        ] {
            if on {
                put(name);
            }
        }
        if self.metadata_ratio != 0 {
            put(&format!("metadata_ratio={}", self.metadata_ratio));
        }
        if self.ref_verify {
            put("ref_verify");
        }
        if self.fatal_panic {
            put("fatal_errors=panic");
        }
        if self.commit != DEFAULT_COMMIT {
            put(&format!("commit={}", self.commit));
        }
        out.join(",")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(data: &str) -> String {
        let mut o = BtrfsOpts::default();
        o.apply(data, false).unwrap();
        o.show()
    }

    #[test]
    fn canonical_words_as_btrfs_220_reads_them() {
        assert_eq!(shown("compress"), "compress=zlib:3,space_cache=v2");
        assert_eq!(shown("compress=zlib:20"), "compress=zlib:9,space_cache=v2");
        assert_eq!(shown("compress=zstd:16"), "compress=zstd:15,space_cache=v2");
        assert_eq!(
            shown("compress-force=lzo"),
            "compress-force=lzo,space_cache=v2"
        );
        assert_eq!(shown("compress=no"), "space_cache=v2");
        assert_eq!(shown("nodatacow"), "nodatasum,nodatacow,space_cache=v2");
        assert_eq!(shown("nodatacow,datasum"), "space_cache=v2");
        assert_eq!(
            shown("compress-force,nodatacow"),
            "nodatasum,nodatacow,space_cache=v2"
        );
        assert_eq!(shown("commit=0"), "space_cache=v2");
        assert_eq!(shown("max_inline=2048"), "space_cache=v2");
        assert_eq!(shown("ssd_spread"), "ssd_spread,space_cache=v2");
        assert_eq!(shown("discard=sync"), "discard,space_cache=v2");
        assert_eq!(shown("acl,barrier"), "space_cache=v2");
        for bad in [
            "compress=invalid",
            "commit=-10",
            "thread_pool=0",
            "fatal_errors=pani",
            "discard=x",
            "fragment=all",
            "rescue=invalid",
        ] {
            assert!(BtrfsOpts::default().apply(bad, false).is_err(), "{}", bad);
        }
        assert!(BtrfsOpts::default()
            .apply("rescue=nologreplay", false)
            .is_err());
        let mut o = BtrfsOpts::default();
        o.apply("rescue=nologreplay", true).unwrap();
        assert_eq!(o.show(), "rescue=nologreplay,space_cache=v2");
    }

    #[test]
    fn a_remount_reads_on_top_and_a_bad_word_changes_nothing() {
        let mut o = BtrfsOpts::default();
        o.apply("compress,autodefrag,clear_cache", false).unwrap();
        o.apply("compress=lzo", false).unwrap();
        assert_eq!(o.show(), "compress=lzo,space_cache=v2,autodefrag");
        let before = o.clone();
        assert!(o.apply("noautodefrag,compress=bad", false).is_err());
        assert_eq!(o, before);
    }
}

/// What the mount of `fs` (a btrfs, seen at the subvolume it shows) puts
/// in its line after the VFS words: the words that are not btrfs's, the
/// options as `btrfs_show_options` prints them, and the subvolume. The
/// volume takes the options' compression on the way.
pub(crate) fn line_words(
    fs: &alloc::sync::Arc<dyn rcore_fs::vfs::FileSystem>,
    opts: &BtrfsOpts,
    rest: &[String],
) -> String {
    let mut words: Vec<String> = rest
        .iter()
        .filter(|w| {
            let k = w.split('=').next().unwrap_or("");
            !matches!(k, "subvol" | "subvolid" | "subvolrootid")
        })
        .cloned()
        .collect();
    let shown = opts.show();
    if !shown.is_empty() {
        words.push(shown);
    }
    if let Some((b, root)) = super::btrfs_mount::btrfs_of(&fs.root_inode()) {
        let mut v = b.locked();
        v.set_compression(opts.compress);
        let id = btrfs::ino_root(root);
        if let Ok(path) = v.subvol_path(id) {
            words.push(format!("subvolid={},subvol={}", id, path));
        }
    }
    words.join(",")
}

/// What a first mount's options ask of the volume's free space tree
/// (`Btrfs::set_space_cache`): `EINVAL` for `nospace_cache` on one that has
/// it (btrfs/342).
pub(crate) fn apply_space_cache(
    fs: &alloc::sync::Arc<dyn rcore_fs::vfs::FileSystem>,
    opts: &BtrfsOpts,
) -> LxResult<()> {
    let Some((b, _)) = super::btrfs_mount::btrfs_of(&fs.root_inode()) else {
        return Ok(());
    };
    let mut v = b.locked();
    match v.set_space_cache(opts.space_cache_v2, opts.nospace_cache, opts.clear_cache) {
        Ok(()) => Ok(()),
        Err(btrfs::Error::Invalid) => Err(LxError::EINVAL),
        Err(_) => Err(LxError::EIO),
    }
}

/// The btrfs options a mount line says (what [`BtrfsOpts::show`] wrote
/// there), for a remount to read its words on top of.
pub(crate) fn from_line(line: &str) -> BtrfsOpts {
    let mut o = BtrfsOpts::default();
    let words: Vec<&str> = line
        .split(',')
        .filter(|w| {
            let k = w.split('=').next().unwrap_or("");
            !matches!(k, "subvol" | "subvolid" | "clear_cache")
        })
        .collect();
    // What the line says was taken once; read it as a read-only mount
    // would (the rescue words), and leave the VFS's words aside.
    let _ = o.apply(&words.join(","), true);
    o
}
