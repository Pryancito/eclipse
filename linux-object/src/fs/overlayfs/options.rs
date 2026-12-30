//! The options of an overlay mount (`ovl_parse_param`).

use alloc::string::String;
use alloc::vec::Vec;

/// The most lower and data layers one overlay takes.
pub const OVL_MAX_STACK: usize = 500;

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

/// Parse `data`: `EINVAL` (as `None`) for an option overlayfs does not
/// know, a layer named by an empty string, or no lower layer.
pub fn parse(data: &str) -> Option<OvlOptions> {
    let mut o = OvlOptions::default();
    for opt in split_unescaped(data, ',') {
        if opt.is_empty() {
            continue;
        }
        let (key, value) = match opt.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (opt.as_str(), None),
        };
        match (key, value) {
            ("lowerdir", Some(v)) => {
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
            ("lowerdir+", Some(v)) if !v.is_empty() => o.lowers.push(unescape(v)),
            ("datadir+", Some(v)) if !v.is_empty() => o.data.push(unescape(v)),
            ("upperdir", Some(v)) if !v.is_empty() => o.upper = Some(unescape(v)),
            ("workdir", Some(v)) if !v.is_empty() => o.work = Some(unescape(v)),
            ("userxattr", None) => o.userxattr = true,
            ("metacopy", Some("on")) => o.metacopy = true,
            ("index", Some("on")) => o.index = true,
            ("override_creds", Some(v)) => {
                o.creds_caps = Some(u64::from_str_radix(v, 16).ok()?);
            }
            // Accepted, and what this overlay does anyway or does not
            // need: there is no index and no NFS export; with metacopy on,
            // a copy-up still copies the data along with the metadata.
            ("redirect_dir", Some("off" | "nofollow" | "follow"))
            | ("index", Some("off"))
            | ("nfs_export", Some("off"))
            | ("metacopy", Some("off"))
            | ("override_creds", None)
            | ("nooverride_creds", None)
            | ("xino", Some("off" | "auto" | "on"))
            | ("uuid", Some("on" | "off" | "auto" | "null"))
            | ("verity", Some("off"))
            | ("default_permissions", None)
            | ("volatile", None)
            | ("rw", None)
            | ("ro", None) => {}
            _ => return None,
        }
    }
    // `OVL_MAX_STACK`: lower and data layers together.
    if o.lowers.is_empty() || o.lowers.len() + o.data.len() > OVL_MAX_STACK {
        return None;
    }
    Some(o)
}
