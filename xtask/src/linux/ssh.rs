//! OpenSSH in the image, set up for Eclipse's cryptography.
//!
//! The packages are `openssh-client` and `openssh-server` from Ubuntu 26.10
//! (OpenSSH 10.5p1; `apt_rootfs::DESKTOP_UBUNTU`), or `openssh` and
//! `openssh-keygen` where the image is still built with apk
//! (`xorg::DEFAULT_PACKAGES`). This writes what makes them Eclipse's:
//!
//! * `/etc/ssh/sshd_config.eclipse`: the server's whole configuration, read
//!   with `sshd -f` so no packaged default can loosen it. Key exchange is
//!   only post-quantum hybrid (ML-KEM-768 + X25519, sntrup761 + X25519),
//!   keys are only Ed25519, and nobody logs in with a password.
//! * `/etc/ssh/ssh_config.d/eclipse.conf`: the same key exchange for the
//!   client, included first from `/etc/ssh/ssh_config`.
//! * `eclipse-sshd` and `sshd.service.off`: the server is OFF until the
//!   panel's Servicios page turns it on. The wrapper makes the Ed25519 host
//!   key the first time, and only that one, and the `sshd` privilege
//!   separation user that the .deb's postinst (not run: the image unpacks
//!   packages with `dpkg-deb -x`) would have made.
//! * `/etc/hunter/ports` and `/etc/hunter/firewall`: sshd on 22 is expected
//!   and may listen, and so are the beacon's ports (UDP 5353, TCP 5380).
//!
//! OpenSSH cannot do CNSA 2.0 (no ML-KEM-1024, no ML-DSA): it is for the rest
//! of the world. Between Eclipse machines the channel is eshell.

use std::fs;
use std::path::Path;

/// The server's configuration: the whole of it.
pub(super) const SSHD_CONFIG: &str = "\
# Eclipse OS: the SSH server, set up for Eclipse's cryptography.
# Written by xtask/src/linux/ssh.rs; read with `sshd -f`, so nothing else
# loosens it. Between Eclipse machines, use eshell (CNSA 2.0).

# Session: only post-quantum hybrid key exchange.
KexAlgorithms mlkem768x25519-sha256,sntrup761x25519-sha512
Ciphers chacha20-poly1305@openssh.com,aes256-gcm@openssh.com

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
    HostKeyAlgorithms ssh-ed25519
    PubkeyAcceptedAlgorithms ssh-ed25519
    IdentityFile ~/.ssh/id_ed25519
    StrictHostKeyChecking accept-new
    VerifyHostKeyDNS no
";

const INCLUDE: &str = "Include /etc/ssh/ssh_config.d/*.conf";

/// What the network monitor expects (`hunter::netmon`).
const PORTS: &[&str] = &[
    "expect tcp 22 /usr/sbin/sshd",
    "expect udp 5353 /bin/lunarpanel",
    "expect tcp 5380 /bin/lunarpanel",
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
         # the Ed25519 host key the first time (and no other kind). Sleeps\n\
         # instead of exiting when the image has no sshd: a respawn service\n\
         # that exits at once is a crash to eclipse-init.\n\
         if [ ! -x /usr/sbin/sshd ]; then\n\
         \x20 echo 'eclipse-sshd: no /usr/sbin/sshd' >&2\n\
         \x20 exec sleep 2147483647\n\
         fi\n\
         # The privilege separation user and its empty root: the .deb's\n\
         # postinst makes them, and the image does not run postinsts.\n\
         grep -q '^sshd:' /etc/passwd || echo 'sshd:x:74:65534:sshd:/run/sshd:/bin/false' >> /etc/passwd\n\
         mkdir -p /var/empty /run/sshd\n\
         chmod 0755 /run/sshd\n\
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

    let hunter = rootfs.join("etc/hunter");
    fs::create_dir_all(&hunter).unwrap();
    for (f, lineas) in [("ports", PORTS), ("firewall", FIREWALL)] {
        let p = hunter.join(f);
        let antes = fs::read_to_string(&p).unwrap_or_default();
        fs::write(&p, con_lineas(&antes, lineas)).unwrap();
    }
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
    let faltan: Vec<&&str> = lineas.iter().filter(|l| !texto.lines().any(|t| t.trim() == **l)).collect();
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
        let kex = SSHD_CONFIG.lines().find(|l| l.starts_with("KexAlgorithms")).unwrap();
        for k in kex.split_whitespace().nth(1).unwrap().split(',') {
            assert!(k.starts_with("mlkem") || k.starts_with("sntrup"), "{k} is not post-quantum");
        }
        assert!(SSHD_CONFIG.contains("\nPasswordAuthentication no\n"));
        assert!(SSHD_CONFIG.contains("\nKbdInteractiveAuthentication no\n"));
        assert!(SSHD_CONFIG.contains("\nHostKeyAlgorithms ssh-ed25519\n"));
        assert!(SSH_CONFIG.contains("KexAlgorithms mlkem768x25519-sha256,sntrup761x25519-sha512\n"));
    }

    #[test]
    fn the_image_gets_the_files_off_by_default_and_idempotent() {
        let tmp = std::env::temp_dir().join(format!("xtask-ssh-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("etc/ssh")).unwrap();
        fs::write(tmp.join("etc/ssh/ssh_config"), "Host *\n    ForwardX11 no\n").unwrap();
        fs::create_dir_all(tmp.join("etc/hunter")).unwrap();
        fs::write(tmp.join("etc/hunter/ports"), "expect tcp 80 /usr/sbin/httpd").unwrap();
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
        assert!(w.contains("grep -q '^sshd:' /etc/passwd"));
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
    fn openssh_comes_from_ubuntu_on_the_apt_image() {
        let ubuntu = super::super::apt_rootfs::desktop_packages_ubuntu();
        assert!(ubuntu.iter().any(|p| p == "openssh-client"));
        assert!(ubuntu.iter().any(|p| p == "openssh-server"));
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
            assert!(w.len() == 3 && w[0] == "allow" && w[1].starts_with('/'), "{l}");
            assert!(["in", "out", "both"].contains(&w[2]), "{l}");
        }
    }
}
