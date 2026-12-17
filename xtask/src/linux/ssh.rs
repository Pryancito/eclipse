//! OpenSSH in the image, set up for Eclipse's cryptography.
//!
//! The packages come from `apt_rootfs`'s `DESKTOP_UBUNTU` (`openssh-client`,
//! `openssh-server`) or, from Alpine, `DEFAULT_PACKAGES`;
//! this writes what makes them Eclipse's:
//!
//! * `/etc/ssh/sshd_config.eclipse`: the server's whole configuration, read
//!   with `sshd -f` so no packaged default can loosen it. Key exchange is
//!   only post-quantum hybrid (ML-KEM-768 + X25519, sntrup761 + X25519),
//!   keys are only Ed25519, and nobody logs in with a password.
//! * `/etc/ssh/ssh_config.d/eclipse.conf`: the same key exchange for the
//!   client, included first from `/etc/ssh/ssh_config`.
//! * `eclipse-sshd` and `sshd.service.off`: the server is OFF until the
//!   panel's Servicios page turns it on. The wrapper makes the Ed25519 host
//!   key the first time, and only that one.
//! * `/etc/hunter/ports` and `/etc/hunter/firewall`: sshd on 22 is expected
//!   and may listen, and so are the beacon's ports (UDP 5353, TCP 5380).
//!
//! OpenSSH cannot do CNSA 2.0 (no ML-KEM-1024, and no signature above
//! ML-DSA-44): it is for the rest of the world. Between Eclipse machines the channel is eshell
//! (tools/lunarbar/src/eshell.rs, docs/eshell.md), written here too:
//!
//! * `/usr/local/bin/eshell`: the client, `eshell MÁQUINA [-- ORDEN]`.
//! * `eclipse-eshell` and `eshell.service.off`: the server on TCP 5381, OFF
//!   until the panel's Servicios page turns it on.

use std::fs;
use std::path::Path;

/// The server's configuration: the whole of it.
pub(super) const SSHD_CONFIG: &str = "\
# Eclipse OS: the SSH server, set up for Eclipse's cryptography.
# Written by xtask/src/linux/ssh.rs; read with `sshd -f`, so nothing else
# loosens it. Between Eclipse machines, use eshell (CNSA 2.0).

# Session: only post-quantum hybrid key exchange.
KexAlgorithms mlkem768x25519-sha256,sntrup761x25519-sha512
Ciphers aes256-gcm@openssh.com

# Keys: only Ed25519.
HostKey /etc/ssh/ssh_host_ed25519_key
HostKeyAlgorithms ssh-ed25519
PubkeyAcceptedAlgorithms ssh-ed25519

# Logging in: only with a key, never with a password.
PubkeyAuthentication yes
PasswordAuthentication no
KbdInteractiveAuthentication no
PermitEmptyPasswords no
PermitRootLogin prohibit-password
AuthorizedKeysFile .ssh/authorized_keys

MaxAuthTries 3
MaxSessions 4
MaxStartups 4:50:10
LoginGraceTime 20
ClientAliveInterval 60
ClientAliveCountMax 3
X11Forwarding no
AllowAgentForwarding no
PermitTunnel no
PermitUserEnvironment no
Subsystem sftp internal-sftp
";

/// The client's: the same key exchange.
pub(super) const SSH_CONFIG: &str = "\
# Eclipse OS: SSH from this machine, with the same post-quantum key
# exchange as its server. Written by xtask/src/linux/ssh.rs.
Host *
    KexAlgorithms mlkem768x25519-sha256,sntrup761x25519-sha512
    Ciphers aes256-gcm@openssh.com
    HostKeyAlgorithms ssh-ed25519
    PubkeyAcceptedAlgorithms ssh-ed25519
    IdentityFile ~/.ssh/id_ed25519
    StrictHostKeyChecking accept-new
    VerifyHostKeyDNS no
";

/// sshd's privilege-separation user and its group: what runs, unprivileged
/// and in a seccomp sandbox, until the other end has proved who it is. The
/// package's `postinst` makes them, and building an image runs none; without
/// the user sshd exits with "Privilege separation user sshd does not exist".
/// 22 is the number Alpine's package gives them.
const PASSWD: &[&str] = &["sshd:x:22:22:sshd:/run/sshd:/usr/sbin/nologin"];
const GROUP: &[&str] = &["sshd:x:22:"];

const INCLUDE: &str = "Include /etc/ssh/ssh_config.d/*.conf";

/// What the network monitor expects (`hunter::netmon`).
const PORTS: &[&str] = &[
    "expect tcp 22 /usr/sbin/sshd",
    "expect udp 5353 /bin/lunarpanel",
    "expect tcp 5380 /bin/lunarpanel",
    "expect tcp 5381 /bin/lunarpanel",
];

/// What the firewall lets listen (`hunter::firewall`).
const FIREWALL: &[&str] = &["allow /usr/sbin/sshd in", "allow /bin/lunarpanel both"];

pub(super) fn write_ssh(rootfs: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let etc = rootfs.join("etc/ssh");
    fs::create_dir_all(etc.join("ssh_config.d")).unwrap();
    fs::write(etc.join("sshd_config.eclipse"), SSHD_CONFIG).unwrap();
    fs::write(etc.join("ssh_config.d/eclipse.conf"), SSH_CONFIG).unwrap();
    // ssh_config takes the first value it reads: the include goes first.
    let cliente = etc.join("ssh_config");
    let antes = fs::read_to_string(&cliente).unwrap_or_default();
    fs::write(&cliente, con_include(&antes)).unwrap();

    let localbin = rootfs.join("usr/local/bin");
    fs::create_dir_all(&localbin).unwrap();
    let wrapper = localbin.join("eclipse-sshd");
    fs::write(
        &wrapper,
        "#!/bin/sh\n\
         # Eclipse OS: the SSH server with /etc/ssh/sshd_config.eclipse. Makes\n\
         # the Ed25519 host key the first time (and no other kind). With no\n\
         # sshd it fails, so eclipse-init gives up on it and the Servicios\n\
         # page says so: asleep, it looked like a server that was running.\n\
         if [ ! -x /usr/sbin/sshd ]; then\n\
         \x20 echo 'eclipse-sshd: no /usr/sbin/sshd: apt install openssh-server' >&2\n\
         \x20 exit 127\n\
         fi\n\
         mkdir -p /var/empty /run/sshd\n\
         if [ ! -s /etc/ssh/ssh_host_ed25519_key ]; then\n\
         \x20 ssh-keygen -q -t ed25519 -N '' -f /etc/ssh/ssh_host_ed25519_key || exit 1\n\
         fi\n\
         exec /usr/sbin/sshd -D -e -f /etc/ssh/sshd_config.eclipse\n",
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

    let svc = rootfs.join("etc/eclipse/services");
    fs::create_dir_all(&svc).unwrap();
    // Off until the panel's Servicios page turns it on: a rebuild keeps
    // whichever of the two the machine has.
    if !svc.join("sshd.service").exists() {
        fs::write(
            svc.join("sshd.service.off"),
            "# The SSH server (OpenSSH, post-quantum key exchange, keys only).\n\
             # Off by default: the panel's Servicios page turns it on.\n\
             exec = /usr/local/bin/eclipse-sshd\n\
             type = respawn\n\
             after = network\n\
             log = /var/log/sshd.log\n",
        )
        .unwrap();
    }

    write_eshell(&localbin, &svc);

    for (f, cuentas) in [("passwd", PASSWD), ("group", GROUP)] {
        let p = rootfs.join("etc").join(f);
        let antes = fs::read_to_string(&p).unwrap_or_default();
        fs::write(&p, con_cuentas(&antes, cuentas)).unwrap();
    }

    let hunter = rootfs.join("etc/hunter");
    fs::create_dir_all(&hunter).unwrap();
    for (f, lineas) in [("ports", PORTS), ("firewall", FIREWALL)] {
        let p = hunter.join(f);
        let antes = fs::read_to_string(&p).unwrap_or_default();
        fs::write(&p, con_lineas(&antes, lineas)).unwrap();
    }
}

/// eshell, Eclipse's own CNSA 2.0 channel between Eclipse machines: the
/// client command and the server's service, off by default. Both wrappers
/// run lunarpanel, which carries the code (tools/lunarbar/src/eshell.rs);
/// the server's sleeps instead of exiting when the image has no lunarpanel,
/// like the beacon's.
fn write_eshell(localbin: &Path, svc: &Path) {
    use std::os::unix::fs::PermissionsExt;
    for (nombre, texto) in [
        (
            "eshell",
            "#!/bin/sh\n\
             # Eclipse OS: eshell MÁQUINA [-- ORDEN]. A terminal (or one command)\n\
             # on another Eclipse machine over CNSA 2.0 (ML-KEM-1024, ML-DSA-87,\n\
             # AES-256-GCM). See docs/eshell.md.\n\
             exec lunarpanel --eshell \"$@\"\n",
        ),
        (
            "eclipse-eshell",
            "#!/bin/sh\n\
             # Eclipse OS: the eshell server on TCP 5381. Lets in only the known\n\
             # machines marked \"puede entrar\" (/etc/eclipse/entran); records\n\
             # every access in /var/log/eshell.log. See docs/eshell.md.\n\
             if command -v lunarpanel >/dev/null 2>&1; then\n\
             \x20 exec lunarpanel --eshell-servidor\n\
             fi\n\
             echo 'eclipse-eshell: no lunarpanel; nothing to run' >&2\n\
             exec sleep 2147483647\n",
        ),
    ] {
        let p = localbin.join(nombre);
        fs::write(&p, texto).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    }
    if !svc.join("eshell.service").exists() {
        fs::write(
            svc.join("eshell.service.off"),
            "# eshell: the CNSA 2.0 channel between Eclipse machines (TCP 5381).\n\
             # Off by default: the panel's Servicios page turns it on.\n\
             exec = /usr/local/bin/eclipse-eshell\n\
             type = respawn\n\
             after = network\n\
             log = /tmp/eshell.log\n",
        )
        .unwrap();
    }
}

/// `texto`, an `/etc/passwd` or `/etc/group`, with each of `cuentas` at the
/// end unless it has one of that name already, whatever its number.
fn con_cuentas(texto: &str, cuentas: &[&str]) -> String {
    let nombre = |l: &str| l.split(':').next().map(str::to_string);
    let mut out = texto.to_string();
    for c in cuentas {
        if texto.lines().any(|l| nombre(l) == nombre(c)) {
            continue;
        }
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(c);
        out.push('\n');
    }
    out
}

/// `texto` with the include as its first line, once.
fn con_include(texto: &str) -> String {
    if texto.lines().any(|l| l.trim() == INCLUDE) {
        return texto.to_string();
    }
    format!("{INCLUDE}\n{texto}")
}

/// `texto` with each of `lineas` added at the end when it is not there.
fn con_lineas(texto: &str, lineas: &[&str]) -> String {
    let mut out = texto.to_string();
    let faltan: Vec<&&str> = lineas
        .iter()
        .filter(|l| !texto.lines().any(|t| t.trim() == **l))
        .collect();
    if faltan.is_empty() {
        return out;
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    if !out.contains("# Eclipse OS: ssh and the beacon") {
        out.push_str("# Eclipse OS: ssh and the beacon (xtask/src/linux/ssh.rs)\n");
    }
    for l in faltan {
        out.push_str(l);
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_server_only_speaks_post_quantum_and_only_takes_keys() {
        let kex = SSHD_CONFIG
            .lines()
            .find(|l| l.starts_with("KexAlgorithms"))
            .unwrap();
        for k in kex.split_whitespace().nth(1).unwrap().split(',') {
            assert!(
                k.starts_with("mlkem") || k.starts_with("sntrup"),
                "{k} is not post-quantum"
            );
        }
        assert!(SSHD_CONFIG.contains("\nPasswordAuthentication no\n"));
        assert!(SSHD_CONFIG.contains("\nKbdInteractiveAuthentication no\n"));
        assert!(SSHD_CONFIG.contains("\nHostKeyAlgorithms ssh-ed25519\n"));
        assert!(SSH_CONFIG.contains("KexAlgorithms mlkem768x25519-sha256,sntrup761x25519-sha512\n"));
        // The one cipher CNSA 2.0 and OpenSSH have in common.
        for c in [SSHD_CONFIG, SSH_CONFIG] {
            assert!(c.contains("Ciphers aes256-gcm@openssh.com\n"));
        }
    }

    #[test]
    fn the_image_gets_the_files_off_by_default_and_idempotent() {
        let tmp = std::env::temp_dir().join(format!("xtask-ssh-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("etc/ssh")).unwrap();
        fs::write(
            tmp.join("etc/ssh/ssh_config"),
            "Host *\n    ForwardX11 no\n",
        )
        .unwrap();
        fs::create_dir_all(tmp.join("etc/hunter")).unwrap();
        fs::write(
            tmp.join("etc/hunter/ports"),
            "expect tcp 80 /usr/sbin/httpd",
        )
        .unwrap();
        write_ssh(&tmp);
        write_ssh(&tmp);
        let c = fs::read_to_string(tmp.join("etc/ssh/ssh_config")).unwrap();
        assert!(c.starts_with(INCLUDE), "{c}");
        assert_eq!(c.matches(INCLUDE).count(), 1);
        assert!(tmp.join("etc/eclipse/services/sshd.service.off").exists());
        assert!(!tmp.join("etc/eclipse/services/sshd.service").exists());
        let p = fs::read_to_string(tmp.join("etc/hunter/ports")).unwrap();
        assert!(p.starts_with("expect tcp 80 /usr/sbin/httpd\n"));
        assert_eq!(p.matches("expect tcp 22 /usr/sbin/sshd").count(), 1);
        let w = fs::read_to_string(tmp.join("usr/local/bin/eclipse-sshd")).unwrap();
        assert!(w.contains("-f /etc/ssh/sshd_config.eclipse"));
        assert!(w.contains("-t ed25519"));
        assert!(!w.contains("exec sleep"), "no sshd is a failure, not a nap");
        let u = fs::read_to_string(tmp.join("etc/passwd")).unwrap();
        assert_eq!(u.matches("sshd:x:22:22:").count(), 1);
        let g = fs::read_to_string(tmp.join("etc/group")).unwrap();
        assert_eq!(g, "sshd:x:22:\n");
        // Turned on by the panel: a rebuild does not turn it off again.
        fs::rename(
            tmp.join("etc/eclipse/services/sshd.service.off"),
            tmp.join("etc/eclipse/services/sshd.service"),
        )
        .unwrap();
        write_ssh(&tmp);
        assert!(!tmp.join("etc/eclipse/services/sshd.service.off").exists());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn an_account_the_package_made_is_left_alone() {
        let suya = "root:x:0:0::/root:/bin/sh\nsshd:x:105:65534::/run/sshd:/usr/sbin/nologin";
        assert_eq!(con_cuentas(suya, PASSWD), suya);
        assert_eq!(
            con_cuentas("root:x:0:0::/root:/bin/sh", PASSWD),
            format!("root:x:0:0::/root:/bin/sh\n{}\n", PASSWD[0])
        );
    }

    #[test]
    fn eshell_comes_off_by_default_and_its_flags_are_lunarpanels() {
        let tmp = std::env::temp_dir().join(format!("xtask-eshell-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        write_ssh(&tmp);
        let svc = tmp.join("etc/eclipse/services");
        let s = fs::read_to_string(svc.join("eshell.service.off")).unwrap();
        assert!(s.contains("exec = /usr/local/bin/eclipse-eshell\n"));
        assert!(!svc.join("eshell.service").exists());
        let bin = tmp.join("usr/local/bin");
        let c = fs::read_to_string(bin.join("eshell")).unwrap();
        assert!(c.contains("exec lunarpanel --eshell \"$@\"\n"));
        let w = fs::read_to_string(bin.join("eclipse-eshell")).unwrap();
        assert!(w.contains("exec lunarpanel --eshell-servidor\n"));
        let p = fs::read_to_string(tmp.join("etc/hunter/ports")).unwrap();
        assert_eq!(p.matches("expect tcp 5381 /bin/lunarpanel").count(), 1);
        let panel =
            fs::read_to_string(crate::PROJECT_DIR.join("tools/lunarbar/src/bin/lunarpanel.rs"))
                .unwrap();
        assert!(panel.contains("Some(\"--eshell\") =>"));
        assert!(panel.contains("Some(\"--eshell-servidor\") =>"));
        // Turned on: a rebuild keeps it on.
        fs::rename(svc.join("eshell.service.off"), svc.join("eshell.service")).unwrap();
        write_ssh(&tmp);
        assert!(!svc.join("eshell.service.off").exists());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn the_hunter_lines_are_in_hunters_language() {
        // hunter::netmon `expect <tcp|udp> <port> <program>` and
        // hunter::firewall `allow <program> <in|out|both>` (xtask does not
        // link hunter, so the shape is checked here).
        for l in PORTS {
            let w: Vec<&str> = l.split_whitespace().collect();
            assert_eq!(w.len(), 4, "{l}");
            assert!(w[0] == "expect" && ["tcp", "udp"].contains(&w[1]), "{l}");
            assert!(w[2].parse::<u16>().is_ok() && w[3].starts_with('/'), "{l}");
        }
        for l in FIREWALL {
            let w: Vec<&str> = l.split_whitespace().collect();
            assert!(
                w.len() == 3 && w[0] == "allow" && w[1].starts_with('/'),
                "{l}"
            );
            assert!(["in", "out", "both"].contains(&w[2]), "{l}");
        }
    }
}
