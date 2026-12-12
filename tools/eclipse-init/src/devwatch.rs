//! Devices that come and go after the boot.
//!
//! The kernel says so on its uevent socket (an `ECLIPSE_UDEVICE=` event:
//! a card plugged into a hot-plug slot, or pulled out). `eclipse-init
//! --watch-devices` (the `devwatch` service) listens there and asks init,
//! as `ctl` asks it anything (`rescan.devices` and SIGHUP), to match the
//! drivers to the devices again: init stays one thread that sleeps in
//! `waitpid`, and a socket of its own would need it to wake for it.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use super::{
    control, drivers, errno, guard, log, parse_service, sleep_interruptible, start_service, Service,
};

/// Note a service [`super::driver_services`] made at the boot.
pub(crate) fn made(name: &str, text: &str, said: &str) {
    locked(&DRIVER_MADE).insert(name.to_string(), (text.to_string(), said.to_string()));
}

/// The services [`super::driver_services`] made from the manifests, by name: the
/// text of each and what the boot log said of it. What a change of the
/// devices is measured against ([`rescan_devices`]).
pub(crate) static DRIVER_MADE: Mutex<BTreeMap<String, (String, String)>> =
    Mutex::new(BTreeMap::new());

fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The devices left to userspace changed (a card plugged in or pulled out:
/// the watcher, `--watch-devices`, asks for this): read them again and
/// start the driver of each that came, stop the one of each that went, and
/// start again an `instances = one` driver whose devices are not the same.
pub(crate) fn rescan_devices(services: &mut BTreeMap<String, Service>) {
    let manifests = drivers::load(Path::new(drivers::DRIVERS_DIR), &mut |w| log(&w));
    // The boot's own list, or an older kernel's.
    let listed = fs::read_to_string("/proc/udevices")
        .or_else(|_| fs::read_to_string("/proc/udrivers"))
        .ok();
    rescan_with(services, &manifests, listed.as_deref(), &mut |svc| {
        let _ = guard(&format!("starting {}", svc.name), || start_service(svc));
    });
}

/// [`rescan_devices`] with what it reads: the manifests, and the kernel's
/// list (`None` when it could not be read). `start` starts a service.
///
/// A list that cannot be read, or no manifest at all (the boot matched none
/// either, [`super::driver_services`]), changes nothing: read as "no device
/// and no driver" it stopped every driver the boot made, the disk's under
/// the mounted root included.
pub(crate) fn rescan_with(
    services: &mut BTreeMap<String, Service>,
    manifests: &[drivers::Manifest],
    listed: Option<&str>,
    start: &mut dyn FnMut(&mut Service),
) {
    let Some(listed) = listed else {
        log("devices: /proc/udevices cannot be read; the drivers are left as they are");
        return;
    };
    if manifests.is_empty() {
        log(&format!(
            "devices: no manifest in {}; the drivers are left as they are",
            drivers::DRIVERS_DIR
        ));
        return;
    }
    let devices = drivers::parse_devices(listed);
    let wanted = drivers::services(manifests, &devices);
    let current: Vec<(String, String, String)> = locked(&DRIVER_MADE)
        .iter()
        .map(|(n, (t, s))| (n.clone(), t.clone(), s.clone()))
        .collect();
    let changes = drivers::changes(&current, &wanted);
    let kill = |svc: &Service| {
        if let Some(pid) = svc.pid {
            // SAFETY: a signal to one child of ours. KILL: its device is
            // gone or no longer what it was, and nothing it would do on
            // TERM can still reach it.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    };
    for name in &changes.gone {
        if let Some(svc) = services.remove(name) {
            kill(&svc);
        }
        locked(&DRIVER_MADE).remove(name);
        log(&format!("{name}: its device is gone, stopped"));
    }
    for (name, text, said) in changes.changed.iter().chain(changes.new.iter()) {
        if let Some(old) = services.remove(name) {
            kill(&old);
        }
        let Some(mut svc) = parse_service(name, text) else {
            continue;
        };
        log(&format!("{said} (hotplug)"));
        locked(&DRIVER_MADE).insert(name.clone(), (text.clone(), said.clone()));
        start(&mut svc);
        services.insert(name.clone(), svc);
    }
}

/// `eclipse-init --watch-devices`, the `devwatch` service: listen to the
/// kernel's device events (`NETLINK_KOBJECT_UEVENT`, the kernel's group)
/// and, for each about a device left to userspace (`ECLIPSE_UDEVICE=`), ask
/// init to read the devices again (`rescan.devices` and SIGHUP, as `ctl`
/// does). Once at the start too: a device that came between the boot's
/// matching and this socket is not missed.
pub(crate) fn watch_devices() -> ! {
    const NETLINK_KOBJECT_UEVENT: libc::c_int = 15;
    let ask = || {
        let _ = fs::create_dir_all(control::CTL_DIR);
        let _ = fs::write(Path::new(control::CTL_DIR).join("rescan.devices"), b"");
        // SAFETY: a signal to init.
        unsafe { libc::kill(1, libc::SIGHUP) };
    };
    // SAFETY: plain socket calls on a socket of ours, with a zeroed
    // sockaddr_nl of the right size.
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
            NETLINK_KOBJECT_UEVENT,
        )
    };
    if fd < 0 {
        eprintln!("devwatch: no uevent socket (errno {})", errno());
        // Not a spin: init would start it again at once.
        sleep_interruptible(Duration::from_secs(60));
        std::process::exit(1);
    }
    let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
    addr.nl_groups = 1;
    let bound = unsafe {
        libc::bind(
            fd,
            &addr as *const libc::sockaddr_nl as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
        )
    };
    if bound < 0 {
        eprintln!(
            "devwatch: cannot listen to the kernel's events (errno {})",
            errno()
        );
        sleep_interruptible(Duration::from_secs(60));
        std::process::exit(1);
    }
    ask();
    let mut buf = vec![0u8; 8192];
    loop {
        // SAFETY: into our own buffer, of its length.
        let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n < 0 {
            match errno() {
                libc::EINTR => continue,
                // The socket's queue overflowed: events were lost, so which
                // devices changed is not known. A rescan reads them all;
                // exiting instead spent one of the few starts init gives a
                // service, and a burst of hot-plug events could use them up.
                libc::ENOBUFS => {
                    ask();
                    continue;
                }
                _ => {}
            }
            eprintln!("devwatch: recv failed (errno {})", errno());
            std::process::exit(1);
        }
        if is_udevice_event(&buf[..n as usize]) {
            ask();
        }
    }
}

/// Whether a uevent is about a device left to userspace: one of its
/// `KEY=value` strings is `ECLIPSE_UDEVICE=`.
fn is_udevice_event(msg: &[u8]) -> bool {
    msg.split(|&b| b == 0)
        .any(|kv| kv.starts_with(b"ECLIPSE_UDEVICE="))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_that_cannot_be_read_stops_no_driver() {
        let ms = [drivers::parse_manifest(
            "virtio-blk",
            "exec = /bin/udrv-virtio-blk {index}\nmatch = kind virtio-blk\n",
            &mut |w| panic!("{w}"),
        )
        .unwrap()];
        let listed = "virtio-blk@0\tpci:0000:00:04.0\tid=1af4:1042 class=010000\n";
        let (name, text, said, _) = drivers::services(&ms, &drivers::parse_devices(listed))
            .pop()
            .unwrap();
        made(&name, &text, &said);
        let mut services = BTreeMap::new();
        services.insert(name.clone(), parse_service(&name, &text).unwrap());
        let mut started = Vec::new();
        let mut start = |svc: &mut Service| started.push(svc.name.clone());
        // Unreadable, or no manifest: nothing is stopped.
        rescan_with(&mut services, &ms, None, &mut start);
        rescan_with(&mut services, &[], Some(listed), &mut start);
        assert!(services.contains_key(&name));
        assert!(locked(&DRIVER_MADE).contains_key(&name));
        // The same list: nothing to do.
        rescan_with(&mut services, &ms, Some(listed), &mut start);
        assert!(services.contains_key(&name));
        // The device really went: its driver goes.
        rescan_with(&mut services, &ms, Some(""), &mut start);
        assert!(!services.contains_key(&name));
        assert!(started.is_empty(), "{started:?}");
    }

    #[test]
    fn only_an_event_about_a_device_left_to_userspace_asks_for_a_rescan() {
        let ev = |props: &[&str]| {
            let mut m = b"add@/devices/pci0000:00/0000:05:00.0\0".to_vec();
            for p in props {
                m.extend_from_slice(p.as_bytes());
                m.push(0);
            }
            m
        };
        assert!(is_udevice_event(&ev(&[
            "ACTION=add",
            "SUBSYSTEM=pci",
            "ECLIPSE_UDEVICE=hda@1",
            "SEQNUM=4",
        ])));
        // A display hot-plug (`drm`), a USB disk: not ours to rescan for.
        assert!(!is_udevice_event(&ev(&[
            "ACTION=change",
            "SUBSYSTEM=drm",
            "HOTPLUG=1"
        ])));
        assert!(!is_udevice_event(b"ECLIPSE_UDEVICEX"));
    }
}
