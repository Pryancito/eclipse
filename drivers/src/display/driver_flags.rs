//! The `nvidia.*` switches of the boot line as the kernel's NVIDIA driver
//! was told them, for the same driver in a process (`udrv-nvidia`), which
//! has no boot line of its own: it asks the kernel for them
//! (`ECLIPSE_DRIVER_FLAGS`) and is told them as the kernel's driver was,
//! by the same setters, before any GPU comes up. What the kernel decided
//! from the boot line (a switch another one implies, a default) travels,
//! not the line, so the two drivers cannot read it differently.
//!
//! On the wire: a little-endian `u64` of [`DriverFlags::bits`], then the
//! RM's registry (`nvidia.registry=`) as its `Key=Value;` text.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::convert::TryInto;

use super::nouveau_uapi;
use super::nvidia::{
    comptags, fence_irq, file_ctx, gem_quota, gem_vram, implicit_sync, nvkms_requested, pushbuf,
    vm_bind,
};

/// Each switch, and how it is read and set on this side.
const SWITCHES: [(u64, fn() -> bool, fn(bool)); 20] = [
    (
        NOUVEAU_UAPI,
        nouveau_uapi::requested,
        nouveau_uapi::set_requested,
    ),
    (
        CONSOLE_GSP,
        nouveau_uapi::console_gsp_enabled,
        nouveau_uapi::set_console_gsp_enabled,
    ),
    (
        1 << 2,
        nouveau_uapi::gpu_trace_enabled,
        nouveau_uapi::set_gpu_trace_enabled,
    ),
    (
        1 << 3,
        nouveau_uapi::scanout_gpu_bringup,
        nouveau_uapi::set_scanout_gpu_bringup,
    ),
    (
        HWFLIP,
        nouveau_uapi::hwflip_enabled,
        nouveau_uapi::set_hwflip_enabled,
    ),
    (
        1 << 5,
        nouveau_uapi::surfaceflip_enabled,
        nouveau_uapi::set_surfaceflip_enabled,
    ),
    (
        1 << 6,
        nouveau_uapi::exec_fast_enabled,
        nouveau_uapi::set_exec_fast_enabled,
    ),
    (
        1 << 7,
        nouveau_uapi::compositor_ctx0,
        nouveau_uapi::set_compositor_ctx0,
    ),
    (1 << 8, file_ctx::enabled, file_ctx::set_enabled),
    (1 << 9, comptags::enabled, comptags::set_enabled),
    (1 << 10, pushbuf::enabled, pushbuf::set_enabled),
    (1 << 11, gem_vram::enabled, gem_vram::set_enabled),
    (1 << 12, nvkms_requested, super::set_nvkms_requested),
    (1 << 13, implicit_sync::enabled, implicit_sync::set_enabled),
    (
        1 << 14,
        gem_vram::mappable_enabled,
        gem_vram::set_mappable_enabled,
    ),
    (
        1 << 15,
        gem_quota::cap_by_placement,
        gem_quota::set_cap_by_placement,
    ),
    (
        1 << 16,
        vm_bind::unwind_enabled,
        vm_bind::set_unwind_enabled,
    ),
    (
        1 << 17,
        implicit_sync::cross_ctx_acquire,
        implicit_sync::set_cross_ctx_acquire,
    ),
    (1 << 18, fence_irq::enabled, fence_irq::set_enabled),
    // `drm.export_sync_file=queued`: the driver's `queued_fences` probes
    // the allocator's ring too (`scheme::resv::ExportMode::Queued`).
    (
        1 << 19,
        crate::scheme::resv::export_owner_ring,
        crate::scheme::resv::set_export_owner_ring,
    ),
];

/// `nvidia.nouveau_uapi`: asked for, which a process's card takes as on.
pub const NOUVEAU_UAPI: u64 = 1;

/// The console-GSP gate (`nvidia.console_gsp`, or the deferred console
/// bring-up for its window): a first GPU client may bring the console GPU
/// up.
pub const CONSOLE_GSP: u64 = 1 << 1;

/// `nvidia.hwflip`: a flip is the GPU's copy engine copying the frame out
/// of the memory the kernel holds it in.
pub const HWFLIP: u64 = 1 << 4;

/// The longest registry text carried.
pub const REGISTRY_MAX: usize = 4096;

/// The most bytes on the wire.
pub const MAX: usize = 8 + REGISTRY_MAX;

/// The switches, as the kernel's driver was told them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DriverFlags {
    /// One bit per switch of [`SWITCHES`].
    pub bits: u64,
    /// `nvidia.registry=`, as the RM took it.
    pub registry: String,
}

impl DriverFlags {
    /// What this side's driver was told.
    pub fn this_boot() -> DriverFlags {
        let bits = SWITCHES
            .iter()
            .filter(|(_, get, _)| get())
            .fold(0, |bits, (bit, _, _)| bits | bit);
        let mut registry = String::new();
        for (key, value) in nvidia_rm_sys::registry::keys() {
            let entry = format!("{key}={value:#x};");
            if registry.len() + entry.len() > REGISTRY_MAX {
                break;
            }
            registry.push_str(&entry);
        }
        DriverFlags { bits, registry }
    }

    /// Tell this side's driver, as the kernel's was told at boot. A process
    /// that asks for the nouveau uAPI serves a card that has it, so it is
    /// on here as well as asked for.
    pub fn install(&self) {
        for (bit, _, set) in SWITCHES.iter() {
            set(self.bits & bit != 0);
        }
        if self.bits & NOUVEAU_UAPI != 0 {
            nouveau_uapi::set_enabled(true);
        }
        if !self.registry.is_empty() {
            super::set_nvidia_registry(&self.registry);
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + self.registry.len());
        out.extend_from_slice(&self.bits.to_le_bytes());
        out.extend_from_slice(self.registry.as_bytes());
        out
    }

    /// `None` for bytes that are not [`DriverFlags::encode`]'s.
    pub fn decode(bytes: &[u8]) -> Option<DriverFlags> {
        if bytes.len() < 8 || bytes.len() > MAX {
            return None;
        }
        let bits = u64::from_le_bytes(bytes[..8].try_into().ok()?);
        let registry = core::str::from_utf8(&bytes[8..]).ok()?.into();
        Some(DriverFlags { bits, registry })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switches_go_whole() {
        let flags = DriverFlags {
            bits: NOUVEAU_UAPI | 1 << 6 | 1 << 13,
            registry: "RMForcePcieConfigSave=0x1;".into(),
        };
        assert_eq!(DriverFlags::decode(&flags.encode()), Some(flags));
        assert_eq!(DriverFlags::decode(&[0; 7]), None);
        assert_eq!(DriverFlags::decode(&[0; MAX + 1]), None);
        let mut bad = DriverFlags::default().encode();
        bad.push(0xff);
        assert_eq!(DriverFlags::decode(&bad), None);
    }

    #[test]
    fn every_switch_has_a_bit_of_its_own() {
        let mut seen = 0u64;
        for (bit, _, _) in SWITCHES.iter() {
            assert_eq!(bit.count_ones(), 1);
            assert_eq!(seen & bit, 0);
            seen |= bit;
        }
    }

    /// The registry the kernel's driver took reads back the same in the
    /// process's: what `this_boot` writes from the RM's own registry, sent
    /// over the wire and `install`ed on the other side, leaves the RM there
    /// with the same keys. This goes through the real `this_boot`,
    /// `encode`/`decode` and `install`, so a change to `this_boot`'s text,
    /// its [`REGISTRY_MAX`] cut or `install`'s registry call fails it; the
    /// test used to rebuild the text with its own copy of the format and
    /// only checked `parse` against itself.
    ///
    /// The switches and the registry are globals other tests read, so the
    /// test holds `LOCK` and puts back what it found.
    #[test]
    fn the_registry_reads_back_as_it_was_taken() {
        let _g = crate::test_globals::LOCK.lock();
        let before = DriverFlags::this_boot();
        let uapi_before = nouveau_uapi::enabled();

        let keys = super::super::set_nvidia_registry("A=1; B=0x20 ;C=010");
        assert_eq!(keys.len(), 3);
        let sent = DriverFlags::this_boot();
        let got = DriverFlags::decode(&sent.encode()).expect("its own bytes decode");
        assert_eq!(got, sent);
        // The other side starts with no registry of its own.
        super::super::set_nvidia_registry("");
        assert!(nvidia_rm_sys::registry::keys().is_empty());
        got.install();
        assert_eq!(nvidia_rm_sys::registry::keys(), keys);

        // More keys than the wire carries: whole entries up to the cap, and
        // the ones that went read back as the first keys taken.
        let mut long = String::new();
        for i in 0..400 {
            long.push_str(&format!("RmKey{i:04}=0x{i:x};"));
        }
        let keys = super::super::set_nvidia_registry(&long);
        let sent = DriverFlags::this_boot();
        assert!(sent.registry.len() <= REGISTRY_MAX);
        assert!(sent.registry.ends_with(';'));
        let taken = nvidia_rm_sys::registry::parse(&sent.registry);
        assert!(!taken.is_empty() && taken.len() < keys.len());
        assert_eq!(taken[..], keys[..taken.len()]);

        // Each switch read back by `this_boot` is the one `install` set: a
        // getter paired with another switch's setter shows up here.
        for (bit, _, _) in SWITCHES.iter() {
            DriverFlags {
                bits: *bit,
                registry: String::new(),
            }
            .install();
            assert_eq!(DriverFlags::this_boot().bits, *bit, "switch {bit:#x}");
        }

        // The nouveau uAPI itself, which `install` turns on beside the
        // switch that asked for it: a process that asks for that uAPI
        // serves a card that HAS it, so it is on here and not only
        // requested. With it off the card answers no nouveau ioctl.
        nouveau_uapi::set_enabled(false);
        DriverFlags {
            bits: NOUVEAU_UAPI,
            registry: String::new(),
        }
        .install();
        assert!(
            nouveau_uapi::enabled(),
            "the uAPI the kernel's side was asked for is on here too"
        );
        nouveau_uapi::set_enabled(false);
        DriverFlags::default().install();
        assert!(
            !nouveau_uapi::enabled(),
            "and `install` turns it on for nobody who did not ask"
        );

        super::super::set_nvidia_registry(&before.registry);
        before.install();
        nouveau_uapi::set_enabled(uapi_before);
        assert_eq!(DriverFlags::this_boot(), before);
    }
}
