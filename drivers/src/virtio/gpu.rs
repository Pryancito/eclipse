use crate::sync::Mutex;
use alloc::vec::Vec;
use virtio_drivers::{VirtIOGpu as InnerDriver, VirtIOHeader};

use crate::prelude::{AccelCaps, ColorFormat, DisplayInfo, FrameBuffer};
use crate::scheme::{DisplayScheme, DrmScheme, Scheme};
use crate::{DeviceError, DeviceResult};

/// Device status bits, spec 1.1 §2.1.
const STATUS_ACKNOWLEDGE: u8 = 1;
const STATUS_DRIVER: u8 = 2;
const STATUS_DRIVER_OK: u8 = 4;
const STATUS_FEATURES_OK: u8 = 8;

/// The values a driver writes to `device_status` to negotiate features with a
/// modern device: a reset first, then one bit added per step, ending at
/// `FEATURES_OK` (spec 1.1 §3.1.1 steps 1-5). `DRIVER_OK` is not part of it:
/// it is written by [`bring_up`] only once the device has been read back and
/// still holds `FEATURES_OK` (step 6), because the device clears that bit to
/// refuse the negotiation, and a `DRIVER_OK` written over the refusal would
/// both start a device that said no and set `FEATURES_OK` again.
///
/// This is a list, and not the `|=` statements it replaces, because plain
/// read-modify-writes of one MMIO field are loads and stores of the same
/// address where only the last value is observable: the compiler is entitled
/// to fold them into a single store, and does. The device then never sees the
/// reset --- it comes up in whatever state the last boot left it in. Written
/// one `write_volatile` per element, the sequence survives the optimiser.
const fn features_sequence() -> [u8; 4] {
    [
        0,
        STATUS_ACKNOWLEDGE,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
    ]
}

/// What `device_status` holds once the device is live.
const STATUS_LIVE: u8 = STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK;

/// The `device_status` register, as the handshake sees it. A trait so that the
/// tests can stand in a device that answers: ordinary memory keeps every byte
/// written to it and so can never refuse a negotiation.
trait StatusRegister {
    fn write(&mut self, value: u8);
    fn read(&mut self) -> u8;
}

/// `device_status` in a mapped common configuration window.
struct MmioStatus(*mut u8);

impl StatusRegister for MmioStatus {
    fn write(&mut self, value: u8) {
        unsafe { self.0.write_volatile(value) }
    }
    fn read(&mut self) -> u8 {
        unsafe { self.0.read_volatile() }
    }
}

/// Runs the status handshake (spec 1.1 §3.1.1). Writes the feature
/// negotiation, reads `device_status` back, and only if the device kept
/// `FEATURES_OK` writes `DRIVER_OK`. A device that cleared it is reset and
/// refused, and never sees `DRIVER_OK`.
fn bring_up(status: &mut impl StatusRegister) -> DeviceResult {
    for step in features_sequence() {
        status.write(step);
    }
    let settled = status.read();
    if settled & STATUS_FEATURES_OK == 0 {
        // The device clears FEATURES_OK to say it cannot work with what was
        // offered. Nothing is offered here, so this means the device is
        // unusable rather than fussy; either way it must not be started.
        error!(
            "[virtio-gpu] device refused feature negotiation (status {:#x} after FEATURES_OK); resetting it",
            settled
        );
        status.write(0);
        return Err(DeviceError::NotSupported);
    }
    status.write(STATUS_LIVE);
    Ok(())
}

pub struct VirtIoGpu<'a> {
    info: DisplayInfo,
    inner: Option<Mutex<InnerDriver<'a>>>,
}

impl<'a> VirtIoGpu<'a> {
    pub fn new(header: &'static mut VirtIOHeader) -> DeviceResult<Self> {
        let mut gpu = InnerDriver::new(header)?;
        let fb = gpu.setup_framebuffer()?;
        let fb_base_vaddr = fb.as_ptr() as usize;
        let fb_size = fb.len();
        let (width, height) = gpu.resolution();
        let info = DisplayInfo {
            width,
            height,
            pitch: width * 4,
            format: ColorFormat::ARGB8888,
            fb_base_vaddr,
            fb_size,
        };
        Ok(Self {
            info,
            inner: Some(Mutex::new(gpu)),
        })
    }

    /// Initialize a VirtIO GPU in Modern mode (PCI)
    ///
    /// This path drives no virtqueue (`inner` stays `None`), so it cannot ask
    /// the device what it is displaying: the mode below is the one QEMU's
    /// VGA-compatible virtio device comes up in. What it can do is refuse to
    /// report a framebuffer that is not there, because what it reports is what
    /// the framebuffer console, `/dev/fb0` and the compositor write into.
    pub fn new_modern(
        common_vaddr: usize,
        _device_vaddr: usize,
        _notify_vaddr: usize,
        fb_vaddr: usize,
        fb_size: usize,
    ) -> DeviceResult<Self> {
        if common_vaddr == 0 {
            warn!("[virtio-gpu] modern bring-up without a common configuration window");
            return Err(DeviceError::InvalidParam);
        }

        let info = DisplayInfo {
            width: 1024,
            height: 768,
            pitch: 1024 * 4,
            format: ColorFormat::ARGB8888,
            fb_base_vaddr: fb_vaddr,
            // What the BAR holds, never a number of our own: `fb_size > 0 ?
            // fb_size : 1024 * 768 * 4` handed out three megabytes of
            // framebuffer at virtual address zero whenever the device had no
            // memory BAR0, and whoever cleared the screen wrote them.
            fb_size,
        };
        let needed = info.pitch as usize * info.height as usize;
        if fb_vaddr == 0 || fb_size < needed {
            warn!(
                "[virtio-gpu] modern bring-up has {:#x} bytes of framebuffer at {:#x}, and {}x{} needs {:#x}",
                fb_size, fb_vaddr, info.width, info.height, needed
            );
            return Err(DeviceError::InvalidParam);
        }

        // `addr_of_mut!` through the raw pointer: the field's offset in
        // `VirtioPciCommonCfg` *is* the register's address, and no reference to
        // device memory is created on the way.
        let status = unsafe {
            core::ptr::addr_of_mut!((*(common_vaddr as *mut VirtioPciCommonCfg)).device_status)
        };
        bring_up(&mut MmioStatus(status))?;

        // In Modern mode, we don't use the legacy InnerDriver because it requires a legacy header.
        Ok(Self { info, inner: None })
    }
}

#[repr(C)]
struct VirtioPciCommonCfg {
    device_feature_select: u32,
    device_feature: u32,
    driver_feature_select: u32,
    driver_feature: u32,
    msix_config: u16,
    num_queues: u16,
    device_status: u8,
    config_generation: u8,
    queue_select: u16,
    queue_size: u16,
    queue_msix_vector: u16,
    queue_enable: u16,
    queue_notify_off: u16,
    queue_desc: u64,
    queue_driver: u64,
    queue_device: u64,
}

impl<'a> Scheme for VirtIoGpu<'a> {
    fn name(&self) -> &str {
        "virtio-gpu"
    }

    fn handle_irq(&self, _irq_num: usize) {
        if let Some(inner) = &self.inner {
            inner.lock().ack_interrupt();
        }
    }
}

impl<'a> DisplayScheme for VirtIoGpu<'a> {
    fn info(&self) -> DisplayInfo {
        self.info
    }

    #[inline]
    fn fb(&self) -> FrameBuffer<'_> {
        unsafe {
            FrameBuffer::from_raw_parts_mut(self.info.fb_base_vaddr as *mut u8, self.info.fb_size)
        }
    }

    /// Host-shared RAM, not a WC BAR. Keep the scalar blit so QEMU
    /// software-KMS (and VirtualBox) stay cache-friendly.
    #[inline]
    fn fb_write_combining(&self) -> bool {
        false
    }

    /// The framebuffer is host-shared memory: the generic 2D primitives fill /
    /// copy / blit it in bulk in RAM and a single [`flush`](Self::flush) hands
    /// the dirty frame to the host (QEMU / VirtualBox) for display.
    fn accel_caps(&self) -> AccelCaps {
        AccelCaps {
            fill: true,
            copy: true,
            blit: true,
        }
    }

    fn need_flush(&self) -> bool {
        self.inner.is_some()
    }

    fn flush(&self) -> DeviceResult {
        if let Some(inner) = &self.inner {
            inner.lock().flush()?;
        }
        Ok(())
    }
}

use crate::scheme::drm::{DrmCaps, DrmConnector, DrmCrtc, DrmPlane, GemHandle};

impl<'a> DrmScheme for VirtIoGpu<'a> {
    fn get_caps(&self) -> DrmCaps {
        DrmCaps {
            has_3d: true,
            has_cursor: true,
            max_width: self.info.width,
            max_height: self.info.height,
        }
    }

    fn import_buffer(&self, _handle: GemHandle) -> bool {
        true
    }

    fn free_buffer(&self, _handle: GemHandle) {}

    fn create_fb(&self, handle_id: u32, _width: u32, _height: u32, _pitch: u32) -> Option<u32> {
        Some(handle_id)
    }

    fn page_flip(&self, _fb_id: u32) -> bool {
        self.flush().is_ok()
    }

    fn set_cursor(&self, _crtc_id: u32, _x: i32, _y: i32, _handle: u32, _flags: u32) -> bool {
        true
    }

    fn wait_vblank(&self, _crtc_id: u32) -> bool {
        true
    }

    fn get_resources(&self) -> (Vec<u32>, Vec<u32>, Vec<u32>) {
        (Vec::new(), alloc::vec![2000], alloc::vec![1000])
    }

    fn get_connector(&self, id: u32) -> Option<DrmConnector> {
        if id == 1000 {
            // Compute physical dimensions from the display resolution at ~96 DPI
            // (25.4 mm/inch, 96 px/inch). Use .max(1) to ensure non-zero values
            // so compositors do not see "Physical size: 0x0" warnings.
            let info = self.info();
            let mm_width = (info.width * 254 / 960).max(1);
            let mm_height = (info.height * 254 / 960).max(1);
            Some(DrmConnector {
                id,
                connected: true,
                mm_width,
                mm_height,
                connector_type: 11,
            })
        } else {
            None
        }
    }

    fn get_crtc(&self, id: u32) -> Option<DrmCrtc> {
        if id == 2000 {
            Some(DrmCrtc {
                id,
                fb_id: 0,
                x: 0,
                y: 0,
            })
        } else {
            None
        }
    }

    fn get_plane(&self, id: u32) -> Option<DrmPlane> {
        if id == 3000 {
            Some(DrmPlane {
                id,
                crtc_id: 2000,
                fb_id: 0,
                possible_crtcs: 1,
                plane_type: 1,
            })
        } else {
            None
        }
    }

    fn get_planes(&self) -> Vec<u32> {
        alloc::vec![3000]
    }

    fn set_plane(
        &self,
        _plane_id: u32,
        _crtc_id: u32,
        _fb_id: u32,
        _x: i32,
        _y: i32,
        _w: u32,
        _h: u32,
        _src_x: u32,
        _src_y: u32,
        _src_w: u32,
        _src_h: u32,
    ) -> bool {
        true
    }

    fn ioctl(&self, request: u32, _arg: usize) -> Result<usize, i32> {
        const DRM_IOCTL_VIRTGPU_GETPARAM: u32 = 0xC0106443;
        match request {
            DRM_IOCTL_VIRTGPU_GETPARAM => Ok(0),
            _ => Err(38),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::{align_of, size_of, MaybeUninit};
    use core::ptr::addr_of;

    /// The mode this path reports, in bytes.
    const MODE_BYTES: usize = 1024 * 768 * 4;

    /// Where `device_status` lives in the common configuration window
    /// (spec 1.1 §4.1.4.3). Pinned to the struct by
    /// [`the_common_cfg_offsets_are_the_ones_the_spec_fixes`].
    const STATUS_OFFSET: usize = 0x14;

    /// Sixty-four 8-aligned bytes standing in for the device's common
    /// configuration window.
    fn fake_common_cfg() -> usize {
        let cells: &'static mut [u64; 8] =
            alloc::boxed::Box::leak(alloc::boxed::Box::new([0u64; 8]));
        cells.as_mut_ptr() as usize
    }

    fn status_of(vaddr: usize) -> u8 {
        unsafe { ((vaddr + STATUS_OFFSET) as *const u8).read_volatile() }
    }

    /// A GPU brought up over a window we own, with a framebuffer address that
    /// is never dereferenced.
    fn gpu_up() -> VirtIoGpu<'static> {
        VirtIoGpu::new_modern(fake_common_cfg(), 0, 0, 0x1000_0000, MODE_BYTES).unwrap()
    }

    /// `#[repr(C)]` over device memory means a field's offset *is* the
    /// register's address. One field inserted or reordered and the bring-up
    /// writes `DRIVER_OK` into `queue_select` instead, which no test of
    /// behaviour would notice.
    #[test]
    fn the_common_cfg_offsets_are_the_ones_the_spec_fixes() {
        let uninit = MaybeUninit::<VirtioPciCommonCfg>::uninit();
        let p = uninit.as_ptr();
        let base = p as usize;
        let at = |field: usize| field - base;

        unsafe {
            assert_eq!(at(addr_of!((*p).device_feature_select) as usize), 0x00);
            assert_eq!(at(addr_of!((*p).device_feature) as usize), 0x04);
            assert_eq!(at(addr_of!((*p).driver_feature_select) as usize), 0x08);
            assert_eq!(at(addr_of!((*p).driver_feature) as usize), 0x0c);
            assert_eq!(at(addr_of!((*p).msix_config) as usize), 0x10);
            assert_eq!(at(addr_of!((*p).num_queues) as usize), 0x12);
            assert_eq!(at(addr_of!((*p).device_status) as usize), STATUS_OFFSET);
            assert_eq!(at(addr_of!((*p).config_generation) as usize), 0x15);
            assert_eq!(at(addr_of!((*p).queue_select) as usize), 0x16);
            assert_eq!(at(addr_of!((*p).queue_size) as usize), 0x18);
            assert_eq!(at(addr_of!((*p).queue_msix_vector) as usize), 0x1a);
            assert_eq!(at(addr_of!((*p).queue_enable) as usize), 0x1c);
            assert_eq!(at(addr_of!((*p).queue_notify_off) as usize), 0x1e);
            assert_eq!(at(addr_of!((*p).queue_desc) as usize), 0x20);
            assert_eq!(at(addr_of!((*p).queue_driver) as usize), 0x28);
            assert_eq!(at(addr_of!((*p).queue_device) as usize), 0x30);
        }
        assert_eq!(size_of::<VirtioPciCommonCfg>(), 56);
        assert_eq!(align_of::<VirtioPciCommonCfg>(), 8);
    }

    #[test]
    fn the_negotiation_resets_first_and_stops_at_features_ok() {
        let seq = features_sequence();
        assert_eq!(seq[0], 0, "the first write must be the reset");
        assert_eq!(
            seq[seq.len() - 1],
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK
        );
        assert!(
            seq.iter().all(|s| s & STATUS_DRIVER_OK == 0),
            "DRIVER_OK belongs after the FEATURES_OK read-back, got {:?}",
            seq
        );
        for pair in seq[1..].windows(2) {
            assert_eq!(
                pair[0] & pair[1],
                pair[0],
                "step {:#x} -> {:#x} drops a bit",
                pair[0],
                pair[1]
            );
            assert_ne!(pair[0], pair[1], "a step that changes nothing");
        }
        assert_eq!(STATUS_LIVE & seq[seq.len() - 1], seq[seq.len() - 1]);
    }

    /// A device model: records every write, and when `refuse` is set clears
    /// `FEATURES_OK` from any write that sets it, as a device that does not
    /// accept the negotiated features does (spec 1.1 §2.1.1).
    struct FakeDevice {
        writes: Vec<u8>,
        status: u8,
        refuse: bool,
    }

    impl FakeDevice {
        fn new(refuse: bool) -> Self {
            // Whatever the previous boot left behind.
            Self {
                writes: Vec::new(),
                status: 0xff,
                refuse,
            }
        }
    }

    impl StatusRegister for FakeDevice {
        fn write(&mut self, value: u8) {
            self.writes.push(value);
            self.status = if self.refuse {
                value & !STATUS_FEATURES_OK
            } else {
                value
            };
        }
        fn read(&mut self) -> u8 {
            self.status
        }
    }

    #[test]
    fn a_device_that_keeps_features_ok_is_driven_live() {
        let mut dev = FakeDevice::new(false);
        assert!(bring_up(&mut dev).is_ok());
        let mut expected = features_sequence().to_vec();
        expected.push(STATUS_LIVE);
        assert_eq!(dev.writes, expected);
        assert_eq!(dev.status, STATUS_LIVE);
    }

    #[test]
    fn a_device_that_clears_features_ok_is_refused_and_reset() {
        let mut dev = FakeDevice::new(true);
        assert_eq!(bring_up(&mut dev), Err(DeviceError::NotSupported));
        assert!(
            dev.writes.iter().all(|w| w & STATUS_DRIVER_OK == 0),
            "DRIVER_OK written to a device that refused: {:?}",
            dev.writes
        );
        assert_eq!(
            dev.writes.last(),
            Some(&0),
            "the refused device must be reset"
        );
        assert_eq!(dev.status, 0);
    }

    #[test]
    fn a_modern_gpu_walks_the_handshake_over_the_window_it_was_given() {
        let cfg = fake_common_cfg();
        let gpu = VirtIoGpu::new_modern(cfg, 0, 0, 0x1000_0000, MODE_BYTES).unwrap();
        assert_eq!(status_of(cfg), STATUS_LIVE);
        assert!(!gpu.need_flush());
    }

    /// The size used to be `if fb_size > 0 { fb_size } else { 1024 * 768 * 4 }`,
    /// and the transport passes zero for address and size alike when the device
    /// has no memory BAR 0: that handed out three megabytes of framebuffer at
    /// virtual address zero, and whoever cleared the screen wrote them.
    #[test]
    fn a_framebuffer_the_device_does_not_have_is_not_invented() {
        let cfg = fake_common_cfg();
        assert!(VirtIoGpu::new_modern(cfg, 0, 0, 0, 0).is_err());
        assert_eq!(
            status_of(cfg),
            0,
            "a device we refuse must not be left half brought up"
        );
        // A device that reports BAR 0 at physical address zero gets the size
        // right and the address wrong, which is the half the size check cannot
        // see.
        assert!(VirtIoGpu::new_modern(cfg, 0, 0, 0, MODE_BYTES).is_err());
    }

    #[test]
    fn a_framebuffer_smaller_than_the_mode_is_refused() {
        let cfg = fake_common_cfg();
        assert!(VirtIoGpu::new_modern(cfg, 0, 0, 0x1000_0000, MODE_BYTES - 1).is_err());
        assert!(VirtIoGpu::new_modern(cfg, 0, 0, 0x1000_0000, 0).is_err());
    }

    #[test]
    fn a_modern_gpu_without_a_common_window_is_refused() {
        assert!(VirtIoGpu::new_modern(0, 0, 0, 0x1000_0000, MODE_BYTES).is_err());
    }

    #[test]
    fn the_display_it_reports_fits_in_the_framebuffer_it_was_given() {
        let cfg = fake_common_cfg();
        let gpu = VirtIoGpu::new_modern(cfg, 0, 0, 0x1000_0000, 0x0100_0000).unwrap();
        let info = gpu.info();
        assert_eq!((info.width, info.height), (1024, 768));
        assert_eq!(info.pitch, info.width * 4);
        assert!(info.fb_size >= info.pitch as usize * info.height as usize);
        assert_eq!(
            info.fb_size, 0x0100_0000,
            "the size reported is the BAR's, not one of ours"
        );
        assert_eq!(info.fb_base_vaddr, 0x1000_0000);
    }

    #[test]
    fn a_modern_gpu_has_no_virtqueue_to_flush() {
        let gpu = gpu_up();
        assert!(!gpu.need_flush());
        assert!(gpu.flush().is_ok());
        assert!(!gpu.fb_write_combining());
        let caps = gpu.accel_caps();
        assert!(caps.fill && caps.copy && caps.blit);
        assert_eq!(gpu.name(), "virtio-gpu");
    }

    #[test]
    fn every_resource_it_lists_is_one_it_answers_for() {
        let gpu = gpu_up();
        let (fbs, crtcs, connectors) = gpu.get_resources();
        assert!(fbs.is_empty());
        assert!(!crtcs.is_empty() && !connectors.is_empty());
        for id in crtcs {
            assert!(
                gpu.get_crtc(id).is_some(),
                "crtc {} is listed and unknown",
                id
            );
        }
        for id in connectors {
            assert!(
                gpu.get_connector(id).is_some(),
                "connector {} is listed and unknown",
                id
            );
        }
        for id in gpu.get_planes() {
            let plane = gpu.get_plane(id).expect("a listed plane");
            assert!(
                gpu.get_crtc(plane.crtc_id).is_some(),
                "plane {} hangs off crtc {}, which is unknown",
                id,
                plane.crtc_id
            );
        }
        assert!(gpu.get_crtc(0).is_none());
        assert!(gpu.get_plane(0).is_none());
    }

    #[test]
    fn the_connector_reports_a_physical_size_at_96_dpi() {
        let gpu = gpu_up();
        let c = gpu.get_connector(1000).expect("the one connector");
        assert!(c.connected);
        assert_eq!(c.connector_type, 11);
        assert_eq!(
            (c.mm_width, c.mm_height),
            (1024 * 254 / 960, 768 * 254 / 960)
        );
        assert!(c.mm_width > 0 && c.mm_height > 0);
        assert!(gpu.get_connector(1001).is_none());
    }

    #[test]
    fn the_caps_it_reports_are_the_mode_it_reports() {
        let gpu = gpu_up();
        let caps = gpu.get_caps();
        let info = gpu.info();
        assert_eq!((caps.max_width, caps.max_height), (info.width, info.height));
        assert!(caps.has_cursor);
    }

    #[test]
    fn the_only_ioctl_it_knows_is_getparam() {
        let gpu = gpu_up();
        assert_eq!(gpu.ioctl(0xc010_6443, 0), Ok(0));
        assert_eq!(gpu.ioctl(0xc010_6444, 0), Err(38));
    }

    /// A GPU over a framebuffer of ours, the size of the mode.
    fn gpu_over(buf: &'static mut [u8]) -> VirtIoGpu<'static> {
        let (ptr, len) = (buf.as_mut_ptr() as usize, buf.len());
        VirtIoGpu::new_modern(fake_common_cfg(), 0, 0, ptr, len).unwrap()
    }

    /// The framebuffer it hands out is the memory it was given, whole, and a
    /// write through it lands there: host-shared RAM, not a WC BAR.
    #[test]
    fn the_framebuffer_it_hands_out_is_the_memory_it_was_given() {
        let buf: &'static mut [u8] = alloc::vec![0u8; MODE_BYTES].leak();
        let base = buf.as_ptr() as usize;
        let gpu = gpu_over(buf);
        assert_eq!(gpu.name(), "virtio-gpu");
        assert_eq!(gpu.info().fb_base_vaddr, base);
        {
            let mut fb = gpu.fb();
            assert_eq!(fb.len(), MODE_BYTES);
            fb[0] = 0xAB;
            fb[MODE_BYTES - 1] = 0xCD;
        }
        let first = unsafe { (base as *const u8).read_volatile() };
        let last = unsafe { ((base + MODE_BYTES - 1) as *const u8).read_volatile() };
        assert_eq!((first, last), (0xAB, 0xCD));
        assert!(!gpu.fb_write_combining());
    }

    /// Modern bring-up has no virtqueue: an interrupt has nothing to
    /// acknowledge, nothing needs a flush, and a flush sends nothing and
    /// succeeds.
    #[test]
    fn without_a_virtqueue_an_irq_and_a_flush_are_no_ops() {
        let gpu = gpu_up();
        gpu.handle_irq(11);
        assert!(!gpu.need_flush());
        assert!(gpu.flush().is_ok());
    }

    /// The DRM arms a software-KMS device answers by construction: every
    /// buffer imports, a framebuffer is its handle, and a flip, a cursor
    /// move, a vblank wait and a plane update all succeed because the host
    /// shows whatever the shared framebuffer holds.
    #[test]
    fn the_drm_arms_with_nothing_to_program_all_succeed() {
        let gpu = gpu_up();
        let h = GemHandle {
            id: 7,
            size: 4096,
            phys_addr: 0,
        };
        assert!(gpu.import_buffer(h));
        gpu.free_buffer(h);
        assert_eq!(gpu.create_fb(7, 1024, 768, 4096), Some(7));
        assert!(gpu.page_flip(7));
        assert!(gpu.set_cursor(2000, 1, 2, 0, 0));
        assert!(gpu.wait_vblank(2000));
        assert!(gpu.set_plane(3000, 2000, 7, 0, 0, 1024, 768, 0, 0, 1024, 768));
    }
}
