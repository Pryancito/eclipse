//! `/etc/pam.d/common-*` and `/var/lib/pam` for the apt rootfs.
//!
//! The rootfs gets its Ubuntu packages with `dpkg-deb -x`, so no postinst
//! runs. libpam-runtime's postinst is what writes `/etc/pam.d/common-auth`,
//! `common-account`, `common-password`, `common-session` and
//! `common-session-noninteractive` (`pam-auth-update --package`), and dpkg's
//! status still lists the package as installed. Every service file Ubuntu
//! ships (`polkit-1`, `sudo`, `su`, `login`...) starts with
//! `@include common-auth`; libpam answers a missing include with PAM_ABORT
//! from `pam_start()`. On real hardware `pkexec` (game-data-packager
//! installing its .deb) died with `pam_start() failed: Critical error -
//! immediate abort` for exactly that.
//!
//! The files here are what `pam-auth-update --package --force` writes with
//! only libpam-runtime's own `unix` profile, byte for byte, together with its
//! state under `/var/lib/pam`: a later `pam-auth-update` in the guest (the
//! postinst of libpam-systemd, say) then sees no local changes and merges its
//! profile in as on Ubuntu. `/var/lib/pam` must exist anyway:
//! `pam-auth-update` writes `/var/lib/pam/seen` before it creates that
//! directory and dies with ENOENT when it is missing.

use std::fs;
use std::path::Path;

/// `/etc/pam.d/<name>` files pam-auth-update writes for the `unix` profile.
pub(super) const COMMON: &[(&str, &str)] = &[
    ("common-auth", include_str!("pam/etc-pam.d/common-auth")),
    (
        "common-account",
        include_str!("pam/etc-pam.d/common-account"),
    ),
    (
        "common-password",
        include_str!("pam/etc-pam.d/common-password"),
    ),
    (
        "common-session",
        include_str!("pam/etc-pam.d/common-session"),
    ),
    (
        "common-session-noninteractive",
        include_str!("pam/etc-pam.d/common-session-noninteractive"),
    ),
];

/// `/var/lib/pam/<name>`: pam-auth-update's record of what it wrote.
pub(super) const STATE: &[(&str, &str)] = &[
    ("auth", include_str!("pam/var-lib-pam/auth")),
    ("account", include_str!("pam/var-lib-pam/account")),
    ("password", include_str!("pam/var-lib-pam/password")),
    ("session", include_str!("pam/var-lib-pam/session")),
    (
        "session-noninteractive",
        include_str!("pam/var-lib-pam/session-noninteractive"),
    ),
    ("seen", include_str!("pam/var-lib-pam/seen")),
];

/// Write the `common-*` files that are missing, and pam-auth-update's state
/// when it wrote them. A file already there (the user's, or one a real
/// pam-auth-update wrote) is left alone, and so is the state that goes with
/// it. Returns how many `common-*` files were written.
pub(super) fn write_common(root: &Path) -> usize {
    let pam_d = root.join("etc/pam.d");
    let state = root.join("var/lib/pam");
    let _ = fs::create_dir_all(&pam_d);
    let _ = fs::create_dir_all(&state);
    let missing = COMMON
        .iter()
        .filter(|(name, _)| !pam_d.join(name).exists())
        .count();
    if missing == 0 {
        return 0;
    }
    // Only when every common-* was missing is the saved state ours to write:
    // a partial set came from somewhere else, and stale state would make
    // pam-auth-update merge against lines that are not in the files.
    let fresh = missing == COMMON.len();
    for (name, text) in COMMON {
        let path = pam_d.join(name);
        if path.exists() {
            continue;
        }
        if let Err(e) = fs::write(&path, text) {
            eprintln!("warning: pam: no pude escribir {}: {e}", path.display());
        }
    }
    if fresh {
        for (name, text) in STATE {
            let path = state.join(name);
            if let Err(e) = fs::write(&path, text) {
                eprintln!("warning: pam: no pude escribir {}: {e}", path.display());
            }
        }
    }
    missing
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("xtask-pam-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// The bug: an empty `/etc/pam.d` made every `@include common-auth`
    /// fail, and pam_start() aborted. After the build each include resolves.
    #[test]
    fn every_include_of_an_ubuntu_service_resolves() {
        let root = tmp("include");
        assert_eq!(write_common(&root), COMMON.len());
        // polkit-1 as Ubuntu ships it.
        for inc in [
            "common-auth",
            "common-account",
            "common-password",
            "common-session-noninteractive",
            "common-session",
        ] {
            assert!(root.join("etc/pam.d").join(inc).is_file(), "falta {inc}");
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// pam-auth-update writes /var/lib/pam/seen before it creates the
    /// directory: without it libpam-runtime's postinst dies in the guest.
    #[test]
    fn var_lib_pam_exists_with_the_state_of_the_files() {
        let root = tmp("state");
        write_common(&root);
        assert!(root.join("var/lib/pam").is_dir());
        assert_eq!(
            fs::read_to_string(root.join("var/lib/pam/seen")).unwrap(),
            "unix\n"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// A file the user (or a real pam-auth-update) wrote stays, and then the
    /// saved state is not ours to invent.
    #[test]
    fn existing_files_are_kept() {
        let root = tmp("keep");
        fs::create_dir_all(root.join("etc/pam.d")).unwrap();
        fs::write(root.join("etc/pam.d/common-auth"), "mine\n").unwrap();
        assert_eq!(write_common(&root), COMMON.len() - 1);
        assert_eq!(
            fs::read_to_string(root.join("etc/pam.d/common-auth")).unwrap(),
            "mine\n"
        );
        assert!(!root.join("var/lib/pam/seen").exists());
        assert_eq!(write_common(&root), 0);
        let _ = fs::remove_dir_all(&root);
    }

    /// Each file keeps the markers pam-auth-update needs to merge the next
    /// profile into it, and the primary block jumps over the pam_deny
    /// fallback: success of pam_unix lands on pam_permit.
    #[test]
    fn files_are_what_pam_auth_update_can_merge() {
        for (name, text) in COMMON {
            for marker in [
                "# here are the per-package modules (the \"Primary\" block)",
                "# here's the fallback if no module succeeds",
                "# and here are more per-package modules (the \"Additional\" block)",
                "# end of pam-auth-update config",
            ] {
                assert!(text.contains(marker), "{name} sin «{marker}»");
            }
            assert!(text.contains("pam_unix.so"), "{name} sin pam_unix");
            assert!(text.contains("pam_deny.so"), "{name} sin pam_deny");
        }
        let auth = COMMON[0].1;
        assert!(auth.contains("auth\t[success=1 default=ignore]\tpam_unix.so nullok\n"));
    }

    /// libpam-runtime must be extracted and /etc/pam.d must leave the
    /// staging root: either one missing and the image had no /etc/pam.d.
    #[test]
    fn the_bootstrap_brings_pam_runtime_and_merges_its_config() {
        let boot = super::super::BOOTSTRAP_PKGS;
        let trees = super::super::MERGE_TREES;
        for pkg in [
            "libpam0g",
            "libpam-modules",
            "libpam-modules-bin",
            "libpam-runtime",
        ] {
            assert!(boot.contains(&pkg), "falta {pkg} en BOOTSTRAP_PKGS");
        }
        for tree in ["etc/pam.d", "etc/security"] {
            assert!(trees.contains(&tree), "falta {tree} en MERGE_TREES");
        }
    }
}
