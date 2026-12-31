//! The XDG desktop portal, as the image ships it: the wrapper
//! `eclipse-init` runs and the service file that starts it.
//!
//! It lives apart from `linux/mod.rs` because that file is already most of a
//! thousand lines of shell quoted inside Rust, and because the portal is one
//! idea with two halves: nothing starts it but this service, and nothing in
//! the session trusts it until the stamp this wrapper manages exists.
//!
//! It also holds the cross-build of `tools/eclipse-dbusd`, because the portal
//! is the SECOND BINARY of the bus's own package: one cargo invocation
//! produces `eclipse-dbusd` and `eclipse-portald`, and what the two share is a
//! D-Bus marshaller.
//!
//! What the portal itself does is in `tools/eclipse-dbusd/src/portal.rs`.

use super::LinuxRootfs;
use crate::{commands::optional_status, PROJECT_DIR};
use os_xtask_utils::CommandExt;
use os_xtask_utils::Ext;
use std::fs;
use std::path::{Path, PathBuf};

impl LinuxRootfs {
    /// Cross-compile `tools/eclipse-dbusd` (Rust) as a static, non-PIE musl
    /// binary and return its path. Best-effort, like every other tool here: a
    /// failed build just means the image relies on Alpine's `dbus-daemon`.
    pub(super) fn eclipse_dbusd(&self) -> DbusTools {
        let dir = PROJECT_DIR.join("tools").join("eclipse-dbusd");
        let triple = self.musl_rust_triple();
        let out = dir.join("target").join(triple).join("release");
        let executable = out.join("eclipse-dbusd");
        // The portal is the second binary of the same package: it speaks
        // D-Bus, so it shares the marshaller and the client with the daemon
        // rather than carrying a copy.
        let portald = out.join("eclipse-portald");
        // The notification server is the third: `org.freedesktop.Notifications`,
        // shown as the bar's cards.
        let notifyd = out.join("eclipse-notifyd");
        // And `org.freedesktop.login1` is the fourth: the inhibitor locks
        // upowerd and a session manager ask the SYSTEM bus for.
        let logind = out.join("eclipse-logind");
        let newest_src = [
            "src/main.rs",
            "src/lib.rs",
            "src/bus.rs",
            "src/message.rs",
            "src/client.rs",
            "src/portal.rs",
            "src/open_uri.rs",
            "src/notify.rs",
            "src/login1.rs",
            "src/bin/eclipse-portald.rs",
            "src/bin/eclipse-notifyd.rs",
            "src/bin/eclipse-logind.rs",
            "Cargo.toml",
        ]
        .iter()
        .filter_map(|rel| fs::metadata(dir.join(rel)).ok()?.modified().ok())
        .max();
        // EVERY one has to be newer than the newest source: one missing or
        // stale is a rebuild, not a cache hit.
        let oldest_bin = [&executable, &portald, &notifyd, &logind]
            .iter()
            .map(|b| fs::metadata(b).ok()?.modified().ok())
            .collect::<Option<Vec<_>>>()
            .and_then(|v| v.into_iter().min());
        if let (Some(bin_mtime), Some(src_mtime)) = (oldest_bin, newest_src) {
            if bin_mtime >= src_mtime
                && self.cached_for_target(&executable)
                && self.cached_for_target(&portald)
                && self.cached_for_target(&notifyd)
                && self.cached_for_target(&logind)
            {
                return DbusTools {
                    dbusd: executable,
                    portald,
                    notifyd,
                    logind,
                };
            }
        }

        println!("Compiling eclipse-dbusd (Rust, {triple})...");
        let _ = optional_status(
            Ext::new("rustup").arg("target").arg("add").arg(triple),
            "install rustup so the musl target can be added",
        );
        let mut cargo = Ext::new("cargo");
        cargo
            .current_dir(&dir)
            .arg("build")
            .arg("--release")
            .arg("--target")
            .arg(triple);
        // Static non-PIE, plus the cross linker when the host's `cc` cannot
        // link this target at all: see `cross_build_env`.
        for (k, v) in self.cross_build_env() {
            cargo.env(k, v);
        }
        let status = cargo.status();
        if !status.success() {
            eprintln!("warning: eclipse-dbusd build failed; only dbus-daemon can serve the bus");
        }
        DbusTools {
            dbusd: executable,
            portald,
            notifyd,
            logind,
        }
    }
}

/// The four binaries one build of `tools/eclipse-dbusd` produces. A struct
/// rather than a tuple because they are told apart only by position
/// otherwise, and the day a fifth is added a swapped pair would install the
/// portal as the notification server without a single compiler error.
pub(super) struct DbusTools {
    pub dbusd: PathBuf,
    pub portald: PathBuf,
    pub notifyd: PathBuf,
    pub logind: PathBuf,
}

impl LinuxRootfs {
    /// Build `tools/eclipse-dbusd` and copy its four binaries into `bin`: the
    /// session bus, the file-chooser portal, the notification server and the
    /// login1 service. A missing one is said and skipped: each has a fallback
    /// or a wrapper that explains itself at boot.
    pub(super) fn install_dbus_tools(&self, bin: &Path) {
        let tools = self.eclipse_dbusd();
        for (built, name, missing) in [
            (
                tools.dbusd,
                "eclipse-dbusd",
                "the session bus needs the dbus package",
            ),
            (
                tools.portald,
                "eclipse-portald",
                "there will be no file-chooser portal",
            ),
            (
                tools.notifyd,
                "eclipse-notifyd",
                "programs' notifications go nowhere",
            ),
            (
                tools.logind,
                "eclipse-logind",
                "org.freedesktop.login1 is unowned and upowerd warns at every boot",
            ),
        ] {
            if !built.is_file() {
                eprintln!("warning: {name} not built; {missing}");
                continue;
            }
            let _ = os_xtask_utils::dir::rm(bin.join(name));
            if let Err(e) = fs::copy(&built, bin.join(name)) {
                eprintln!("warning: {name}: {e}");
            }
        }
    }
}

/// `/usr/local/bin/eclipse-portal`.
pub fn write_wrapper(localbin: &Path) {
    // The portal, in the foreground so eclipse-init supervises it. It is
    // Eclipse's own `eclipse-portald` unless Alpine's
    // `xdg-desktop-portal` is installed, which is the better portal and
    // wins: both take the same name on the bus, and `eclipse-portald`
    // stands aside by itself if it loses the race, but not starting it at
    // all is cheaper than a daemon that exits.
    fs::write(
        localbin.join("eclipse-portal"),
        b"#!/bin/sh\n\
          # Eclipse OS: XDG desktop portal for eclipse-init.\n\
          : \"${XDG_RUNTIME_DIR:=/run/user/0}\"; export XDG_RUNTIME_DIR\n\
          BUS=\"$XDG_RUNTIME_DIR/bus\"\n\
          : \"${DBUS_SESSION_BUS_ADDRESS:=unix:path=$BUS}\"\n\
          export DBUS_SESSION_BUS_ADDRESS\n\
          # The stamp says the portal is SERVING, and the session reads it\n\
          # to decide whether to set GTK_USE_PORTAL. A stale one from a\n\
          # previous run would advertise a portal that is not there, so it\n\
          # goes before the daemon is started, not after.\n\
          READY=\"$XDG_RUNTIME_DIR/eclipse-portal.ready\"\n\
          rm -f \"$READY\"\n\
          for d in /usr/libexec /usr/lib/xdg-desktop-portal /usr/lib; do\n\
          \x20 if [ -x \"$d/xdg-desktop-portal\" ]; then\n\
          \x20 \x20 echo \"eclipse-portal: $d/xdg-desktop-portal\" > /dev/console 2>/dev/null\n\
          \x20 \x20 exec \"$d/xdg-desktop-portal\" -r\n\
          \x20 fi\n\
          done\n\
          for d in /usr/local/bin /usr/bin /bin; do\n\
          \x20 if [ -x \"$d/eclipse-portald\" ]; then\n\
          \x20 \x20 echo \"eclipse-portal: $d/eclipse-portald on $DBUS_SESSION_BUS_ADDRESS\" > /dev/console 2>/dev/null\n\
          \x20 \x20 exec \"$d/eclipse-portald\" --ready=\"$READY\"\n\
          \x20 fi\n\
          done\n\
          MSG='eclipse-portal: no xdg-desktop-portal and no eclipse-portald\n\
          -- an application whose file dialog is a portal call will fall\n\
          back to its own. Rebuild the image so\n\
          /usr/local/bin/eclipse-portald is installed.'\n\
          echo \"$MSG\" > /dev/console 2>/dev/null || true\n\
          echo \"$MSG\" >&2\n\
          sleep 60\n\
          exit 127\n",
    )
    .unwrap();
}

/// `/usr/local/bin/eclipse-notify`.
pub fn write_notify_wrapper(localbin: &Path) {
    // The notification server, in the foreground so eclipse-init supervises
    // it. Wherever the image put the binary; it stands aside by itself when
    // another server (mako, dunst) already owns the name.
    fs::write(
        localbin.join("eclipse-notify"),
        b"#!/bin/sh\n\
          # Eclipse OS: notification server for eclipse-init.\n\
          : \"${XDG_RUNTIME_DIR:=/run/user/0}\"; export XDG_RUNTIME_DIR\n\
          : \"${DBUS_SESSION_BUS_ADDRESS:=unix:path=$XDG_RUNTIME_DIR/bus}\"\n\
          export DBUS_SESSION_BUS_ADDRESS\n\
          for d in /usr/local/bin /usr/bin /bin; do\n\
          \x20 if [ -x \"$d/eclipse-notifyd\" ]; then\n\
          \x20 \x20 echo \"eclipse-notify: $d/eclipse-notifyd on $DBUS_SESSION_BUS_ADDRESS\" > /dev/console 2>/dev/null\n\
          \x20 \x20 exec \"$d/eclipse-notifyd\"\n\
          \x20 fi\n\
          done\n\
          MSG='eclipse-notify: no eclipse-notifyd -- programs that send\n\
          notifications get no answer. Rebuild the image so\n\
          /usr/local/bin/eclipse-notifyd is installed.'\n\
          echo \"$MSG\" > /dev/console 2>/dev/null || true\n\
          echo \"$MSG\" >&2\n\
          sleep 60\n\
          exit 127\n",
    )
    .unwrap();
}

/// `/etc/eclipse/services/notify.service`.
pub fn write_notify_service(svc_dir: &Path) {
    // Like the portal: nothing without the bus, so `requires = dbus` and
    // `wait_socket`. Not tied to labwc: the cards are the bar's, but a program
    // that notifies under any session should get its answer rather than a
    // D-Bus error.
    fs::write(
        svc_dir.join("notify.service"),
        b"# Notification server (org.freedesktop.Notifications). See /usr/local/bin/eclipse-notify.\n\
          exec = /usr/local/bin/eclipse-notify\n\
          type = respawn\n\
          requires = dbus\n\
          wait_socket = /run/user/0/bus\n\
          log = /tmp/notify.log\n",
    )
    .unwrap();
}

/// `/usr/local/bin/eclipse-login1`.
pub fn write_login1_wrapper(localbin: &Path) {
    // The login1 service, in the foreground so eclipse-init supervises it. It
    // is the SYSTEM bus this one talks to, not the session bus: that is where
    // upowerd and polkitd live, and where the name has to appear for them to
    // find it. The address is libdbus's compiled-in default, the same one
    // `eclipse-dbus-system` binds.
    //
    // Nothing of Ubuntu's can take this name here (systemd-logind needs
    // systemd and elogind is not installed), so unlike the portal there is no
    // "prefer the distribution's" branch. `eclipse-logind` stands aside by
    // itself if it ever loses the race.
    fs::write(
        localbin.join("eclipse-login1"),
        b"#!/bin/sh\n\
          # Eclipse OS: org.freedesktop.login1 for eclipse-init.\n\
          BUS=/run/dbus/system_bus_socket\n\
          : \"${DBUS_SYSTEM_BUS_ADDRESS:=unix:path=$BUS}\"\n\
          export DBUS_SYSTEM_BUS_ADDRESS\n\
          for d in /usr/local/bin /usr/bin /bin; do\n\
          \x20 if [ -x \"$d/eclipse-logind\" ]; then\n\
          \x20 \x20 echo \"eclipse-login1: $d/eclipse-logind on unix:path=$BUS\" > /dev/console 2>/dev/null\n\
          \x20 \x20 exec \"$d/eclipse-logind\" --address=\"unix:path=$BUS\"\n\
          \x20 fi\n\
          done\n\
          MSG='eclipse-login1: no eclipse-logind -- nobody owns\n\
          org.freedesktop.login1, so upowerd cannot take an inhibitor lock and\n\
          a session manager cannot ask whether the machine may power off.\n\
          Rebuild the image so /usr/local/bin/eclipse-logind is installed.'\n\
          echo \"$MSG\" > /dev/console 2>/dev/null || true\n\
          echo \"$MSG\" >&2\n\
          sleep 60\n\
          exit 127\n",
    )
    .unwrap();
}

/// `/etc/eclipse/services/login1.service`.
pub fn write_login1_service(svc_dir: &Path) {
    // The SYSTEM bus, not the session one, so `requires = dbus-system` and
    // the socket it waits on is that bus's. Without the wait the service is
    // respawned in a loop for as long as the bus is still binding.
    //
    // Not desktop-restricted: `upowerd` is activated by anything that asks
    // UPower a question, and on the minimal image that is still better
    // answered than warned about.
    fs::write(
        svc_dir.join("login1.service"),
        b"# org.freedesktop.login1 (inhibitor locks). See /usr/local/bin/eclipse-login1.
          exec = /usr/local/bin/eclipse-login1
          type = respawn
          requires = dbus-system
          wait_socket = /run/dbus/system_bus_socket
          log = /tmp/login1.log
",
    )
    .unwrap();
}

/// The two files `dbus-daemon --system` reads about this name: the policy
/// that lets it be owned and called, and the activation entry.
///
/// The POLICY is not optional. `dbus-daemon`'s own `system.conf` carries
/// `<deny own="*"/>` for every user, and a name is only ownable because some
/// file under `system.d` says so -- systemd ships exactly this file for
/// logind. Without it `eclipse-logind` connects, asks for the name, is
/// refused, stands aside as if another daemon held it, and every caller keeps
/// getting `ServiceUnknown` with the daemon running right there.
///
/// The ACTIVATION entry is the belt to that braces: should the service be
/// stopped, the bus starts it on the first call instead of answering the
/// error. It is also, literally, the "`.service` files" the error names.
pub fn write_login1_policy(rootfs: &Path) {
    let policy_dir = rootfs.join("usr/share/dbus-1/system.d");
    if let Err(e) = fs::create_dir_all(&policy_dir) {
        eprintln!("warning: {}: {e}", policy_dir.display());
        return;
    }
    let policy = r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-BUS Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <!-- Eclipse OS: org.freedesktop.login1, served by eclipse-logind. Only
       root may own it; anyone may call it, which is what upowerd (uid 0 on
       this image, but not everywhere) and a session manager need. -->
  <policy user="root">
    <allow own="org.freedesktop.login1"/>
  </policy>
  <policy context="default">
    <allow send_destination="org.freedesktop.login1"/>
    <allow receive_sender="org.freedesktop.login1"/>
  </policy>
</busconfig>
"#;
    let at = policy_dir.join("org.freedesktop.login1.conf");
    if let Err(e) = fs::write(&at, policy) {
        eprintln!("warning: {}: {e}", at.display());
    }

    let services_dir = rootfs.join("usr/share/dbus-1/system-services");
    if let Err(e) = fs::create_dir_all(&services_dir) {
        eprintln!("warning: {}: {e}", services_dir.display());
        return;
    }
    // `Exec` is the wrapper, not the binary: it is the one place that knows
    // where the binary ended up and which address to use. NOT `/bin/false`,
    // which is what `prune_dummy_system_services` deletes a file for.
    let activation = "[D-BUS Service]\n\
         Name=org.freedesktop.login1\n\
         Exec=/usr/local/bin/eclipse-login1\n\
         User=root\n";
    let at = services_dir.join("org.freedesktop.login1.service");
    if let Err(e) = fs::write(&at, activation) {
        eprintln!("warning: {}: {e}", at.display());
    }
}

/// `/etc/eclipse/services/portal.service`.
pub fn write_service(svc_dir: &Path) {
    // The XDG desktop portal: the file chooser other applications call
    // over the bus. `requires = dbus` implies `after = dbus` (see #1744),
    // and `wait_socket` keeps it from being respawned in a loop while the
    // bus is still binding. Not desktop-restricted: a portal is as useful
    // to an Xorg session as to a labwc one, and the chooser it shows
    // (`lunarfile`) is a Wayland client either way, which is the one
    // limitation worth knowing.
    fs::write(
        svc_dir.join("portal.service"),
        b"# XDG desktop portal (FileChooser). See /usr/local/bin/eclipse-portal.\n\
          exec = /usr/local/bin/eclipse-portal\n\
          type = respawn\n\
          requires = dbus\n\
          wait_socket = /run/user/0/bus\n\
          log = /tmp/portal.log\n",
    )
    .unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "eclipse-portal-xtask-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The wrapper is a shell script `eclipse-init` execs, so the things that
    /// can only be got wrong here are: it has to parse, it has to stay in the
    /// FOREGROUND (a daemon that forks away is one init respawns for ever),
    /// and it has to prefer the real xdg-desktop-portal when the image has it.
    #[test]
    fn the_portal_wrapper_parses_and_prefers_the_real_portal() {
        let dir = scratch("wrapper");
        write_wrapper(&dir);
        let path = dir.join("eclipse-portal");
        let src = fs::read_to_string(&path).unwrap();
        assert!(src.starts_with("#!/bin/sh\n"), "shebang");
        let st = std::process::Command::new("sh")
            .arg("-n")
            .arg(&path)
            .status()
            .unwrap();
        assert!(st.success(), "sh -n rechazo eclipse-portal");
        // Alpine's portal first: it is the complete one, and two owners of one
        // bus name is a coin toss over which serves each call.
        assert!(
            src.find("xdg-desktop-portal").unwrap() < src.find("eclipse-portald").unwrap(),
            "el portal de Alpine va primero"
        );
        // And it looks where Alpine actually puts it: xdg-desktop-portal is
        // a libexec helper, not something on PATH, so a list without
        // /usr/libexec never finds it however well it is ordered.
        assert!(src.contains("/usr/libexec"), "{src}");
        // Both are exec'd, never backgrounded.
        assert_eq!(src.matches("exec \"").count(), 2, "{src}");
        assert!(!src.contains(" &\n"), "nada en segundo plano bajo init");
        // The stale stamp goes BEFORE anything is started: a leftover one from
        // a previous boot would tell the session a portal is serving when
        // nothing is.
        let rm = src.find("rm -f \"$READY\"").expect("borra el sello");
        assert!(rm < src.find("exec \"").unwrap(), "el sello se borra tarde");
        assert!(src.contains("--ready=\"$READY\""), "no pasa --ready");
        assert!(
            src.contains("eclipse-portal.ready"),
            "el sello tiene que ser el que lee la sesion"
        );
        // And a missing portal has to be findable: init wires a service's
        // stdio to /dev/null, so a bare `>&2` vanishes.
        assert!(src.contains("> /dev/console"), "{src}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// The service is the only thing that starts the portal, so what it says
    /// about ordering is the whole ordering.
    #[test]
    fn the_portal_service_waits_for_the_bus_it_needs() {
        let dir = scratch("service");
        write_service(&dir);
        let src = fs::read_to_string(dir.join("portal.service")).unwrap();
        assert!(
            src.contains("exec = /usr/local/bin/eclipse-portal"),
            "{src}"
        );
        // A portal with no bus is nothing: `requires` implies `after` (#1744),
        // and `wait_socket` keeps init from respawning it in a loop while the
        // bus is still binding.
        assert!(src.contains("requires = dbus"), "{src}");
        assert!(src.contains("wait_socket = /run/user/0/bus"), "{src}");
        // Supervised, and with somewhere to say what went wrong.
        assert!(src.contains("type = respawn"), "{src}");
        assert!(src.contains("log = "), "{src}");
        // NOT tied to one session: an Xorg session wants a portal too.
        assert!(!src.contains("desktop = "), "{src}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_notification_server_starts_after_the_bus_in_the_foreground() {
        let dir = scratch("notify");
        write_notify_wrapper(&dir);
        write_notify_service(&dir);
        let path = dir.join("eclipse-notify");
        let src = fs::read_to_string(&path).unwrap();
        assert!(src.starts_with("#!/bin/sh\n"), "shebang");
        let st = std::process::Command::new("sh")
            .arg("-n")
            .arg(&path)
            .status()
            .unwrap();
        assert!(st.success(), "sh -n rechazo eclipse-notify");
        assert_eq!(src.matches("exec \"").count(), 1, "{src}");
        assert!(!src.contains(" &\n"), "nada en segundo plano bajo init");
        assert!(src.contains("> /dev/console"), "{src}");
        let svc = fs::read_to_string(dir.join("notify.service")).unwrap();
        assert!(
            svc.contains("exec = /usr/local/bin/eclipse-notify\n"),
            "{svc}"
        );
        assert!(svc.contains("requires = dbus"), "{svc}");
        assert!(svc.contains("wait_socket = /run/user/0/bus"), "{svc}");
        assert!(svc.contains("type = respawn"), "{svc}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// The login1 service goes on the SYSTEM bus. Putting it on the session
    /// bus is the one mistake that looks like it works: the daemon starts,
    /// owns the name, and `upowerd` -- which is on the system bus -- still
    /// gets `ServiceUnknown` at every boot.
    #[test]
    fn login1_is_served_on_the_system_bus_and_waits_for_it() {
        let dir = scratch("login1");
        write_login1_wrapper(&dir);
        write_login1_service(&dir);
        let path = dir.join("eclipse-login1");
        let src = fs::read_to_string(&path).unwrap();
        assert!(src.starts_with("#!/bin/sh\n"), "shebang");
        let st = std::process::Command::new("sh")
            .arg("-n")
            .arg(&path)
            .status()
            .unwrap();
        assert!(st.success(), "sh -n rechazo eclipse-login1");
        assert_eq!(src.matches("exec \"").count(), 1, "{src}");
        assert!(!src.contains(" &\n"), "nada en segundo plano bajo init");
        assert!(src.contains("> /dev/console"), "{src}");
        // The system bus, by its path, and NOT the session one.
        assert!(src.contains("/run/dbus/system_bus_socket"), "{src}");
        assert!(!src.contains("/run/user/0/bus"), "{src}");
        assert!(!src.contains("DBUS_SESSION_BUS_ADDRESS"), "{src}");

        let svc = fs::read_to_string(dir.join("login1.service")).unwrap();
        assert!(
            svc.contains("exec = /usr/local/bin/eclipse-login1\n"),
            "{svc}"
        );
        assert!(svc.contains("requires = dbus-system"), "{svc}");
        assert!(
            svc.contains("wait_socket = /run/dbus/system_bus_socket"),
            "{svc}"
        );
        assert!(svc.contains("type = respawn"), "{svc}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// The policy file is what makes the name ownable at all:
    /// `dbus-daemon`'s `system.conf` denies owning every name, and only a
    /// file under `system.d` takes the denial off one of them. Measured on a
    /// real `dbus-daemon` with a system configuration (21-dic-2026): without
    /// this file `RequestName` answers
    /// `AccessDenied: ... not allowed to own the service`, with the daemon
    /// running and every caller still getting `ServiceUnknown`.
    #[test]
    fn the_bus_is_told_who_may_own_login1_and_how_to_start_it() {
        let dir = scratch("login1-policy");
        write_login1_policy(&dir);

        let policy =
            fs::read_to_string(dir.join("usr/share/dbus-1/system.d/org.freedesktop.login1.conf"))
                .expect("la politica no se escribio");
        assert!(policy.starts_with("<!DOCTYPE busconfig"), "{policy}");
        assert!(
            policy.contains("<allow own=\"org.freedesktop.login1\"/>"),
            "{policy}"
        );
        // Root owns it; anybody may call it. A policy that only let root
        // call it would leave out every caller that is not root.
        assert!(policy.contains("<policy user=\"root\">"), "{policy}");
        assert!(
            policy.contains("<allow send_destination=\"org.freedesktop.login1\"/>"),
            "{policy}"
        );
        assert!(
            policy.contains("<allow receive_sender=\"org.freedesktop.login1\"/>"),
            "{policy}"
        );

        let activation = fs::read_to_string(
            dir.join("usr/share/dbus-1/system-services/org.freedesktop.login1.service"),
        )
        .expect("el fichero de activacion no se escribio");
        assert!(activation.starts_with("[D-BUS Service]\n"), "{activation}");
        assert!(
            activation.contains("Name=org.freedesktop.login1\n"),
            "{activation}"
        );
        // The wrapper, not the binary: it is what knows where the binary is.
        assert!(
            activation.contains("Exec=/usr/local/bin/eclipse-login1\n"),
            "{activation}"
        );
        // `/bin/false` is exactly what `prune_dummy_system_services` deletes
        // a file for, which would undo this one on every apt rootfs.
        assert!(!activation.contains("/bin/false"), "{activation}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// `/etc/profile` as the image ships it.
    fn profile_text() -> String {
        let etc = scratch("profile").join("etc");
        fs::create_dir_all(&etc).unwrap();
        LinuxRootfs::write_profile(&etc);
        fs::read_to_string(etc.join("profile")).unwrap()
    }

    /// One `export KEY=VALUE` of a profile, or nothing.
    fn export<'a>(profile: &'a str, key: &str) -> Option<&'a str> {
        profile
            .lines()
            .map(str::trim)
            .filter_map(|l| l.strip_prefix("export "))
            .filter_map(|l| l.split_once('='))
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v)
    }

    /// A login shell on a VT does not inherit the labwc session's
    /// environment, so `/etc/profile` carries the same portal decision. What
    /// matters is that it is a DECISION and not a pin: with no portal serving,
    /// `GTK_USE_PORTAL=1` makes a GTK application skip its own dialog for a
    /// portal that will never answer.
    #[test]
    fn the_profile_points_gtk_at_the_portal_only_when_one_is_serving() {
        let profile = profile_text();
        let line = profile
            .lines()
            .map(str::trim)
            .find(|l| l.contains("GTK_USE_PORTAL") && !l.starts_with('#'))
            .expect("/etc/profile no dice nada del portal");
        assert!(
            line.starts_with("[ -e /run/user/0/eclipse-portal.ready ]"),
            "esta puesto sin condicion: {line}"
        );
        assert!(line.contains("export GTK_USE_PORTAL=1"), "{line}");
        // And nowhere else, unconditionally.
        assert_eq!(profile.matches("GTK_USE_PORTAL").count(), 2, "{profile}");
        assert_eq!(export(&profile, "GTK_USE_PORTAL"), None, "{profile}");
    }
}
