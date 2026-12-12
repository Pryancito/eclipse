use alloc::format;
use alloc::sync::Arc;

use zcore_drivers::builder::{DevicetreeDriverBuilder, IoMapper};
use zcore_drivers::irq::riscv::ScauseIntCode;
use zcore_drivers::uart::BufferedUart;
use zcore_drivers::{Device, DeviceResult};

use crate::common::vm::GenericPageTable;
use crate::{drivers, mem::phys_to_virt, CachePolicy, MMUFlags, PhysAddr, VirtAddr};

struct IoMapperImpl;

impl IoMapper for IoMapperImpl {
    fn query_or_map(&self, paddr: PhysAddr, size: usize) -> Option<VirtAddr> {
        let vaddr = if paddr > (1 << 39) {
            // To retrieve avaliable sv39 vaddr
            paddr | (0x1ffffff << 39)
        } else {
            phys_to_virt(paddr)
        };
        let mut pt = super::vm::kernel_page_table().lock();
        if let Ok((paddr_mapped, _, _)) = pt.query(vaddr) {
            if paddr_mapped == paddr {
                Some(vaddr)
            } else {
                warn!(
                    "IoMapper::query_or_map: not linear mapping: vaddr={:#x}, paddr={:#x}",
                    vaddr, paddr_mapped
                );
                None
            }
        } else {
            let size = crate::addr::align_up(size);
            let flags = MMUFlags::READ
                | MMUFlags::WRITE
                | MMUFlags::HUGE_PAGE
                | MMUFlags::DEVICE
                | MMUFlags::from_bits_truncate(CachePolicy::UncachedDevice as usize);
            if let Err(err) = pt.map_cont(vaddr, size, paddr, flags) {
                warn!(
                    "IoMapper::query_or_map: failed to map {:#x?} => {:#x}, flags={:?}: {:?}",
                    vaddr..vaddr + size,
                    paddr,
                    flags,
                    err
                );
                None
            } else {
                Some(vaddr)
            }
        }
    }
}

/// Initialize device drivers.
pub(super) fn init() -> DeviceResult {
    // See the x86_64 note: before any probe, so a driver that finds a
    // hot-pluggable device during bring-up has somewhere to publish it.
    crate::drivers::install_hotplug_sink();
    // PCIe configuration space, before anything can ask for it.
    //
    // `zcore_drivers::bus::pci` reads config space through a bare
    // `phys_to_virt(PCI_BASE)` and maps nothing itself, which was fine only
    // while the kernel still ran on the boot page table -- that one maps all
    // of physical memory with 1 GiB pages, this one maps what it was told to.
    // Nothing in the device-tree walk below claims the window either, because
    // the `virt` machine's PCIe node has no driver here. So the first config
    // read anything ever did took the machine down: `busybox du` walking /sys
    // died on `[KERNEL PAGE FAULT] vaddr=0xffffffc030000000 flags=READ`.
    //
    // `query_or_map` is idempotent, so a driver that maps part of this window
    // later finds it already there.
    {
        use zcore_drivers::bus::pci::{PCI_BASE, PCI_CONFIG_SIZE};
        if IoMapperImpl
            .query_or_map(PCI_BASE, PCI_CONFIG_SIZE)
            .is_none()
        {
            warn!("failed to map the PCIe config space at {:#x}", PCI_BASE);
        }
    }
    // Before the probe: a disk it finds may be one to leave alone.
    let cmdline = super::cmdline();
    // Before the device-tree walk builds the PLIC, which reads it once.
    crate::cmdline::apply_irq_routing(&cmdline);
    crate::kstats::install_irq_observer();
    let (udriver, net_by_default) = crate::cmdline::user_devices(&cmdline);
    zcore_drivers::user::set_reservation(udriver, net_by_default);
    // The first virtio input devices, for their drivers in userspace,
    // which still reach the consoles: the kernel has none.
    zcore_drivers::user::leave_input(crate::cmdline::user_input(&cmdline));
    zcore_drivers::user::leave_console(crate::cmdline::user_console(&cmdline));
    zcore_drivers::user::leave_virtio_gpu(crate::cmdline::user_virtio_gpu(&cmdline));
    zcore_drivers::user::leave_sunxi_gmac(crate::cmdline::user_sunxi_gmac(&cmdline));
    // The xHCI USB controllers, for udrv-xhci in userspace, which serves
    // their keyboards, pointers, hubs and disks: `uxhci=kernel` keeps them.
    zcore_drivers::user::leave_xhci(udriver, crate::cmdline::user_xhci(&cmdline));
    crate::cmdline::warn_retired(&cmdline);
    // prase DTB and probe devices
    let dev_list =
        DevicetreeDriverBuilder::new(phys_to_virt(crate::KCONFIG.dtb_paddr), IoMapperImpl)?
            .build()?;
    // The wall clock, from the board's RTC (QEMU `virt`: goldfish).
    crate::timer::wall_clock_from_dt_rtc(
        zcore_drivers::utils::devicetree::Devicetree::from(phys_to_virt(crate::KCONFIG.dtb_paddr))
            .ok()
            .and_then(|dt| dt.rtc()),
        |paddr, len| IoMapperImpl.query_or_map(paddr, len),
    );
    // add drivers
    for dev in dev_list.into_iter() {
        if let Device::Uart(uart) = dev {
            drivers::add_device(Device::Uart(BufferedUart::new(uart)));
        } else {
            drivers::add_device(dev);
        }
    }

    #[cfg(not(feature = "no-pci"))]
    {
        use alloc::sync::Arc;
        use zcore_drivers::bus::pci;
        let pci_devs = pci::init(Some(Arc::new(IoMapperImpl)))?;
        for d in pci_devs.into_iter() {
            drivers::add_device(d);
        }
    }

    intc_init()?;

    #[cfg(feature = "graphic")]
    let graphics_console_note = {
        if let Some(display) = drivers::all_display().first() {
            crate::console::init_graphic_console(display.clone());
            if display.need_flush() {
                // TODO: support nested interrupt to render in time
                crate::thread::spawn(crate::common::future::DisplayFlushFuture::new(
                    display.clone(),
                    30,
                ));
            }
            let info = display.info();
            Some(format!("{} {}x{}", display.name(), info.width, info.height))
        } else {
            None
        }
    };

    #[cfg(not(feature = "graphic"))]
    let graphics_console_note: Option<alloc::string::String> = None;

    drivers::klog_graphics_device_summary(graphics_console_note.as_deref());

    use crate::net;
    net::init();

    Ok(())
}

pub(super) fn intc_init() -> DeviceResult {
    let irq = drivers::all_irq()
        .find(format!("riscv-intc-cpu{}", super::cpu::raw_hart_id()).as_str())
        .expect("IRQ device 'riscv-intc' not initialized!");
    // register soft interrupts handler
    irq.register_handler(
        ScauseIntCode::SupervisorSoft as _,
        Arc::new(super::trap::super_soft),
    )?;
    // register timer interrupts handler
    irq.register_handler(
        ScauseIntCode::SupervisorTimer as _,
        Arc::new(super::trap::super_timer),
    )?;
    irq.unmask(ScauseIntCode::SupervisorSoft as _)?;
    irq.unmask(ScauseIntCode::SupervisorTimer as _)?;
    // And external interrupts, which are the PLIC's. The device tree wires
    // the PLIC to every hart's local controller, but it does so from the
    // boot hart, and `sie` is a per-hart CSR: the `unmask` that wiring does
    // sets the boot hart's bit, once, whichever hart's controller it was
    // called on. The other harts never took an external interrupt. Nothing
    // showed while every source was enabled from the boot hart; a source
    // unmasked from another hart (the PLIC enables per hart: the userspace
    // driver's interrupt, `udriver=`, waited on from hart 1) went to a hart
    // that never looked, and stayed pending for good. A hart whose PLIC
    // context has no source enabled is not disturbed by this.
    irq.unmask(ScauseIntCode::SupervisorExternal as _)?;

    Ok(())
}
