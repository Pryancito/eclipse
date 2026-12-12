//! The kernel command line, read one way.
//!
//! What the bootloader hands over is a colon-separated list of `KEY=value`
//! pairs — `LOG=error:TERM=xterm-256color:console.shell=true:ROOT=/dev/sda2` —
//! and roughly forty places in this kernel ask it a question. They did it six
//! different ways, and the ways disagree.
//!
//! The one that mattered is `str::contains`, which about thirty of them used.
//! It has no notion of a key, so it answers yes to a flag name wherever those
//! characters appear: inside a longer key, inside somebody else's *value*, and
//! — the one that bites — inside the flag's own `=0`. Every switch spelled
//! this way turns **on** when it is explicitly turned off, which is the first
//! thing anyone tries. Meanwhile the framebuffer console had the right parser
//! all along, private to a file only a bare build compiles, so `FB_ROT180=0`
//! did the right thing while `nvidia.hwcursor=0` did the opposite.
//!
//! Underneath that, the map built by `boot_options` **drops any key with no
//! `=`**, so a bare flag could not be looked up in it at all. That is why the
//! call sites reached for `contains` in the first place.
//!
//! A repeated key answers with its **first** occurrence, which is what the
//! bootloader does with the same string.

/// The `key`/`value` pairs, in the order written. A bare key yields an empty
/// value, which is what makes it findable at all.
pub fn pairs(cmdline: &str) -> impl Iterator<Item = (&str, &str)> {
    cmdline.split(':').filter_map(|opt| {
        let mut it = opt.splitn(2, '=');
        let k = it.next()?.trim();
        if k.is_empty() {
            return None;
        }
        Some((k, it.next().unwrap_or("").trim()))
    })
}

/// The value written for `key`, or `None` when the key is absent. A bare key
/// is present with an empty value, so `Some("")` and `None` are different
/// answers and the caller can tell "off" from "unset".
pub fn value<'a>(cmdline: &'a str, key: &str) -> Option<&'a str> {
    pairs(cmdline)
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v)
}

/// How a value spells a boolean, or `None` when it spells neither.
///
/// The empty string is not a spelling: a bare `key` is the *presence* of a
/// flag, which [`flag`] answers, not a value that reads true.
pub fn parse_bool(v: &str) -> Option<bool> {
    const YES: [&str; 4] = ["1", "true", "on", "yes"];
    const NO: [&str; 4] = ["0", "false", "off", "no"];
    if YES.iter().any(|y| v.eq_ignore_ascii_case(y)) {
        Some(true)
    } else if NO.iter().any(|n| v.eq_ignore_ascii_case(n)) {
        Some(false)
    } else {
        None
    }
}

/// A whole number as a value spells it, or `None` when it spells something
/// else.
///
/// Two spellings, because those are the two a boot argument is written with: a
/// decimal count (`DEADLOCKSPINS=20000000`) and a `0x` hexadecimal (masks, and
/// thresholds whose zeros nobody wants to count). Everything else is refused.
///
/// Refused is the point. The hand-rolled parsers this replaces read a number
/// as `cmdline.split("KEY=").nth(1)` followed by
/// `chars().take_while(is_ascii_digit)`, and `take_while` does not refuse a
/// value that is not a number -- it TRUNCATES it, so the knob reads as a
/// *different* number and the log reports the one it invented.
/// `DEADLOCKSPINS=0x4000000` came out as `0`, which `set_deadlock_spins` turns
/// back into the default it was written to lower, under a klog line saying
/// "threshold set to 0"; `=8spins` came out as `8`. A knob that quietly means
/// something else is worse than one that quietly means nothing.
///
/// Overflow is refused too, not wrapped: a count that does not fit is not a
/// smaller count.
pub fn parse_number(v: &str) -> Option<u64> {
    match v.strip_prefix("0x").or_else(|| v.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => v.parse().ok(),
    }
}

/// Whether the boolean flag `key` is on: present, and not spelled off.
///
/// A value that spells neither — `nvidia.hwcursor=banana` — is not an
/// affirmation, and reads off. That is what the bootloader does with the
/// flags it reads from this same string, and a typo that silently enables a
/// hardware path is worse than one that silently does not.
pub fn flag(cmdline: &str, key: &str) -> bool {
    match value(cmdline, key) {
        None => false,
        Some("") => true,
        Some(v) => parse_bool(v).unwrap_or(false),
    }
}

/// Whether `key` is present and spells off — which is what a `KEY=0`
/// kill-switch asks.
///
/// Not the same question as `!flag`, which is also true for a key nobody
/// wrote: a switch whose default is *on* has to tell "turned off" from "not
/// mentioned", or it defaults to off and the default is a lie.
pub fn is_off(cmdline: &str, key: &str) -> bool {
    value(cmdline, key).and_then(parse_bool) == Some(false)
}

/// The two XSAVE escape hatches, as `(no AVX at all, no AVX-512)`: `noavx`
/// or `avx=off`, and `noavx512` or `avx512=off`.
///
/// Read by key and not with `contains`, which answered "no AVX" to
/// `noavx512` -- the flag asking to keep AVX2 turned AVX off entirely.
pub fn avx_disabled(cmdline: &str) -> (bool, bool) {
    (
        flag(cmdline, "noavx") || is_off(cmdline, "avx"),
        flag(cmdline, "noavx512") || is_off(cmdline, "avx512"),
    )
}

/// What a boot leaves to drivers in userspace, as
/// `zcore_drivers::user::set_reservation` takes it: the value of `udriver=`,
/// and whether the first virtio network card goes with it unasked. It does
/// unless the boot wants no network stack for that card (`unetstack=none`),
/// gives that stack the kernel's own card instead (`unetcard=kernel`), or
/// has shut the gateway a driver in userspace claims its device through
/// (`zircon.gateway=0`): a card nobody could claim is better left unseen.
pub fn user_devices(cmdline: &str) -> (Option<&str>, bool) {
    let net_by_default = value(cmdline, "unetstack") != Some("none")
        && value(cmdline, "unetcard") != Some("kernel")
        && !is_off(cmdline, "zircon.gateway");
    (value(cmdline, "udriver"), net_by_default)
}

/// Whether a boot leaves the first e1000e to userspace without naming it,
/// for the network stack that runs as a process to drive
/// (`zcore_drivers::user::leave_first_e1000e`): when it would leave a
/// virtio card ([`user_devices`]). `unetcard=kernel` is the boot where the
/// kernel drives the card and lends it.
pub fn user_e1000e(cmdline: &str) -> bool {
    user_devices(cmdline).1
}

/// Whether a boot leaves its first HD Audio controller to the driver in
/// userspace without naming it (`zcore_drivers::user::leave_first_hda`),
/// which serves it as `/dev/dsp` and `/dev/snd`: every boot but the one
/// that has no gateway for that driver (`zircon.gateway=0`). The kernel's
/// own HD Audio driver is for what that driver does not take: a GPU's
/// HDMI function, a second controller.
pub fn user_hda(cmdline: &str) -> bool {
    !is_off(cmdline, "zircon.gateway")
}

/// Whether a boot leaves its virtio input devices and the PC's i8042 to
/// their drivers in userspace (`zcore_drivers::user::leave_input`). The
/// kernel has no driver for either: a boot that shut the gateway those
/// drivers claim their devices through (`zircon.gateway=0`) has no
/// keyboard or mouse but the serial line's.
pub fn user_input(cmdline: &str) -> bool {
    !is_off(cmdline, "zircon.gateway")
}

/// Whether a boot leaves its xHCI USB controllers to the driver in
/// userspace without naming them (`zcore_drivers::user::leave_xhci`),
/// which serves their keyboards, pointers and disks: every boot but one
/// that says `uxhci=kernel`, where the kernel's own xHCI driver takes them,
/// or has no gateway for that driver (`zircon.gateway=0`).
pub fn user_xhci(cmdline: &str) -> bool {
    value(cmdline, "uxhci") != Some("kernel") && !is_off(cmdline, "zircon.gateway")
}

/// Whether a boot leaves its virtio console to the driver in userspace
/// (`zcore_drivers::user::leave_console`), which serves it as `/dev/hvc0`:
/// unless it says `uconsole=kernel` or has no gateway for that driver.
pub fn user_console(cmdline: &str) -> bool {
    value(cmdline, "uconsole") != Some("kernel") && !is_off(cmdline, "zircon.gateway")
}

/// Whether a boot leaves its virtio GPU to the driver in userspace
/// (`zcore_drivers::user::leave_virtio_gpu`): unless it says
/// `uvgpu=kernel` or has no gateway for that driver.
pub fn user_virtio_gpu(cmdline: &str) -> bool {
    value(cmdline, "uvgpu") != Some("kernel") && !is_off(cmdline, "zircon.gateway")
}

/// Whether a boot leaves its GENET (the Raspberry Pi 4's Ethernet) to the
/// network stack that runs as a process, which drives it
/// (`zcore_drivers::user::leave_genet`): unless it says `ugenet=kernel` or
/// has no gateway for that driver. Then the kernel's driver keeps it, and
/// lends it to the stack as before.
pub fn user_genet(cmdline: &str) -> bool {
    value(cmdline, "ugenet") != Some("kernel") && !is_off(cmdline, "zircon.gateway")
}

/// Whether a boot leaves its GEM (`cdns,macb`, the Raspberry Pi 5's
/// Ethernet) to the network stack that runs as a process: unless it says
/// `umacb=kernel` or has no gateway for that driver.
pub fn user_macb(cmdline: &str) -> bool {
    value(cmdline, "umacb") != Some("kernel") && !is_off(cmdline, "zircon.gateway")
}

/// Whether a boot leaves the GMAC of an Allwinner D1 (`allwinner,sunxi-gmac`)
/// to the network stack that runs as a process: unless it says
/// `ugmac=kernel` or has no gateway for that driver.
pub fn user_sunxi_gmac(cmdline: &str) -> bool {
    value(cmdline, "ugmac") != Some("kernel") && !is_off(cmdline, "zircon.gateway")
}

/// Whether a boot leaves a GPU's HDMI/DP audio function to the driver in
/// userspace with the first HD Audio controller ([`user_hda`]): unless it
/// says `uhdmi=kernel`, where the kernel's HD Audio driver keeps it.
pub fn user_hdmi(cmdline: &str) -> bool {
    value(cmdline, "uhdmi") != Some("kernel")
}

/// The words of the command line that kept a device in the kernel, whose
/// driver the kernel no longer has: still read, to tell whoever wrote one
/// that it says nothing now.
pub const RETIRED: &[(&str, &str)] =
    &[("uinput", "kernel"), ("ups2", "kernel"), ("uhda", "kernel")];

/// Say each [`RETIRED`] word this command line has, once, at boot.
pub fn warn_retired(cmdline: &str) {
    for (key, value) in retired(cmdline) {
        crate::klog_warn!(
            "{key}={value} says nothing now: that device is its driver's in userspace on every boot; ignored"
        );
    }
}

/// The [`RETIRED`] words this command line says, in its own order.
pub fn retired(cmdline: &str) -> impl Iterator<Item = (&str, &str)> {
    pairs(cmdline).filter(|(k, v)| {
        RETIRED
            .iter()
            .any(|(rk, rv)| k.eq_ignore_ascii_case(rk) && v == rv)
    })
}

/// Whether `key` is on, when it also belongs to a group that `umbrella` turns
/// on in one go — `nvidia.cuda` for every switch CUDA needs.
///
/// The switch's own name still works on its own, and still wins: written
/// `=0`, it stays off under the umbrella. That is what makes the umbrella
/// safe to type when one of its parts is the suspect.
pub fn grouped_flag(cmdline: &str, umbrella: &str, key: &str) -> bool {
    if is_off(cmdline, key) {
        return false;
    }
    flag(cmdline, key) || flag(cmdline, umbrella)
}

/// The CPU count `smp=` asks this boot to stop at, or `None` when the command
/// line sets no ceiling and every CPU the firmware reports should come up.
///
/// Three spellings, and they are one knob:
///
/// - `smp=off` (or `=0`, `=false`, `=no`) is `Some(1)`: one CPU, the escape
///   hatch for bringing a suspect machine up single-core without a rebuild.
/// - `smp=<N>` is `Some(N)`, clamped into `1..=MAX_CORE_NUM`. This is the one
///   that was missing: on a machine with twenty hardware threads the only two
///   configurations reachable from the command line were one CPU and twenty,
///   and twenty is what a `-smp 20` QEMU pays for twenty times over — twenty
///   vCPU threads, each taking its own 250 Hz tick, on one host.
/// - nothing, or a value that spells neither a number nor a boolean, is
///   `None`: the default, unchanged.
///
/// **The number is read before the boolean**, which is the whole subtlety
/// here: `smp=1` spells a *true* boolean, so an [`is_off`] test alone reads it
/// as "SMP requested" and brings up every CPU under a log line that says one.
/// `smp=0` spells a false one and means the same as `smp=1`; both land on
/// `Some(1)` rather than on a cap of zero, because the boot CPU is already
/// running by the time anyone can ask and a cap it cannot obey is not a cap.
pub fn smp_limit(cmdline: &str) -> Option<usize> {
    if is_off(cmdline, "smp") {
        return Some(1);
    }
    let n = value(cmdline, "smp").and_then(parse_number)?;
    Some(n.clamp(1, crate::config::MAX_CORE_NUM as u64) as usize)
}

/// `irq_routing=spread|all|boot`: which CPUs shared device interrupts go to
/// (see `zcore_drivers::irq::routing`). `None` when unset or spelled wrong,
/// which keeps the default, `spread`.
///
/// Honoured by the GICv2 (aarch64) and the PLIC (riscv64). x86_64 keeps
/// sending every IOAPIC line and MSI to the boot processor whatever it says.
pub fn irq_routing(cmdline: &str) -> Option<zcore_drivers::irq::routing::IrqRouting> {
    value(cmdline, "irq_routing").and_then(zcore_drivers::irq::routing::parse)
}

/// Apply `irq_routing=` before the interrupt controller is built, and say
/// what is in force. Called by the architectures that honour it.
pub fn apply_irq_routing(cmdline: &str) {
    use zcore_drivers::irq::routing;
    if let Some(r) = irq_routing(cmdline) {
        routing::set_routing(r);
    } else if value(cmdline, "irq_routing").is_some() {
        warn!(
            "irq_routing: unknown value {:?}; keeping {:?} (spread|all|boot)",
            value(cmdline, "irq_routing").unwrap_or(""),
            routing::routing().name()
        );
    }
}

/// The command line out of a NUL-terminated byte string, which is the shape a
/// device tree's `/chosen/bootargs` property has.
///
/// The NUL is not decoration here. [`pairs`] trims ASCII whitespace and a NUL
/// is not whitespace, so `LOG=error:smp=off\0` parses with the value
/// `"off\0"` — which spells no boolean at all, so [`is_off`] says the key was
/// never written and the switch it guards keeps its default. The last flag on
/// the line is the one that gets swallowed, and the last flag on the line is
/// the one somebody just appended to try something.
///
/// `None` when the bytes are not UTF-8.
pub fn from_c_bytes(bytes: &[u8]) -> Option<&str> {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    core::str::from_utf8(&bytes[..end]).ok()
}

/// A `key=BB.DD.F` PCI address (hex, dots), or `None` when the key is absent
/// or its value does not spell one.
///
/// Dots and not colons because `:` already separates the tokens of this line,
/// so `0000:65:00.0` cannot be one of them: `nvidia.monitor=65.00.0` is what
/// Linux writes `0000:65:00.0`. The function is optional (a GPU is function
/// 0), but an unparsable one is a rejection, not a default, and so are extra
/// segments: a pin that does not mean what it says must say nothing.
///
/// The first token whose key is exactly `key` answers, empty or not -- the
/// same "first occurrence" rule as [`value`].
pub fn pci_bdf(cmdline: &str, key: &str) -> Option<(u8, u8, u8)> {
    for tok in cmdline.split([':', ' ', '\t', '\n']) {
        let Some(rest) = tok.strip_prefix(key).and_then(|r| r.strip_prefix('=')) else {
            continue;
        };
        if rest.is_empty() {
            continue;
        }
        let mut parts = rest.split('.');
        let bus = u8::from_str_radix(parts.next()?, 16).ok()?;
        let dev = u8::from_str_radix(parts.next()?, 16).ok()?;
        let func = match parts.next() {
            Some(p) => u8::from_str_radix(p, 16).ok()?,
            None => 0,
        };
        if parts.next().is_some() {
            return None;
        }
        return Some((bus, dev, func));
    }
    None
}

/// The physical address of a device tree blob to probe, from `dtb=0x…`.
///
/// This is a hatch, and it exists because of what the aarch64 boot does not
/// have. `rayboot`, the UEFI loader, is a precompiled binary whose
/// `Aarch64BootInfo` carries a command line, a firmware type, a UART base, a
/// GIC base and an offset --- and **no device tree pointer**. The firmware of
/// a Raspberry Pi does load a blob into memory and the `virt` machine of QEMU
/// puts one at the bottom of RAM, but nothing passes either address on, so the
/// only way in is for whoever knows where it was left to say so.
///
/// Three things are refused rather than taken:
///
/// - **zero**, which is what an address nobody filled in reads as;
/// - an address **not aligned to 8**, because the spec requires the blob to be
///   8-byte aligned and the reservation block in it is read as pairs of `u64`;
/// - anything `parse_number` does not read as a whole number --- see the long
///   note on it about what a truncating parser does to a knob.
///
/// A number that passes is still only a number. Nothing here says it is
/// mapped, let alone that a blob is there: that is
/// `zcore_drivers::utils::devicetree::check_fdt_header`'s job, and it is why
/// that check exists.
pub fn dtb_paddr(cmdline: &str) -> Option<usize> {
    let spelled = value(cmdline, "dtb")?;
    let paddr = core::convert::TryFrom::try_from(parse_number(spelled)?).ok()?;
    let paddr: usize = paddr;
    if paddr == 0 || !paddr.is_multiple_of(8) {
        return None;
    }
    Some(paddr)
}

/// The user-facing `nvidia.*` boot parameters, read in one place.
///
/// On Linux these would be the parameters of the `nvidia`/`nouveau` modules
/// (`/sys/module/nvidia/parameters/`), each parsed once by `kernel/params.c`
/// and then consulted as a variable. This is that: every subsystem asks this
/// struct instead of growing its own `cmdline` lookup, so the DRM core, the
/// boot path and `/sys/module` cannot disagree about what a flag means.
///
/// These are what the line *asked for*. What the kernel then managed to apply
/// (a `nouveau_uapi` with no card able to serve it, say) is the subsystem's
/// to answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NvidiaParams {
    /// `nvidia.cuda`: every switch CUDA needs (`nvidiactl`, `uvm`), in one go.
    pub cuda: bool,
    /// `nvidia.nouveau_uapi`: the DRM node speaks nouveau's uAPI, so Mesa's
    /// nouveau/NVK/zink drivers (and a labwc on top) run on the card.
    pub nouveau_uapi: bool,
    /// `nvidia.multigpu`: bring up every compatible NVIDIA card, not only the
    /// one with the monitor.
    pub multigpu: bool,
    /// `nvidia.hwcursor`: the display engine's cursor plane draws the pointer.
    pub hwcursor: bool,
    /// `nvidia.nvkms`: load nvidia-modeset and give it every RM-attached GPU,
    /// as `nvidia-drm.modeset=1` does in Linux. See `docs/README-nvkms-port.md`.
    pub nvkms: bool,
    /// `nvidia.monitor=BB.DD.F`: the card that drives the display (`card0`).
    pub monitor: Option<(u8, u8, u8)>,
    /// `nvidia.compute=BB.DD.F`: the card that owns compute.
    pub compute: Option<(u8, u8, u8)>,
    /// `nvidia.wlr_vulkan` / `wlr_gles2` / `wlr_pixman`: the wlroots renderer
    /// the session picks. Read by the session scripts from `/proc/cmdline`;
    /// here so `/sys/module` can show them too.
    pub wlr_vulkan: bool,
    pub wlr_gles2: bool,
    pub wlr_pixman: bool,
}

impl NvidiaParams {
    pub fn parse(cmdline: &str) -> Self {
        Self {
            cuda: flag(cmdline, "nvidia.cuda"),
            nouveau_uapi: flag(cmdline, "nvidia.nouveau_uapi"),
            multigpu: flag(cmdline, "nvidia.multigpu"),
            hwcursor: flag(cmdline, "nvidia.hwcursor"),
            nvkms: flag(cmdline, "nvidia.nvkms"),
            monitor: pci_bdf(cmdline, "nvidia.monitor"),
            compute: pci_bdf(cmdline, "nvidia.compute"),
            wlr_vulkan: flag(cmdline, "nvidia.wlr_vulkan"),
            wlr_gles2: flag(cmdline, "nvidia.wlr_gles2"),
            wlr_pixman: flag(cmdline, "nvidia.wlr_pixman"),
        }
    }

    /// The parameters of this boot. Parses on every call (the command line is
    /// an allocated `String`), so a hot path latches the field it needs.
    pub fn boot() -> Self {
        Self::parse(&crate::boot::cmdline())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn noavx512_keeps_avx2() {
        use super::avx_disabled;
        assert_eq!(avx_disabled("LOG=warn:noavx512"), (false, true));
        assert_eq!(avx_disabled("avx512=off"), (false, true));
        assert_eq!(avx_disabled("noavx"), (true, false));
        assert_eq!(avx_disabled("avx=off:noavx512"), (true, true));
        assert_eq!(avx_disabled("avx=on:avx512=1"), (false, false));
        assert_eq!(avx_disabled(""), (false, false));
    }

    // ── NvidiaParams ────────────────────────────────────────────────────────

    #[test]
    fn the_gem_is_userspaces_unless_the_boot_keeps_it() {
        assert!(user_macb(""));
        assert!(!user_macb("umacb=kernel"));
        assert!(!user_macb("zircon.gateway=0"));
    }

    #[test]
    fn the_d1s_gmac_is_userspaces_unless_the_boot_keeps_it() {
        assert!(user_sunxi_gmac(""));
        assert!(!user_sunxi_gmac("ugmac=kernel"));
        assert!(!user_sunxi_gmac("zircon.gateway=0"));
    }

    #[test]
    fn the_genet_is_userspaces_unless_the_boot_keeps_it() {
        assert!(user_genet(""));
        assert!(user_genet("ugenet=user"));
        assert!(!user_genet("ugenet=kernel"));
        assert!(!user_genet("zircon.gateway=0"));
    }

    #[test]
    fn nvidia_params_read_the_five_user_flags() {
        let p = NvidiaParams::parse(
            "LOG=warn:nvidia.cuda:nvidia.nouveau_uapi:nvidia.multigpu:\
             nvidia.hwcursor=1:nvidia.monitor=65.00.0:ROOT=/dev/sda2",
        );
        assert!(p.cuda && p.nouveau_uapi && p.multigpu && p.hwcursor);
        assert_eq!(p.monitor, Some((0x65, 0, 0)));
        assert_eq!(p.compute, None);
    }

    #[test]
    fn nvidia_params_default_to_off_and_honour_eq_zero() {
        assert_eq!(NvidiaParams::parse("LOG=warn"), NvidiaParams::default());
        let p = NvidiaParams::parse("nvidia.hwcursor=0:nvidia.cuda=off");
        assert!(!p.hwcursor && !p.cuda);
    }

    #[test]
    fn nvkms_is_its_own_flag() {
        assert!(NvidiaParams::parse("LOG=warn:nvidia.nvkms=1").nvkms);
        assert!(!NvidiaParams::parse("nvidia.nvkms=0").nvkms);
        assert!(!NvidiaParams::parse("nvidia.nvkmsx").nvkms);
    }

    #[test]
    fn the_wlroots_renderer_flags_keep_working_alongside() {
        let p = NvidiaParams::parse("nvidia.nouveau_uapi:nvidia.wlr_vulkan");
        assert!(p.nouveau_uapi && p.wlr_vulkan && !p.wlr_gles2 && !p.wlr_pixman);
    }

    #[test]
    fn a_pci_bdf_is_hex_with_an_optional_function() {
        assert_eq!(
            pci_bdf("nvidia.monitor=65.00.0", "nvidia.monitor"),
            Some((0x65, 0, 0))
        );
        assert_eq!(
            pci_bdf("nvidia.monitor=0a.1f", "nvidia.monitor"),
            Some((0x0a, 0x1f, 0))
        );
        assert_eq!(pci_bdf("nvidia.monitor=65.00.zz", "nvidia.monitor"), None);
        assert_eq!(pci_bdf("nvidia.monitor=65.00.0.1", "nvidia.monitor"), None);
        assert_eq!(pci_bdf("nvidia.monitored=65.00.0", "nvidia.monitor"), None);
        assert_eq!(pci_bdf("nvidia.monitor", "nvidia.monitor"), None);
    }

    use super::*;
    use alloc::vec::Vec;

    /// The line a live Eclipse actually boots with.
    const REAL: &str = "LOG=error:TERM=xterm-256color:console.shell=true:\
                        virtcon.disable=true:ROOT=/dev/sda2";

    // ── the reason this module exists ───────────────────────────────────────

    #[test]
    fn a_flag_turned_off_is_off() {
        // `contains` answers yes to the flag's own `=0`, so every switch
        // spelled that way turned ON when it was explicitly turned off.
        for off in ["0", "false", "off", "no", "OFF", "False"] {
            let line = alloc::format!("LOG=error:nvidia.hwcursor={off}");
            assert!(line.contains("nvidia.hwcursor"), "the old test says yes");
            assert!(!flag(&line, "nvidia.hwcursor"), "spelled {}", off);
        }
    }

    #[test]
    fn a_flag_turned_on_is_on() {
        for on in ["", "=", "=1", "=true", "=on", "=yes", "=ON", "=True"] {
            let line = alloc::format!("LOG=error:nvidia.hwcursor{on}:ROOT=/dev/sda2");
            assert!(flag(&line, "nvidia.hwcursor"), "spelled {:?}", on);
        }
    }

    #[test]
    fn a_bootargs_property_keeps_its_last_flag() {
        // A device tree hands the command line over NUL-terminated, and the
        // flag that the NUL lands on is the last one written — which is the
        // one somebody just added to try something.
        let raw = b"LOG=error:smp=off\0";
        let line = from_c_bytes(raw).expect("valid utf-8");
        assert_eq!(line, "LOG=error:smp=off");
        assert!(is_off(line, "smp"), "the flag the NUL was stuck to");
        assert!(
            !is_off(core::str::from_utf8(raw).unwrap(), "smp"),
            "and this is what happens without the strip: the value reads \
             \"off\\0\", which spells no boolean, so the key looks unwritten"
        );
    }

    #[test]
    fn a_bootargs_property_without_a_terminator_is_still_a_command_line() {
        assert_eq!(from_c_bytes(b"LOG=error"), Some("LOG=error"));
        assert_eq!(from_c_bytes(b""), Some(""));
        assert_eq!(from_c_bytes(b"\0"), Some(""));
        assert_eq!(from_c_bytes(&[0xff, 0xfe]), None, "not utf-8");
    }

    #[test]
    fn a_bootargs_property_is_cut_at_the_first_nul_and_not_the_last() {
        // A property can carry more than one NUL. A blob author who wrote the
        // bootargs as a device-tree string *list* gets one per string, and a
        // fixed-size buffer filled in by an earlier stage gets the rest as
        // padding. Cutting at the last NUL instead of the first puts one back
        // *inside* the line, and the flag it lands on is the last one written
        // -- the same swallowed flag this function exists to prevent, one step
        // further out. With one NUL the two rules give the same answer, which
        // is why nothing above tells them apart.
        let list = b"LOG=error:smp=off\0console.shell=true\0";
        assert_eq!(from_c_bytes(list), Some("LOG=error:smp=off"));
        assert!(is_off(from_c_bytes(list).unwrap(), "smp"), "la lista");

        let padded = b"LOG=error:smp=off\0\0\0\0";
        assert_eq!(from_c_bytes(padded), Some("LOG=error:smp=off"));
        assert!(is_off(from_c_bytes(padded).unwrap(), "smp"), "el relleno");

        // And what is past the first NUL is not looked at at all, so padding
        // that is not UTF-8 does not make the whole line unreadable.
        assert_eq!(from_c_bytes(b"smp=off\0\xff\xfe"), Some("smp=off"));
    }

    #[test]
    fn a_flag_name_inside_a_longer_key_is_not_that_flag() {
        // `contains("smp=off")` is yes for `nosmp=off`, and
        // `contains("noturbo")` is yes for `turbo=noturbo`.
        assert!(!flag("nosmp=off", "smp"));
        assert!(!flag("LOG=error:nvidia.hwcursorx", "nvidia.hwcursor"));
        assert!(!flag("xconsole.overgraphics", "console.overgraphics"));
    }

    #[test]
    fn a_flag_name_inside_somebody_elses_value_is_not_that_flag() {
        // `ROOT=` carries a device path the installer substitutes, and `TERM=`
        // a terminal name; neither is a place to look for a flag.
        assert!(!flag("ROOT=/dev/disk/by-id/smp=on-part2", "smp"));
        assert!(!flag("TERM=noturbo", "noturbo"));
        assert_eq!(value("TERM=noturbo", "noturbo"), None);
    }

    #[test]
    fn a_bare_key_is_findable() {
        // The map `boot_options` built dropped every key with no `=`, so a
        // bare flag could not be looked up in it at all -- which is why the
        // call sites reached for `contains`.
        assert_eq!(
            value("LOG=error:console.overgraphics", "console.overgraphics"),
            Some("")
        );
        assert!(flag(
            "LOG=error:console.overgraphics",
            "console.overgraphics"
        ));
    }

    #[test]
    fn absent_and_off_are_different_answers() {
        assert_eq!(value(REAL, "nvidia.hwcursor"), None);
        assert_eq!(value("nvidia.hwcursor=0", "nvidia.hwcursor"), Some("0"));
        assert!(!flag(REAL, "nvidia.hwcursor"));
        assert!(!flag("nvidia.hwcursor=0", "nvidia.hwcursor"));
    }

    // ── the real command line ───────────────────────────────────────────────

    #[test]
    fn the_shipped_command_line_reads_as_written() {
        assert_eq!(value(REAL, "LOG"), Some("error"));
        assert_eq!(value(REAL, "TERM"), Some("xterm-256color"));
        assert_eq!(value(REAL, "ROOT"), Some("/dev/sda2"));
        assert!(flag(REAL, "console.shell"));
        assert!(flag(REAL, "virtcon.disable"));
    }

    #[test]
    fn a_root_device_keeps_its_slashes_and_colons_are_the_only_separator() {
        assert_eq!(
            value("ROOT=/dev/nvme0n1p3:LOG=info", "ROOT"),
            Some("/dev/nvme0n1p3")
        );
    }

    #[test]
    fn a_value_may_hold_an_equals_sign() {
        // `INIT=/sbin/init?--flag=1` and the like: only the first `=` splits.
        assert_eq!(
            value("INIT=/sbin/init?--x=1", "INIT"),
            Some("/sbin/init?--x=1")
        );
    }

    #[test]
    fn keys_are_case_insensitive_and_values_are_not() {
        assert_eq!(value("log=Error", "LOG"), Some("Error"));
        assert_eq!(value("LOG=Error", "log"), Some("Error"));
        assert_eq!(value(REAL, "root"), Some("/dev/sda2"));
    }

    #[test]
    fn surrounding_spaces_are_not_part_of_the_key_or_the_value() {
        assert_eq!(
            value("  LOG  =  info  : ROOT = /dev/sda2 ", "LOG"),
            Some("info")
        );
        assert_eq!(
            value("  LOG  =  info  : ROOT = /dev/sda2 ", "ROOT"),
            Some("/dev/sda2")
        );
    }

    // ── shape ───────────────────────────────────────────────────────────────

    #[test]
    fn a_repeated_key_answers_with_the_first_one() {
        // Which is what the bootloader does with this same string; the map in
        // `boot_options` kept the last, so the two disagreed.
        assert_eq!(value("LOG=info:LOG=debug", "LOG"), Some("info"));
        assert!(flag("x=on:x=off", "x"));
    }

    #[test]
    fn an_empty_or_separator_only_line_has_no_pairs() {
        assert_eq!(pairs("").count(), 0);
        assert_eq!(pairs(":::").count(), 0);
        assert_eq!(pairs("  :  ").count(), 0);
        assert_eq!(value("", "LOG"), None);
    }

    #[test]
    fn empty_stretches_between_separators_are_skipped_not_counted() {
        let got: Vec<_> = pairs("::LOG=info::ROOT=/dev/sda2:").collect();
        assert_eq!(got, [("LOG", "info"), ("ROOT", "/dev/sda2")]);
    }

    #[test]
    fn pairs_keep_the_order_they_were_written_in() {
        let got: Vec<_> = pairs(REAL).map(|(k, _)| k).collect();
        assert_eq!(
            got,
            ["LOG", "TERM", "console.shell", "virtcon.disable", "ROOT"]
        );
    }

    #[test]
    fn a_bare_key_and_a_key_with_an_empty_value_read_alike() {
        assert_eq!(value("a:b=", "a"), Some(""));
        assert_eq!(value("a:b=", "b"), Some(""));
    }

    // ── is_off ──────────────────────────────────────────────────────────────

    #[test]
    fn a_kill_switch_fires_only_when_it_was_written() {
        // `FORKGATHER=0` and friends: default on, and the `=0` is the whole
        // switch. `!flag` would fire on every boot that never mentioned it.
        assert!(is_off("FORKGATHER=0", "FORKGATHER"));
        assert!(!is_off(REAL, "FORKGATHER"));
        assert!(!is_off("FORKGATHER=1", "FORKGATHER"));
        assert!(!is_off("FORKGATHER", "FORKGATHER"));
    }

    #[test]
    fn a_kill_switch_takes_every_spelling_of_off() {
        for off in ["0", "false", "off", "no", "OFF"] {
            let line = alloc::format!("LOG=error:smp={off}");
            assert!(is_off(&line, "smp"), "spelled {}", off);
        }
    }

    #[test]
    fn a_kill_switch_ignores_a_value_that_spells_neither() {
        // Silently switching off on a typo is the same failure as silently
        // switching on, in the other direction.
        assert!(!is_off("smp=offf", "smp"));
        assert!(!is_off("smp=banana", "smp"));
    }

    #[test]
    fn an_umbrella_turns_on_every_switch_it_groups() {
        let line = "LOG=error:nvidia.cuda:ROOT=/dev/sda2";
        assert!(grouped_flag(line, "nvidia.cuda", "nvidia.nvidiactl"));
        assert!(grouped_flag(line, "nvidia.cuda", "nvidia.uvm"));
    }

    #[test]
    fn a_grouped_switch_still_works_by_its_own_name() {
        let line = "LOG=error:nvidia.uvm";
        assert!(grouped_flag(line, "nvidia.cuda", "nvidia.uvm"));
        assert!(
            !grouped_flag(line, "nvidia.cuda", "nvidia.nvidiactl"),
            "naming one part turns on that part only"
        );
    }

    #[test]
    fn a_grouped_switch_turned_off_by_name_stays_off_under_its_umbrella() {
        let line = "nvidia.cuda:nvidia.uvm=0";
        assert!(!grouped_flag(line, "nvidia.cuda", "nvidia.uvm"));
        assert!(grouped_flag(line, "nvidia.cuda", "nvidia.nvidiactl"));
    }

    #[test]
    fn a_grouped_switch_is_off_with_no_umbrella_or_an_umbrella_turned_off() {
        assert!(!grouped_flag(REAL, "nvidia.cuda", "nvidia.uvm"));
        for umbrella in ["nvidia.cuda=0", "nvidia.cuda=off", "nvidia.cuda=banana"] {
            assert!(
                !grouped_flag(umbrella, "nvidia.cuda", "nvidia.uvm"),
                "{}",
                umbrella
            );
        }
        assert!(
            grouped_flag("nvidia.cuda=0:nvidia.uvm", "nvidia.cuda", "nvidia.uvm"),
            "an umbrella turned off does not turn off what was named"
        );
    }

    #[test]
    fn off_and_not_on_are_different_questions() {
        assert!(!flag(REAL, "FORKGATHER") && !is_off(REAL, "FORKGATHER"));
    }

    // ── parse_bool ──────────────────────────────────────────────────────────

    #[test]
    fn parse_bool_knows_both_spellings() {
        for y in ["1", "true", "on", "yes", "TRUE", "On", "YES"] {
            assert_eq!(parse_bool(y), Some(true), "{}", y);
        }
        for n in ["0", "false", "off", "no", "FALSE", "Off", "NO"] {
            assert_eq!(parse_bool(n), Some(false), "{}", n);
        }
    }

    #[test]
    fn parse_bool_refuses_what_is_not_a_boolean() {
        for other in ["", "banana", "2", "-1", "onward", "of", "ye"] {
            assert_eq!(parse_bool(other), None, "{}", other);
        }
    }

    // ── parse_number ──────────────────────────────────────────────────────────────

    #[test]
    fn parse_number_reads_the_count_a_knob_is_written_with() {
        assert_eq!(parse_number("0"), Some(0));
        assert_eq!(parse_number("3"), Some(3));
        assert_eq!(parse_number("20000000"), Some(20_000_000));
        assert_eq!(parse_number("18446744073709551615"), Some(u64::MAX));
    }

    #[test]
    fn dtb_reads_the_address_a_blob_was_left_at() {
        // The bottom of RAM on the `virt` machine, and where the firmware of
        // a Pi 4 puts it.
        // The options of this command line are separated by `:`, not by
        // spaces --- see the note on `pairs`.
        assert_eq!(dtb_paddr("LOG=info:dtb=0x40000000"), Some(0x4000_0000));
        assert_eq!(dtb_paddr("dtb=0x2eff7800"), Some(0x2eff_7800));
        // Decimal too, because `parse_number` takes both and a knob written
        // by hand is written either way.
        assert_eq!(dtb_paddr("dtb=1073741824"), Some(0x4000_0000));
        // Order and neighbours do not matter: it is a key lookup, not a
        // `contains`.
        assert_eq!(dtb_paddr("dtb=0x40000008:smp=off"), Some(0x4000_0008));
        assert_eq!(dtb_paddr("nodtb=0x40000000"), None);
        // And a value with a space in it is one value, not two options, so a
        // command line written the wrong way reads as nothing rather than as
        // an address somebody did not mean.
        assert_eq!(dtb_paddr("dtb=0x40000000 smp=off"), None);
    }

    #[test]
    fn dtb_refuses_an_address_nobody_filled_in() {
        // Zero is what an unset field reads as, and the one value that is
        // certainly not a blob. Taking it would hand `check_fdt_header` a
        // null pointer to read 40 bytes from.
        assert_eq!(dtb_paddr("dtb=0"), None);
        assert_eq!(dtb_paddr("dtb=0x0"), None);
        // And an absent or empty value is not an address either.
        assert_eq!(dtb_paddr("LOG=info"), None);
        assert_eq!(dtb_paddr("dtb"), None);
        assert_eq!(dtb_paddr("dtb="), None);
    }

    #[test]
    fn dtb_refuses_an_address_a_blob_cannot_sit_at() {
        // The spec requires the blob to be 8-byte aligned, and the
        // reservation block inside it is read as pairs of `u64`.
        assert_eq!(dtb_paddr("dtb=0x40000004"), None);
        assert_eq!(dtb_paddr("dtb=0x40000001"), None);
        assert_eq!(dtb_paddr("dtb=0x40000008"), Some(0x4000_0008));
    }

    #[test]
    fn dtb_refuses_what_is_not_a_number_rather_than_truncating_it() {
        // `0x40000000bananas` read as `0x40000000` would be an address the
        // user never wrote, and one that happens to look right.
        assert_eq!(dtb_paddr("dtb=0x40000000bananas"), None);
        assert_eq!(dtb_paddr("dtb=bottom-of-ram"), None);
        assert_eq!(dtb_paddr("dtb=0x"), None);
    }

    #[test]
    fn parse_number_reads_the_hex_a_threshold_is_written_in() {
        // Twenty million in the spelling somebody reaching for a round number
        // actually types.
        assert_eq!(parse_number("0x4000000"), Some(0x400_0000));
        assert_eq!(parse_number("0X4000000"), Some(0x400_0000));
        assert_eq!(parse_number("0xdeadbeef"), Some(0xdead_beef));
        assert_eq!(parse_number("0xDEADBEEF"), Some(0xdead_beef));
        assert_eq!(parse_number("0x0"), Some(0));
    }

    #[test]
    fn parse_number_refuses_what_is_not_a_number_rather_than_truncating_it() {
        // The whole reason this function exists. `take_while(is_ascii_digit)`
        // answers each of these with the digits it happens to start with, so
        // the knob takes a value nobody wrote -- and for the first one that
        // value is `0`, which restores the very default the knob was written
        // to lower.
        for not_a_number in ["0x4000000", "8spins", "20000000:LOG=info", "5 "] {
            let truncated: alloc::string::String = not_a_number
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            assert!(
                truncated.parse::<u64>().is_ok(),
                "the old parser read {:?} as {:?}",
                not_a_number,
                truncated
            );
        }
        for spelled in [
            "8spins",
            "20000000:LOG=info",
            "",
            "banana",
            "-1",
            "0x",
            "0xg",
            " ",
        ] {
            assert_eq!(parse_number(spelled), None, "{:?}", spelled);
        }
        // The first one is missing from that list on purpose: a hexadecimal is
        // a number, so this reads it instead of refusing it -- and reads it as
        // the number it is rather than as the `0` the truncation made of it.
        assert_eq!(parse_number("0x4000000"), Some(0x400_0000));
    }

    #[test]
    fn parse_number_refuses_a_count_too_big_to_be_one() {
        // Not wrapped: a count that does not fit is not a smaller count.
        assert_eq!(parse_number("18446744073709551616"), None);
        assert_eq!(parse_number("0x10000000000000000"), None);
    }

    #[test]
    fn a_threshold_survives_the_trip_through_a_command_line() {
        // `value` then `parse_number` is the shape the call sites use, the same
        // way `power.rs` composes `value` with `parse_bool`. The colon is what
        // ends the number, and `value` is what knows that.
        let line = "LOG=error:DEADLOCKSPINS=20000000:ROOT=/dev/sda2";
        assert_eq!(
            value(line, "DEADLOCKSPINS").and_then(parse_number),
            Some(20_000_000)
        );
        // A key nobody wrote and a key written with nonsense are both `None`
        // here, which is why a call site that wants to report the second one
        // asks `value` first.
        assert_eq!(value(line, "TLBHAMMER").and_then(parse_number), None);
        assert_eq!(value("DEADLOCKSPINS=lots", "DEADLOCKSPINS"), Some("lots"));
        assert_eq!(
            value("DEADLOCKSPINS=lots", "DEADLOCKSPINS").and_then(parse_number),
            None
        );
    }

    #[test]
    fn the_spaces_a_person_leaves_around_a_number_are_not_part_of_it() {
        // `value` trims, so this reads; the old parser saw a space where it
        // wanted a digit and took the key to be absent.
        assert_eq!(
            value("LOG=error: DEADLOCKSPINS = 20000000 ", "DEADLOCKSPINS").and_then(parse_number),
            Some(20_000_000)
        );
    }

    #[test]
    fn a_knob_name_inside_a_longer_key_is_not_that_knob() {
        // The substring split had no notion of a key, so a knob could be read
        // out of a longer one -- or out of somebody else's value.
        assert!(
            "X.DEADLOCKSPINS=9".contains("DEADLOCKSPINS="),
            "the old way"
        );
        assert_eq!(value("X.DEADLOCKSPINS=9", "DEADLOCKSPINS"), None);
        assert_eq!(
            value("ROOT=/dev/by-id/DEADLOCKSPINS=9", "DEADLOCKSPINS"),
            None
        );
    }

    #[test]
    fn a_value_that_spells_neither_is_not_an_affirmation() {
        // A typo that silently enables a hardware path is worse than one that
        // silently does not.
        assert!(!flag("nvidia.hwcursor=banana", "nvidia.hwcursor"));
        assert!(!flag("nvidia.hwcursor=onward", "nvidia.hwcursor"));
        assert_eq!(
            value("nvidia.hwcursor=banana", "nvidia.hwcursor"),
            Some("banana")
        );
    }

    // ── the CPU-count ceiling ───────────────────────────────────────────────

    #[test]
    fn the_network_card_goes_to_userspace_unless_the_boot_wants_none_there() {
        // Nothing said: the card, unasked.
        assert_eq!(user_devices("LOG=warn:ROOT=/dev/vda"), (None, true));
        assert_eq!(user_devices(""), (None, true));
        // What `udriver=` says is passed on as it is written.
        assert_eq!(
            user_devices("LOG=warn:udriver=virtio-blk@1,virtio-net@0"),
            (Some("virtio-blk@1,virtio-net@0"), true)
        );
        // An address for the stack, or the kernel's stack for the card: it
        // is left to userspace all the same.
        assert!(user_devices("unetstack=10.0.9.15/24").1);
        assert!(user_devices("unetstack=dhcp:zircon.gateway=1").1);
        assert!(user_devices("unetstack=kernel").1);
        // No stack for it, or no gateway to claim it through: not unasked.
        assert_eq!(user_devices("LOG=warn:unetstack=none"), (None, false));
        assert_eq!(user_devices("zircon.gateway=0"), (None, false));
        assert_eq!(
            user_devices("udriver=virtio-net@0:unetstack=none"),
            (Some("virtio-net@0"), false)
        );
        // A word that only ends like it says nothing.
        assert!(user_devices("notunetstack=none").1);
        // The stack process has the kernel's card: the virtio one is not
        // left for it unasked, and is if the boot names it.
        assert_eq!(user_devices("LOG=warn:unetcard=kernel"), (None, false));
        assert_eq!(
            user_devices("udriver=virtio-net@0:unetcard=kernel"),
            (Some("virtio-net@0"), false)
        );
        assert!(user_devices("unetcard=virtio").1);
        assert!(user_xhci("LOG=warn"));
        assert!(!user_xhci("LOG=warn:uxhci=kernel"));
        assert!(!user_xhci("zircon.gateway=0"));
        assert!(user_xhci("uxhci=user"));
    }

    #[test]
    fn the_first_e1000e_is_the_stack_process_s_unless_the_boot_keeps_it() {
        assert!(user_e1000e("LOG=warn:ROOT=/dev/vda"));
        assert!(user_e1000e("unetstack=10.0.2.15/24"));
        // The word that kept the kernel's own stack says nothing now.
        assert!(user_e1000e("unetstack=kernel"));
        // No stack, the loan, or no gateway.
        assert!(!user_e1000e("unetstack=none"));
        assert!(!user_e1000e("unetcard=kernel"));
        assert!(!user_e1000e("zircon.gateway=0"));
    }

    #[test]
    fn the_first_hda_is_userspace_s_on_every_boot_with_a_gateway() {
        assert!(user_hda(""));
        assert!(
            user_hda("LOG=warn:uhda=kernel"),
            "uhda=kernel says nothing now"
        );
        assert!(!user_hda("zircon.gateway=0"));
        assert!(user_hdmi(""));
        assert!(!user_hdmi("LOG=warn:uhdmi=kernel"));
        assert_eq!(retired("uhda=kernel").count(), 1);
    }

    #[test]
    fn input_is_userspace_s_whatever_the_boot_says_but_with_no_gateway() {
        assert!(user_input(""));
        assert!(user_input("uinput=kernel:ups2=kernel"));
        assert!(!user_input("zircon.gateway=0"));
    }

    #[test]
    fn the_words_that_kept_input_in_the_kernel_are_found_to_be_warned_about() {
        let said: alloc::vec::Vec<_> = retired("LOG=warn:uinput=kernel:ups2=kernel").collect();
        assert_eq!(said, [("uinput", "kernel"), ("ups2", "kernel")]);
        assert_eq!(retired("uinput=user:notups2=kernel").count(), 0);
    }

    #[test]
    fn a_command_line_that_says_nothing_about_smp_sets_no_ceiling() {
        assert_eq!(smp_limit("LOG=info"), None);
        assert_eq!(smp_limit(""), None);
    }

    #[test]
    fn every_spelling_of_off_asks_for_one_cpu() {
        for line in [
            "smp=off",
            "smp=0",
            "smp=false",
            "smp=no",
            "LOG=info:smp=off",
        ] {
            assert_eq!(smp_limit(line), Some(1), "{line}");
        }
    }

    /// The one zero that is not a spelling of off, and the only way to reach
    /// the clamp's lower bound at all.
    ///
    /// `smp=0` never gets there: `0` spells off, so the boolean read above
    /// answers one CPU and returns before the clamp. `0x0` spells no boolean,
    /// so it goes on to [`parse_number`], which reads it as zero -- and a
    /// ceiling of zero CPUs is a machine that brings up none, on the one
    /// architecture that asks this function for its count (`/chosen/bootargs`
    /// on riscv64). The upper bound has a test of its own below; this end had
    /// nothing, and `clamp(0, ..)` survived the whole suite.
    #[test]
    fn the_one_zero_that_is_not_a_boolean_is_still_one_cpu() {
        assert_eq!(parse_bool("0x0"), None, "why this one reaches the clamp");
        assert_eq!(parse_number("0x0"), Some(0));
        assert_eq!(smp_limit("smp=0x0"), Some(1));
        assert_eq!(smp_limit("smp=0X0"), Some(1));
        assert_eq!(smp_limit("LOG=info:smp=0x0"), Some(1));
    }

    #[test]
    fn a_ceiling_of_one_is_read_as_one_and_not_as_a_true_boolean() {
        // THE bug this function exists to not have: `parse_bool("1")` is
        // `Some(true)`, so reading the boolean first turns `smp=1` into "SMP
        // requested" and brings up all twenty CPUs under a log line saying
        // one.
        assert_eq!(parse_bool("1"), Some(true), "why the order matters");
        assert_eq!(smp_limit("smp=1"), Some(1));
    }

    #[test]
    fn a_number_is_the_cpu_count_including_the_boot_cpu() {
        assert_eq!(smp_limit("smp=2"), Some(2));
        assert_eq!(smp_limit("smp=6"), Some(6));
        assert_eq!(smp_limit("LOG=warn:smp=2:VARIANT=minimal"), Some(2));
    }

    #[test]
    fn a_ceiling_above_what_the_tables_hold_clamps_to_what_they_hold() {
        // A ceiling that promises more slots than the per-CPU tables have is
        // not a ceiling.
        let max = crate::config::MAX_CORE_NUM;
        assert_eq!(smp_limit("smp=4096"), Some(max));
        assert_eq!(smp_limit(&alloc::format!("smp={max}")), Some(max));
    }

    #[test]
    fn a_value_that_spells_no_number_and_no_boolean_sets_no_ceiling() {
        // Same rule as every other knob here: a typo means nothing, never
        // something else. `smp=on` is the default spelled out loud.
        assert_eq!(smp_limit("smp=banana"), None);
        assert_eq!(smp_limit("smp=2cpus"), None);
        assert_eq!(smp_limit("smp=on"), None);
        assert_eq!(smp_limit("smp=true"), None);
        assert_eq!(smp_limit("smp"), None);
    }

    #[test]
    fn the_ceiling_is_read_from_a_device_trees_nul_terminated_bootargs() {
        // riscv64 reads it out of `/chosen/bootargs`, where the last flag on
        // the line carries the NUL -- which spells no number and no boolean,
        // so without `from_c_bytes` the ceiling would read as unset.
        let raw = b"LOG=warn:smp=2\0";
        let line = from_c_bytes(raw).unwrap();
        assert_eq!(smp_limit(line), Some(2));
        assert_eq!(
            smp_limit(core::str::from_utf8(raw).unwrap()),
            None,
            "the NUL the stripper is for"
        );
    }
}

/// The aarch64 boot cannot read the command line off the bootloader's own
/// allocation after it has dropped the mapping that reaches it.
///
/// `zCore::platform::aarch64::rust_main` fills `KernelConfig.cmdline` with
/// `rayboot`'s `&'static str`: its bytes sit low in RAM (`0x785x_xxxx` under
/// the QEMU `virt` machine), in the half of the address space TTBR0_EL1
/// translates. `bare::arch::aarch64::vm::init` writes 0 into TTBR0_EL1 when it
/// activates the kernel page table, and `bare::boot::primary_init` calls that
/// (`activate_kernel_page_table`) BEFORE `arch::primary_init`. So from
/// `arch::primary_init` on, `KCONFIG.cmdline` is a dangling slice and touching
/// one byte of it is a kernel page fault with no thread to blame and no `rip`:
///
/// ```text
/// [KERNEL PAGE FAULT] vaddr=0x78525ba7 is a user-half address in a kernel
///                     code slot ... flags=READ rip=0x0
/// [KERNEL PAGE FAULT] re-entrant fault while diagnosing — halting
/// ```
///
/// `primary_init_early` copies the line into the owned `CMDLINE` precisely so
/// that everything after activation has something to read, and this is a
/// source check rather than a runtime one because the code that must not do it
/// is `target_arch = "aarch64"` only: no host test can execute it, and the one
/// machine that would catch it is CI's emulator, where the symptom is a 60 s
/// timeout per case with the kernel dead before its first log line.
#[cfg(test)]
mod aarch64_boot_cmdline_tests {
    /// Everything `arch::primary_init` reaches on aarch64 lives in these two
    /// files; a third would have to be added here with it.
    const AFTER_ACTIVATION: [&str; 2] = [
        include_str!("../bare/arch/aarch64/drivers.rs"),
        include_str!("../bare/arch/aarch64/smp.rs"),
    ];

    #[test]
    fn nothing_the_aarch64_primary_init_reaches_reads_kconfig_cmdline() {
        for src in AFTER_ACTIVATION {
            for (n, line) in src.lines().enumerate() {
                // Prose about the field is fine; a use of it is not.
                let code = line.split("//").next().unwrap_or("");
                assert!(
                    !code.contains("KCONFIG.cmdline"),
                    "line {} reads KCONFIG.cmdline after TTBR0_EL1 has been \
                     cleared, which faults on its first byte: {}. Use \
                     `super::cmdline()`, the owned copy.",
                    n + 1,
                    line.trim()
                );
            }
        }
    }

    /// And the copy is still what `probe_devicetree` asks for. The assertion
    /// above only says what it must not read.
    #[test]
    fn probe_devicetree_reads_the_owned_copy() {
        let src = include_str!("../bare/arch/aarch64/drivers.rs");
        let body = src
            .split("fn probe_devicetree() -> Found {")
            .nth(1)
            .expect("probe_devicetree moved");
        assert!(
            body.contains("super::cmdline()"),
            "probe_devicetree no longer takes the command line from the owned copy"
        );
    }
}

#[cfg(test)]
mod irq_routing_tests {
    #[test]
    fn irq_routing_reads_its_three_values_and_nothing_else() {
        use zcore_drivers::irq::routing::IrqRouting;
        assert_eq!(
            super::irq_routing("LOG=warn:irq_routing=all"),
            Some(IrqRouting::All)
        );
        assert_eq!(
            super::irq_routing("irq_routing=boot:smp=4"),
            Some(IrqRouting::Boot)
        );
        assert_eq!(
            super::irq_routing("irq_routing=spread"),
            Some(IrqRouting::Spread)
        );
        assert_eq!(super::irq_routing("irq_routing=nope"), None);
        assert_eq!(super::irq_routing("LOG=warn"), None);
    }
}
