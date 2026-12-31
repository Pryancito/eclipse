//! The options of an overlay mount (`ovl_parse_param`).

use alloc::string::String;
use alloc::vec::Vec;

/// The most lower and data layers one overlay takes.
pub const OVL_MAX_STACK: usize = 500;

/// `redirect_dir=`: whether a renamed directory with lower contents says
/// where they are (`trusted.overlay.redirect`), and whether such a mark is
/// followed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Redirect {
    /// Not made; followed (the default of a kernel that always follows).
    #[default]
    Off,
    /// Not made; followed.
    Follow,
    /// Not made, not followed.
    NoFollow,
    /// Made and followed.
    On,
}

impl Redirect {
    pub fn makes(self) -> bool {
        self == Redirect::On
    }

    pub fn follows(self) -> bool {
        self != Redirect::NoFollow
    }
}

/// `uuid=` (`ovl_parse_param_uuid`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Uuid {
    /// None, and no file handles carry one.
    Off,
    /// None: the overlay is known by its upper filesystem's identity.
    Null,
    /// Its own, kept in the upper root (`trusted.overlay.uuid`) when an
    /// overlay is new, and taken from there after.
    #[default]
    Auto,
    /// Its own, made and kept if the upper root has none yet.
    On,
}

/// `xino=` (`ovl_parse_param`): whether the numbers of layers on other
/// filesystems are put in the overlay's own space.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Xino {
    /// No (the default of a kernel built without `OVERLAY_FS_XINO_AUTO`).
    #[default]
    Off,
    /// Yes while the numbers fit.
    Auto,
    /// Yes.
    On,
}

/// What an overlay mount asks for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OvlOptions {
    /// The lower layers, topmost first.
    pub lowers: Vec<String>,
    pub upper: Option<String>,
    pub work: Option<String>,
    /// `userxattr`: the overlay's own attributes are `user.overlay.*`.
    pub userxattr: bool,
    /// `datadir+`: data-only layers, below the lower ones. Only a metacopy
    /// redirect reaches into one, and this overlay copies whole files and
    /// writes no redirects, so nothing is ever looked up there: they are
    /// checked as layers and kept out of the merge.
    pub data: Vec<String>,
    /// `metacopy=on`.
    pub metacopy: bool,
    /// `index=on`. Hard links are not kept across a copy-up here, so what
    /// it changes is only what it refuses: lower layers of one filesystem
    /// idmapped in different ways (`ovl_get_layers`).
    pub index: bool,
    /// `nfs_export=on`: its objects can be found again by file handle
    /// (it needs, and so turns on, `index`).
    pub nfs_export: bool,
    /// `redirect_dir=`.
    pub redirect: Redirect,
    /// `xino=`.
    pub xino: Xino,
    /// `uuid=`: what the overlay's own identity (its `f_fsid`) is.
    pub uuid: Uuid,
    /// The effective capabilities `override_creds` recorded, when the mount
    /// API hands them over as `override_creds=<hex>` (the credentials of
    /// the `fsconfig` caller); without, the mounter's own.
    pub creds_caps: Option<u64>,
}

/// The options split at the commas that are not escaped (`\,`).
fn split_unescaped(data: &str, sep: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = data.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                // An escape is kept for the next split, which takes it out.
                cur.push('\\');
                cur.push(next);
            }
            continue;
        }
        if c == sep {
            out.push(core::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    out.push(cur);
    out
}

/// `\x` is `x`.
fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// `s` with `\,` taken for `,` and every other character as it is.
fn unescape_commas(s: &str) -> String {
    s.replace("\\,", ",")
}

/// Parse `data`: `EINVAL` (as `None`) for an option overlayfs does not
/// know, a layer named by an empty string, or no lower layer.
pub fn parse(data: &str) -> Option<OvlOptions> {
    let mut o = OvlOptions::default();
    // `ovl_parse_param_lowerdir`: `lowerdir=` and the appending forms do
    // not mix, and no `lowerdir+=` comes after a `datadir+=`.
    let (mut legacy, mut appended, mut data_seen) = (false, false, false);
    let mut index_off = false;
    for opt in split_unescaped(data, ',') {
        if opt.is_empty() {
            continue;
        }
        let (key, value) = match opt.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (opt.as_str(), None),
        };
        match (key, value) {
            ("lowerdir", Some(_)) if appended => return None,
            ("lowerdir", Some(v)) => {
                legacy = true;
                // `lowerdir=` replaces what was named before; after a `::`
                // come data-only layers, each after its own `::`
                // (`ovl_parse_param_split_lowerdirs`).
                o.lowers.clear();
                o.data.clear();
                let parts = split_unescaped(v, ':');
                let (mut in_data, mut after_gap) = (false, false);
                for (i, l) in parts.iter().enumerate() {
                    if l.is_empty() {
                        // A gap needs a layer on each side, and only one.
                        if i == 0 || i + 1 == parts.len() || after_gap {
                            return None;
                        }
                        in_data = true;
                        after_gap = true;
                        continue;
                    }
                    if in_data && !after_gap {
                        return None;
                    }
                    after_gap = false;
                    match in_data {
                        false => o.lowers.push(unescape(l)),
                        true => o.data.push(unescape(l)),
                    }
                }
            }
            // One path each, as given: only a `\,` is taken for a comma
            // (`ovl_parse_param_lowerdir` does not split or unescape it).
            ("lowerdir+" | "datadir+", Some(_)) if legacy => return None,
            ("lowerdir+", Some(_)) if data_seen => return None,
            ("datadir+", Some(_)) if o.lowers.is_empty() => return None,
            ("lowerdir+", Some(v)) if !v.is_empty() => {
                appended = true;
                o.lowers.push(unescape_commas(v));
            }
            ("datadir+", Some(v)) if !v.is_empty() => {
                appended = true;
                data_seen = true;
                o.data.push(unescape_commas(v));
            }
            ("upperdir", Some(v)) if !v.is_empty() => o.upper = Some(unescape(v)),
            ("workdir", Some(v)) if !v.is_empty() => o.work = Some(unescape(v)),
            ("userxattr", None) => o.userxattr = true,
            ("metacopy", Some("on")) => o.metacopy = true,
            ("redirect_dir", Some(v)) => {
                o.redirect = match v {
                    "on" => Redirect::On,
                    "follow" => Redirect::Follow,
                    "nofollow" => Redirect::NoFollow,
                    "off" => Redirect::Off,
                    _ => return None,
                }
            }
            ("uuid", Some(v)) => {
                o.uuid = match v {
                    "on" => Uuid::On,
                    "off" => Uuid::Off,
                    "null" => Uuid::Null,
                    "auto" => Uuid::Auto,
                    _ => return None,
                }
            }
            ("xino", Some("off")) => o.xino = Xino::Off,
            ("xino", Some("auto")) => o.xino = Xino::Auto,
            ("xino", Some("on")) => o.xino = Xino::On,
            ("index", Some("on")) => o.index = true,
            ("index", Some("off")) => {
                o.index = false;
                index_off = true;
            }
            ("nfs_export", Some("on")) => o.nfs_export = true,
            ("nfs_export", Some("off")) => o.nfs_export = false,
            ("override_creds", Some(v)) => {
                o.creds_caps = Some(u64::from_str_radix(v, 16).ok()?);
            }
            // Accepted, and what this overlay does anyway or does not
            // need: there is no index and no NFS export; with metacopy on,
            // a copy-up still copies the data along with the metadata.
            ("metacopy", Some("off"))
            | ("override_creds", None)
            | ("nooverride_creds", None)
            | ("verity", Some("off"))
            | ("default_permissions", None)
            | ("volatile", None)
            | ("rw", None)
            | ("ro", None) => {}
            _ => return None,
        }
    }
    // `ovl_fs_params_verify`: NFS export goes with an index, and not with
    // metacopy.
    if o.nfs_export && (index_off || o.metacopy) {
        return None;
    }
    o.index |= o.nfs_export;
    // `OVL_MAX_STACK`: lower and data layers together.
    if o.lowers.is_empty() || o.lowers.len() + o.data.len() > OVL_MAX_STACK {
        return None;
    }
    Some(o)
}

#[cfg(test)]
mod comma_tests {
    use super::*;

    #[test]
    fn an_escaped_comma_stays_in_the_lower_path() {
        let o = parse("upperdir=/b/u,workdir=/b/w,lowerdir=/b/lower3\\,with\\,\\,commas").unwrap();
        assert_eq!(o.lowers, ["/b/lower3,with,,commas"]);
    }
}
