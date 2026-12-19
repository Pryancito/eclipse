//! What the boot knows of the display, for a driver of the GPU that is not
//! the kernel's: the UEFI framebuffer, the monitor's EDID the firmware read
//! and the `resolution=WxH` asked for. The kernel's NVIDIA driver is told
//! these at boot ([`set_boot_fb_info`], [`set_boot_edid`],
//! [`set_requested_mode`]); the same driver in a process (`udrv-nvidia`)
//! asks the kernel for them (`ECLIPSE_BOOT_DISPLAY`) and is told the same.
//! Without them the GPU that scans out the console would not know it does
//! (`drives_boot_display`), and would be brought up as if it did not.
//!
//! On the wire, [`LEN`] bytes, little-endian: the framebuffer's physical
//! address (0 for none), width, height and pitch; the requested width and
//! height (0 for none); the EDID's length (0 for none) and its 128 bytes.

use core::convert::TryInto;

use super::{boot_edid, boot_fb_info, requested_mode};
use super::{set_boot_edid, set_boot_fb_info, set_requested_mode};

/// The bytes of one [`BootDisplay`].
pub const LEN: usize = 32 + 128;

/// What the boot knows of the display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BootDisplay {
    /// The UEFI framebuffer: `(phys, width, height, pitch)`.
    pub fb: Option<(u64, u32, u32, u32)>,
    /// The `resolution=WxH` asked for.
    pub requested: Option<(u32, u32)>,
    /// The monitor's EDID block, and how many of its bytes are.
    pub edid: Option<([u8; 128], u32)>,
}

impl BootDisplay {
    /// What this side was told at boot.
    pub fn this_boot() -> BootDisplay {
        BootDisplay {
            fb: boot_fb_info(),
            requested: requested_mode(),
            edid: boot_edid(),
        }
    }

    /// Tell this side's driver, as the kernel's is told at boot.
    pub fn install(&self) {
        if let Some((phys, width, height, pitch)) = self.fb {
            set_boot_fb_info(phys, width, height, pitch);
        }
        let (w, h) = self.requested.unwrap_or((0, 0));
        set_requested_mode(w, h);
        if let Some((edid, len)) = self.edid {
            set_boot_edid(&edid, len);
        }
    }

    pub fn encode(&self) -> [u8; LEN] {
        let mut out = [0u8; LEN];
        let (phys, width, height, pitch) = self.fb.unwrap_or((0, 0, 0, 0));
        let (rw, rh) = self.requested.unwrap_or((0, 0));
        let (edid, edid_len) = self.edid.unwrap_or(([0; 128], 0));
        out[..8].copy_from_slice(&phys.to_le_bytes());
        for (at, v) in [width, height, pitch, rw, rh, edid_len.min(128)]
            .iter()
            .copied()
            .enumerate()
        {
            out[8 + 4 * at..12 + 4 * at].copy_from_slice(&v.to_le_bytes());
        }
        out[32..].copy_from_slice(&edid);
        out
    }

    pub fn decode(bytes: &[u8; LEN]) -> BootDisplay {
        let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let phys = u64::from_le_bytes(bytes[..8].try_into().unwrap());
        let (rw, rh) = (word(20), word(24));
        let edid_len = word(28).min(128);
        let mut edid = [0u8; 128];
        edid.copy_from_slice(&bytes[32..]);
        BootDisplay {
            fb: (phys != 0).then(|| (phys, word(8), word(12), word(16))),
            requested: (rw != 0 && rh != 0).then_some((rw, rh)),
            edid: (edid_len != 0).then_some((edid, edid_len)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_the_boot_knows_goes_whole() {
        let mut edid = [0u8; 128];
        edid[..8].copy_from_slice(&[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
        edid[127] = 0x5a;
        let all = BootDisplay {
            fb: Some((0xe000_0000, 2560, 1440, 10240)),
            requested: Some((1920, 1080)),
            edid: Some((edid, 128)),
        };
        assert_eq!(BootDisplay::decode(&all.encode()), all);
        let none = BootDisplay::default();
        assert_eq!(BootDisplay::decode(&none.encode()), none);
        assert_eq!(none.encode(), [0; LEN]);
    }

    /// The bytes themselves, in order. The round trip above goes out and
    /// back through this side's own `encode`, so it is blind to two
    /// numbers written in each other's place and to a length this side
    /// never cuts on the way out: the other side of the wire is
    /// `udrv-nvidia`, which reads these offsets and clamps nothing.
    #[test]
    fn the_bytes_say_which_number_is_which_and_the_length_is_cut_on_the_way_out() {
        let mut edid = [0u8; 128];
        edid[..8].copy_from_slice(&[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
        edid[127] = 0x5a;
        let all = BootDisplay {
            fb: Some((0xe000_0000, 2560, 1440, 10240)),
            requested: Some((1920, 1080)),
            edid: Some((edid, 999)),
        };
        let b = all.encode();
        assert_eq!(b[..8], 0xe000_0000u64.to_le_bytes(), "the framebuffer");
        assert_eq!(b[8..12], 2560u32.to_le_bytes(), "its width");
        assert_eq!(b[12..16], 1440u32.to_le_bytes(), "then its height");
        assert_eq!(b[16..20], 10240u32.to_le_bytes(), "then its pitch");
        assert_eq!(b[20..24], 1920u32.to_le_bytes(), "the width asked for");
        assert_eq!(b[24..28], 1080u32.to_le_bytes(), "then its height");
        assert_eq!(
            b[28..32],
            128u32.to_le_bytes(),
            "a length past the block is cut BEFORE it goes, not only on the way in"
        );
        assert_eq!(b[32..], edid, "and the block itself, whole");
    }

    /// A mode is both of its numbers or neither: a side that said one of
    /// them said no mode, and `resolution=1920x0` is no resolution.
    #[test]
    fn a_mode_with_only_one_of_its_two_numbers_is_no_mode() {
        let mut bytes = BootDisplay::default().encode();
        bytes[20..24].copy_from_slice(&1920u32.to_le_bytes());
        assert_eq!(BootDisplay::decode(&bytes).requested, None, "a width alone");
        bytes[20..24].copy_from_slice(&0u32.to_le_bytes());
        bytes[24..28].copy_from_slice(&1080u32.to_le_bytes());
        assert_eq!(
            BootDisplay::decode(&bytes).requested,
            None,
            "a height alone"
        );
        bytes[20..24].copy_from_slice(&1920u32.to_le_bytes());
        assert_eq!(BootDisplay::decode(&bytes).requested, Some((1920, 1080)));
    }

    /// What `install` does on the other side: the three setters, each with
    /// what came over the wire. A field it drops leaves `udrv-nvidia`
    /// bringing up the GPU as if the boot knew nothing of it --- with no
    /// EDID, no monitor, so no `drives_boot_display`.
    ///
    /// The three are globals other tests read, so this holds the crate's
    /// test lock and puts back what it found.
    #[test]
    fn install_tells_this_sides_driver_the_whole_of_what_came_over() {
        let _serialised = crate::test_globals::LOCK.lock();
        let before = BootDisplay::this_boot();

        // A whole EDID block: the header, and the byte that makes the 128
        // sum to zero. `set_boot_edid` drops one that fails either.
        let mut edid = [0x5au8; 128];
        edid[..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
        let sum = edid[..127].iter().fold(0u8, |s, x| s.wrapping_add(*x));
        edid[127] = 0u8.wrapping_sub(sum);
        let sent = BootDisplay {
            fb: Some((0xe000_0000, 2560, 1440, 10240)),
            requested: Some((1920, 1080)),
            edid: Some((edid, 128)),
        };
        sent.install();
        assert_eq!(
            BootDisplay::this_boot(),
            sent,
            "what the kernel's driver was told at boot, told to this one"
        );
        assert_eq!(super::super::boot_edid(), Some((edid, 128)), "the monitor");
        assert_eq!(super::super::requested_mode(), Some((1920, 1080)));
        assert_eq!(
            super::super::boot_fb_info(),
            Some((0xe000_0000, 2560, 1440, 10240))
        );

        before.install();
    }

    #[test]
    fn a_length_past_the_block_is_the_block() {
        let mut bytes = BootDisplay::default().encode();
        bytes[28..32].copy_from_slice(&999u32.to_le_bytes());
        assert_eq!(BootDisplay::decode(&bytes).edid.map(|e| e.1), Some(128));
    }
}
