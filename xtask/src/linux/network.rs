//! The network at boot and its settings window.
//!
//! `eclipse-network-up` is what the `network` service runs (ntpd is ordered
//! after that name). It hands over to `lunarnet --service` when
//! the image has it: that applies `/etc/eclipse/network` (static addresses,
//! routes, DNS servers, IPv4 off) and runs `udhcpc` / `udhcpc6` for the
//! interfaces that want DHCP. Without it, DHCPv4 on the first interface, as
//! before. `lunarnet` itself is the window that edits the file ("Red" in the
//! launcher).

use std::fs;
use std::path::Path;

/// `/usr/local/bin/eclipse-network-up`.
///
/// Named after what it brings up, not after the client it falls back to. It
/// was `eclipse-udhcpc`, run by a service called `udhcpc`, long after lunarnet
/// took the job over --- and a name that says "the old bare DHCP client" is a
/// name that gets deleted as dead weight, which takes the whole network with
/// it: without this service nothing applies `/etc/eclipse/network`, nothing
/// runs a DHCP client, and the NIC sits there with no address.
pub(super) fn write_network_wrapper(localbin: &Path) {
    // The old name, left behind by an incremental rootfs, is dead weight that
    // still looks runnable.
    let _ = fs::remove_file(localbin.join("eclipse-udhcpc"));
    fs::write(
        localbin.join("eclipse-network-up"),
        b"#!/bin/sh\n\
          # Eclipse OS: the network at boot, in the foreground for eclipse-init.\n\
          # lunarnet --service applies /etc/eclipse/network and supervises the\n\
          # DHCP clients; SIGHUP (lunarnet's Aplicar) makes it read it again.\n\
          #\n\
          # First, though: /etc/resolv.conf has to name an IPv4 server. The\n\
          # kernel's own resolver adds 8.8.8.8 and 1.1.1.1 behind whatever the\n\
          # file says (linux-object/src/net/dns.rs, fallback_nameservers), and\n\
          # every program here resolves through it, so a file that names none\n\
          # -- or only IPv6 ones, which is what a router that advertises them\n\
          # leaves -- keeps the machine resolving while it lies. A program\n\
          # that reads the file ITSELF then gets nothing: QEMU's SLIRP\n\
          # forwards a guest's DNS to the first IPv4 nameserver of the file,\n\
          # and with none it forwards nothing and says nothing, which left a\n\
          # guest asking for ever next to a host that looked perfectly well.\n\
          # Appended, not written over: the IPv6 servers stay.\n\
          grep -qE '^[ \\t]*nameserver[ \\t]+[0-9]+\\.[0-9]+\\.[0-9]+\\.[0-9]+' /etc/resolv.conf 2>/dev/null ||\n\
          \x20 printf 'nameserver 8.8.8.8\\nnameserver 1.1.1.1\\n' >> /etc/resolv.conf 2>/dev/null\n\
          for d in /usr/local/bin /usr/bin /bin; do\n\
          \x20 [ -x \"$d/lunarnet\" ] && exec \"$d/lunarnet\" --service\n\
          done\n\
          # Without it: foreground DHCPv4 on the first real interface; init\n\
          # respawns the client if it dies.\n\
          command -v udhcpc >/dev/null 2>&1 || { echo 'eclipse-network-up: udhcpc not found' >&2; sleep 5; exit 127; }\n\
          # -s is NOT optional: busybox udhcpc's compiled-in default script\n\
          # path is not where Eclipse stages the script, so without -s the\n\
          # lease is obtained but never APPLIED -- the address, resolv.conf\n\
          # and route are all set by this script on the 'bound' event.\n\
          SCRIPTv4=/usr/share/udhcpc/default.script\n\
          [ -x \"$SCRIPTv4\" ] || SCRIPTv4=/etc/udhcpc/default.script\n\
          # A card the kernel lends to the network stack that runs as a\n\
          # process is the kernel's for a moment yet: wait for that stack\n\
          # to say its cards, which are its own to give an address.\n\
          if grep -q '^kernel-net@' /proc/udrivers 2>/dev/null; then\n\
          \x20 n=0\n\
          \x20 while [ $n -lt 75 ] && ! ls /run/eclipse-servers/stack.* >/dev/null 2>&1; do\n\
          \x20   sleep 0.2; n=$((n + 1))\n\
          \x20 done\n\
          fi\n\
          while :; do\n\
          \x20 macs=$(sed -n 's/^mac=//p' /run/eclipse-servers/stack.* 2>/dev/null)\n\
          \x20 for i in $(ip -o link show 2>/dev/null | sed 's/^[0-9]*: //; s/[@:].*//' | grep -v '^lo'); do\n\
          \x20   m=$(cat \"/sys/class/net/$i/address\" 2>/dev/null)\n\
          \x20   [ -z \"$m\" ] || case \"$macs\" in *\"$m\"*) continue ;; esac\n\
          \x20   exec udhcpc -i \"$i\" -f -R -s \"$SCRIPTv4\"\n\
          \x20 done\n\
          \x20 # Every card is such a stack's: nothing to do here but stay.\n\
          \x20 [ -z \"$macs\" ] || { while sleep 86400; do :; done; exit 0; }\n\
          \x20 # No interface yet. `eth0` is NOT tried on the off chance: the\n\
          \x20 # card that takes that name a moment later is the one of the\n\
          \x20 # stack that runs as a process, and a client started for the\n\
          \x20 # guess took its address away. Look again when one has come.\n\
          \x20 sleep 1\n\
          done\n",
    )
    .unwrap();
}

/// `network.service`: the kernel brings the link up but sets no address, so this
/// is what gives the machine an IP and default route at boot. With
/// lunarnet in the image it IS lunarnet (`--service`), which applies
/// `/etc/eclipse/network` per interface and supervises the DHCP
/// clients; without it, a bare `udhcpc`. Supervised either way: the
/// foreground client keeps renewing the lease, and init restarts it
/// (with backoff) if it dies.
///
/// A rootfs built before the rename still has the old `udhcpc.service`
/// beside this one, and two services both bringing the same interface
/// up means two DHCP clients fighting over it, so it goes.
pub(super) fn write_network_service(svc_dir: &Path) {
    let _ = fs::remove_file(svc_dir.join("udhcpc.service"));
    fs::write(
        svc_dir.join("network.service"),
        b"# The network at boot. See /usr/local/bin/eclipse-network-up.\n\
          exec = /usr/local/bin/eclipse-network-up\n\
          type = respawn\n\
          after = virtio-net kernel-net e1000e pcnet genet macb sunxi-gmac\n",
    )
    .unwrap();
}

/// "Red" in the launcher: `eclipse-network`, and its `.desktop` entry.
///
/// Through a wrapper like every other entry: when the image has no lunarnet
/// the row still opens something useful, a terminal on what `ip` says.
pub(super) fn write_network_desktop_entry(rootfs: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let localbin = rootfs.join("usr/local/bin");
    let _ = fs::create_dir_all(&localbin);
    let wrapper = localbin.join("eclipse-network");
    fs::write(
        &wrapper,
        b"#!/bin/sh\n\
          # Eclipse OS: the network settings (IPv4, IPv6, DNS per interface).\n\
          # See tools/lunarbar/src/bin/lunarnet.rs.\n\
          if command -v lunarnet >/dev/null 2>&1; then\n\
          \x20 exec lunarnet \"$@\"\n\
          fi\n\
          exec /usr/local/bin/eclipse-terminal sh -c \"ip addr; echo; ip route; ip -6 route; echo; echo '[enter]'; read _\"\n",
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

    let dir = rootfs.join("root/.local/share/applications");
    let _ = fs::create_dir_all(&dir);
    fs::write(
        dir.join("lunarnet.desktop"),
        "[Desktop Entry]\n\
         Version=1.0\n\
         Type=Application\n\
         Name=Red\n\
         GenericName=Network Settings\n\
         Comment=IPv4, IPv6 y DNS de cada interfaz: DHCP, automática o manual\n\
         Exec=/usr/local/bin/eclipse-network\n\
         TryExec=/usr/local/bin/eclipse-network\n\
         Terminal=false\n\
         Icon=preferences-system-network\n\
         Categories=System;Settings;Network;\n\
         Keywords=red;network;ipv4;ipv6;dns;dhcp;ip;wifi;ethernet;\n\
         StartupNotify=false\n",
    )
    .unwrap();
}
