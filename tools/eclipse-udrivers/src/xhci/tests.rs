use super::*;

#[test]
fn a_producer_ring_links_back_and_flips_its_cycle() {
    let mut p = Producer::new(4);
    assert_eq!(p.advance(), (0, true, None));
    assert_eq!(p.advance(), (1, true, None));
    // Entry 3 is the link: after entry 2 the ring wraps, the link handed
    // over with the cycle of that lap.
    assert_eq!(p.advance(), (2, true, Some(true)));
    assert_eq!(p.advance(), (0, false, None));
}

#[test]
fn the_event_ring_takes_only_entries_of_its_cycle() {
    let mut c = Consumer {
        len: 2,
        deq: 0,
        cycle: true,
    };
    assert!(!c.take(false));
    assert!(c.take(true));
    assert!(c.take(true));
    assert_eq!((c.deq, c.cycle), (0, false));
    assert!(!c.take(true));
}

#[test]
fn a_setup_trb_carries_the_request_and_its_data_stage() {
    let get = Setup::get_descriptor(DESC_DEVICE, 0, 0, 18);
    let t = get.trb();
    assert_eq!(t[0], 0x0100_0680);
    assert_eq!(t[1], 18 << 16);
    assert_eq!(t[2], 8);
    assert_eq!(t[3], TRB_SETUP << 10 | TRB_IDT | 3 << 16);
    let set = Setup {
        request_type: 0,
        request: REQ_SET_CONFIGURATION,
        value: 1,
        index: 0,
        length: 0,
    };
    assert_eq!(set.trb()[3] >> 16 & 3, 0);
}

#[test]
fn an_interval_is_an_exponent_of_125_us() {
    // 10 ms at full speed: 80 microframes, 2^6 is the most under it.
    assert_eq!(interval(SPEED_FULL, 10), 6);
    assert_eq!(interval(SPEED_LOW, 1), 3);
    assert_eq!(interval(SPEED_FULL, 255), 10);
    // High speed says the exponent plus one.
    assert_eq!(interval(SPEED_HIGH, 4), 3);
    assert_eq!(interval(SPEED_HIGH, 0), 0);
}

/// QEMU's `usb-kbd` configuration: one boot keyboard interface.
const KEYBOARD_CONFIG: [u8; 34] = [
    9, 2, 34, 0, 1, 1, 6, 0xa0, 50, // configuration 1
    9, 4, 0, 0, 1, 3, 1, 1, 0, // interface 0: HID, boot, keyboard
    9, 0x21, 0x11, 1, 0, 1, 0x22, 63, 0, // HID: a report of 63 bytes
    7, 5, 0x81, 3, 8, 0, 7, // endpoint 1 IN, interrupt, 8 bytes, 7 ms
];

#[test]
fn a_configuration_says_its_hid_interfaces() {
    let (value, ifaces) = hid_interfaces(&KEYBOARD_CONFIG);
    assert_eq!(value, 1);
    assert_eq!(
        ifaces,
        [HidIface {
            number: 0,
            subclass: 1,
            protocol: 1,
            endpoint: (0x81, 8, 7),
            burst: Burst::default(),
            report_len: 63,
        }]
    );
    // A mass storage interface after it is no HID; one with no interrupt
    // IN endpoint is left out.
    let mut more = KEYBOARD_CONFIG.to_vec();
    more.extend([9, 4, 1, 0, 2, 8, 6, 0x50, 0, 7, 5, 0x82, 2, 0, 2, 0]);
    more.extend([9, 4, 2, 0, 0, 3, 0, 0, 0]);
    assert_eq!(hid_interfaces(&more).1.len(), 1);
    // Cut short, it says what it had.
    assert_eq!(hid_interfaces(&KEYBOARD_CONFIG[..20]).1, []);
}

#[test]
fn a_string_descriptor_is_utf16() {
    let d = [12, 3, b'Q', 0, b'E', 0, b'M', 0, b'U', 0, b' ', 0];
    assert_eq!(string_text(&d), "QEMU");
    assert_eq!(string_text(&[]), "");
    assert_eq!(string_text(&[40, 3, b'A', 0]), "A", "a length past the end");
}

/// QEMU's `usb-storage`: one bulk-only SCSI interface, bulk IN 1 and bulk
/// OUT 2.
const DISK_CONFIG: [u8; 32] = [
    9, 2, 32, 0, 1, 1, 0, 0xc0, 1, // configuration 1
    9, 4, 0, 0, 2, 8, 6, 0x50, 0, // interface 0: storage, SCSI, bulk-only
    7, 5, 0x81, 2, 0, 2, 0, // bulk IN 1, 512 bytes
    7, 5, 0x02, 2, 0, 2, 0, // bulk OUT 2
];

#[test]
fn a_configuration_says_its_disk() {
    assert_eq!(
        disk_interface(&DISK_CONFIG),
        Some(DiskIface {
            number: 0,
            bulk_in: (0x81, 512, Burst::of(0)),
            bulk_out: (0x02, 512, Burst::of(0)),
        })
    );
    assert_eq!(hid_interfaces(&DISK_CONFIG).1, []);
    // A keyboard is no disk; a disk with one endpoint is none either.
    assert_eq!(disk_interface(&KEYBOARD_CONFIG), None);
    assert_eq!(disk_interface(&DISK_CONFIG[..25]), None);
}

#[test]
fn a_command_block_and_its_status() {
    let b = cbw(7, 4096, true, &scsi_rw(false, 0x1234, 8));
    assert_eq!(&b[0..4], b"USBC");
    assert_eq!(u32::from_le_bytes(b[4..8].try_into().unwrap()), 7);
    assert_eq!(u32::from_le_bytes(b[8..12].try_into().unwrap()), 4096);
    assert_eq!((b[12], b[13], b[14]), (0x80, 0, 10));
    assert_eq!(&b[15..25], [0x28, 0, 0, 0, 0x12, 0x34, 0, 0, 8, 0]);
    let mut csw = [0u8; 13];
    csw[0..4].copy_from_slice(b"USBS");
    csw[4..8].copy_from_slice(&7u32.to_le_bytes());
    csw[12] = 1;
    assert_eq!(csw_status(&csw, 7), Some(1));
    assert_eq!(csw_status(&csw, 8), None, "another command's");
    assert_eq!(csw_status(&csw[..12], 7), None, "cut short");
}

#[test]
fn a_far_lba_takes_the_sixteen_byte_command() {
    let c = scsi_rw(true, 1 << 33, 16);
    assert_eq!(c.len(), 16);
    assert_eq!(c[0], 0x8a);
    assert_eq!(&c[2..10], (1u64 << 33).to_be_bytes());
    assert_eq!(&c[10..14], 16u32.to_be_bytes());
    assert_eq!(scsi_rw(true, 5, 1)[0], 0x2a);
}

#[test]
fn a_transfer_is_cut_at_each_64k_boundary() {
    assert_eq!(pieces(0x1_0000, 4096), [(0x1_0000, 4096)]);
    assert_eq!(
        pieces(0xf000, 0x2_0000),
        [(0xf000, 0x1000), (0x1_0000, 0x1_0000), (0x2_0000, 0xf000)]
    );
    assert_eq!(pieces(0, 0), []);
}

/// QEMU's `usb-hub`: one hub interface, its status change endpoint 1 IN.
const HUB_CONFIG: [u8; 25] = [
    9, 2, 25, 0, 1, 1, 0, 0xe0, 0, // configuration 1
    9, 4, 0, 0, 1, 9, 0, 0, 0, // interface 0: hub
    7, 5, 0x81, 3, 1, 0, 255, // interrupt IN 1, 1 byte
];

#[test]
fn a_hub_says_its_status_change_endpoint() {
    assert_eq!(
        class_interrupt_in(&HUB_CONFIG, CLASS_HUB),
        Some((0x81, 1, 255, Burst::default()))
    );
    assert_eq!(class_interrupt_in(&HUB_CONFIG, CLASS_HID), None);
    assert_eq!(
        class_interrupt_in(&KEYBOARD_CONFIG, CLASS_HID),
        Some((0x81, 8, 7, Burst::default()))
    );
}

#[test]
fn a_hub_port_is_a_tier_of_the_route() {
    assert_eq!(child_route(0, 0, 3), Some(3));
    assert_eq!(child_route(0x3, 1, 2), Some(0x23));
    assert_eq!(child_route(0, 0, 20), Some(15), "a port past 15 says 15");
    assert_eq!(child_route(0x1_1111, 5, 1), None, "five tiers at most");
}

#[test]
fn a_status_change_bitmap_names_ports_from_bit_one() {
    assert_eq!(changed_ports(&[0b0000_0110], 4), [1, 2]);
    assert_eq!(changed_ports(&[0b0000_0001], 4), [], "bit 0 is the hub");
    assert_eq!(changed_ports(&[0, 0b1], 8), [8]);
    assert_eq!(changed_ports(&[0xff], 3), [1, 2, 3]);
}

#[test]
fn a_hub_port_says_its_speed() {
    assert_eq!(hub_port_speed(0x0103, SPEED_HIGH), SPEED_FULL);
    assert_eq!(hub_port_speed(0x0303, SPEED_HIGH), SPEED_LOW);
    assert_eq!(hub_port_speed(0x0503, SPEED_HIGH), SPEED_HIGH);
}

#[test]
fn what_is_on_a_superspeed_hub_runs_at_its_speed() {
    // Bit 9 is a SuperSpeed port's power, not low speed.
    assert_eq!(hub_port_speed(0x0203, 4), 4);
    assert_eq!(hub_port_speed(0x0203, 5), 5);
}

#[test]
fn a_usb2_hub_port_clears_its_changes_by_their_bit() {
    assert_eq!(hub_change_features(0b1, false), [16]);
    assert_eq!(hub_change_features(0b1_0001, false), [16, 20]);
    assert_eq!(hub_change_features(0b1_1111, false), [16, 17, 18, 19, 20]);
}

#[test]
fn a_superspeed_hub_port_clears_its_own_changes() {
    assert_eq!(hub_change_features(0b1, true), [16]);
    // Over-current, reset, warm reset, link state, config error.
    assert_eq!(hub_change_features(0b1111_1000, true), [19, 20, 29, 25, 26]);
    // Bits 1 and 2 are not changes on a SuperSpeed hub.
    assert_eq!(hub_change_features(0b110, true), Vec::<u16>::new());
}

#[test]
fn a_firmware_that_never_lets_go_is_taken_from() {
    // Linux `quirk_usb_handoff_xhci` on its timeout: OS Owned on, BIOS
    // Owned off, the rest of the dword as it was.
    assert_eq!(taken_from_firmware(0x0101_0001), 0x0100_0001);
    assert_eq!(taken_from_firmware(0x0001_2301), 0x0100_2301);
}

#[test]
fn the_firmware_smis_go_off_and_the_reserved_bits_stay() {
    // The enables 0, 4, 13-15 on, RsvdP 1-3, 9-11 and 17 set, the RO 16 and
    // 20 and the event 29 set: what is written keeps the RsvdP bits, turns
    // the enables off and writes ones to the three RW1C events.
    let from_bios = 0x0002_0e0e | 1 | (1 << 4) | (0x7 << 13) | (1 << 16) | (1 << 20) | (1 << 29);
    assert_eq!(smis_off(from_bios), 0xe002_0e0e);
    assert_eq!(smis_off(0), 0xe000_0000);
    // What the earlier version wrote for the same register.
    assert_ne!(smis_off(from_bios), from_bios & 0xffff_0000 & !(0x7 << 13));
}

#[test]
fn a_port_with_a_device_not_driven_leaves_the_hub_running() {
    // Port 1 a webcam, port 2 never resets, port 3 the keyboard: the
    // keyboard is driven, the other two only told.
    let mut skipped = Vec::new();
    let added = walk_hub_ports(
        3,
        |p| match p {
            1 => Err(PortError::Port("no HID or disk interface".into())),
            2 => Err(PortError::Port("the hub never reset the port".into())),
            _ => Ok(Changes {
                added: vec![7],
                gone: Vec::new(),
            }),
        },
        |p, _| skipped.push(p),
    );
    assert_eq!(added, Ok(vec![7]));
    assert_eq!(skipped, [1, 2]);
}

#[test]
fn a_hub_that_stops_answering_ends_the_walk() {
    let mut looked = Vec::new();
    let r = walk_hub_ports(
        4,
        |p| {
            looked.push(p);
            if p == 2 {
                Err(PortError::Hub("no answer to a control transfer".into()))
            } else {
                Ok(Changes::default())
            }
        },
        |_, _| {},
    );
    assert!(r.is_err());
    assert_eq!(looked, [1, 2]);
}

#[test]
fn every_halting_completion_code_halts_and_the_routine_ones_do_not() {
    // Stall, transaction error, babble, data buffer error, TRB error, split
    // transaction error, and a code not known.
    for cc in [CC_STALL, 4, 3, 2, 5, 36, 200] {
        assert!(cc_halts_endpoint(cc), "{cc}");
    }
    // Success, short packet, ring underrun/overrun, event ring full, missed
    // service, and the answers to a stop or an abort.
    for cc in [CC_SUCCESS, CC_SHORT, 14, 15, 21, 23, 24, 25, 26, 27, 28] {
        assert!(!cc_halts_endpoint(cc), "{cc}");
    }
}

/// A controller made of memory: registers that read back what was written,
/// DMA memory the test owns, and nothing that answers on its own. What it
/// would answer is put on its event ring by the test.
pub(super) struct Fake {
    pub(super) x: Xhci,
    _regs: Vec<u64>,
    _dma: Vec<u64>,
    posted: usize,
}

pub(super) const FAKE_OP: usize = 0x20;

pub(super) fn fake(dma_len: usize) -> Fake {
    let mut regs = vec![0u64; 0x2000 / 8];
    // Page-aligned, as the kernel's DMA memory is.
    let mut dma = vec![0u64; (dma_len + 4096) / 8];
    let base = dma.as_mut_ptr().cast::<u8>();
    // SAFETY: inside `dma`, which has a page more than `dma_len`.
    let ptr = unsafe { base.add(base.align_offset(4096)) };
    let mut mem = Mem {
        ptr,
        daddr: ptr as u64,
        arena: Arena::new(dma_len),
    };
    let dcbaa = mem.take(8 * (MAX_SLOTS as usize + 1), 64).unwrap().0;
    let cmd = Ring::new(&mut mem, RING_LEN).unwrap();
    let (events, events_daddr) = mem.take(EVENT_LEN * 16, 64).unwrap();
    let x = Xhci {
        regs: Regs {
            at: regs.as_mut_ptr().cast(),
            size: 0x2000,
        },
        op: FAKE_OP,
        rt: 0x1000,
        db: 0x1800,
        ctx: 32,
        ports: 0,
        usb3: Vec::new(),
        mem,
        dcbaa: dcbaa.cast(),
        cmd,
        events: events.cast(),
        events_daddr,
        ev: Consumer {
            len: EVENT_LEN,
            deq: 0,
            cycle: true,
        },
        stash: VecDeque::new(),
        devices: Vec::new(),
        hids: Vec::new(),
        disks: Vec::new(),
        hubs: Vec::new(),
        fresh_disks: Vec::new(),
        fresh_hubs: Vec::new(),
        interrupts: false,
        listed: Vec::new(),
        listed_rev: 0,
        warm: vec![0; 5],
        quarantined: Vec::new(),
    };
    Fake {
        x,
        _regs: regs,
        _dma: dma,
        posted: 0,
    }
}

impl Fake {
    /// Where the next command goes.
    pub(super) fn next_command(&self) -> u64 {
        self.x.cmd.daddr + self.x.cmd.at.enq as u64 * 16
    }

    /// How many events the test has put on the event ring.
    pub(super) fn posted(&self) -> usize {
        self.posted
    }

    /// The count of events put on the ring, after another thread put some.
    pub(super) fn set_posted(&mut self, posted: usize) {
        self.posted = posted;
    }

    /// Put an event on the event ring, as the controller would.
    fn post(&mut self, mut ev: Trb) {
        let i = self.posted;
        self.posted += 1;
        ev[3] = ev[3] & !TRB_CYCLE | (i / EVENT_LEN).is_multiple_of(2) as u32;
        // SAFETY: entry `i` of the event ring, which the test owns.
        unsafe { (self.x.events as *mut Trb).add(i % EVENT_LEN).write(ev) };
    }

    /// The answer to the command that goes at `at`.
    pub(super) fn answer(&mut self, at: u64, cc: u32, slot: u8) {
        self.post([
            at as u32,
            (at >> 32) as u32,
            cc << 24,
            EV_COMMAND << 10 | (slot as u32) << 24,
        ]);
    }
}

impl Fake {
    /// A device on root port 1 in `slot`, its memory taken as enumeration
    /// takes it, and the DCBAA naming its output context.
    pub(super) fn device(&mut self, slot: u8) {
        let ep0 = Ring::new(&mut self.x.mem, RING_LEN).unwrap();
        let buf = self.x.mem.take(4096, 4096).unwrap();
        let input_ctx = self.x.mem.take(33 * 32, 64).unwrap();
        let out_ctx = self.x.mem.take(32 * 32, 64).unwrap();
        let dma = vec![
            (ep0.daddr, RING_LEN * 16),
            (buf.1, 4096),
            (input_ctx.1, 33 * 32),
            (out_ctx.1, 32 * 32),
        ];
        // SAFETY: entry `slot` of the DCBAA.
        unsafe { self.x.dcbaa.add(slot as usize).write(out_ctx.1) };
        self.x.devices.push(Device {
            port: 1,
            slot,
            path: "1".into(),
            route: 0,
            tier: 0,
            parent: None,
            tt: 0,
            ep0,
            buf,
            input_ctx,
            out_ctx,
            speed: SPEED_FULL,
            mps0: 64,
            dma,
        });
    }

    /// A disk of device `slot`, as enumeration leaves it: its index.
    pub(super) fn disk(&mut self, slot: u8) -> usize {
        let bulk_in = BulkEndpoint {
            dci: 3,
            ring: Ring::new(&mut self.x.mem, RING_LEN).unwrap(),
        };
        let bulk_out = BulkEndpoint {
            dci: 4,
            ring: Ring::new(&mut self.x.mem, RING_LEN).unwrap(),
        };
        let cbw = self.x.mem.take(64, 64).unwrap();
        let csw = self.x.mem.take(64, 64).unwrap();
        self.x.disks.push(Some(Disk {
            port: 1,
            path: "1".into(),
            unit: 1,
            slot,
            iface: 0,
            name: "a disk".into(),
            sectors: 8,
            command_max: 4096,
            bulk_in,
            bulk_out,
            tag: 0,
            cbw,
            csw,
        }));
        self.x.disks.len() - 1
    }

    fn dcbaa(&self, slot: u8) -> u64 {
        // SAFETY: entry `slot` of the DCBAA.
        unsafe { self.x.dcbaa.add(slot as usize).read() }
    }
}

#[test]
fn a_slot_disabled_leaves_the_dcbaa_and_one_refused_does_not() {
    let mut f = fake(64 * 1024);
    f.device(2);
    f.device(3);
    let at = f.next_command();
    f.answer(at, CC_SUCCESS, 2);
    f.x.forget(2);
    assert_eq!(f.dcbaa(2), 0);
    // A Disable Slot refused: the controller may still have the slot's
    // contexts, which the DCBAA goes on naming.
    let named = f.dcbaa(3);
    let at = f.next_command();
    f.answer(at, 11, 3);
    f.x.forget(3);
    assert_eq!(f.dcbaa(3), named);
    assert!(f.x.devices.is_empty());
}

#[test]
fn a_command_that_never_answers_is_aborted_and_left_a_no_op() {
    let mut f = fake(64 * 1024);
    let at = f.x.cmd.push([0, 0, 0, TRB_DISABLE_SLOT << 10 | 3 << 24]);
    f.x.abort_command(at);
    let i = ((at - f.x.cmd.daddr) / 16) as usize;
    // SAFETY: entry `i` of the command ring.
    let t = unsafe { f.x.cmd.ptr.add(i).read() };
    assert_eq!(trb_type(&t), TRB_CMD_NOOP);
    assert_eq!(t[3] & TRB_CYCLE, 1, "its cycle bit stays the controller's");
    // CRCR: Command Abort, with the pointer past the command and the
    // ring's cycle, written whole.
    let crcr =
        f.x.regs.r32(FAKE_OP + CRCR) as u64 | (f.x.regs.r32(FAKE_OP + CRCR + 4) as u64) << 32;
    assert_eq!(crcr, f.x.cmd.dequeue() | CRCR_CA);
    assert_eq!(crcr & 0x30, 0, "a pointer of 64 bytes' alignment");
    assert!(crcr & !0x3f > at);
}

#[test]
fn the_ring_stopped_event_is_no_answer_to_a_command() {
    let mut f = fake(64 * 1024);
    let at = f.next_command();
    f.answer(at, CC_CMD_RING_STOPPED, 0);
    f.answer(at, CC_SUCCESS, 5);
    assert_eq!(
        f.x.command("enable slot", [0, 0, 0, TRB_ENABLE_SLOT << 10]),
        Ok((CC_SUCCESS, 5))
    );
}

#[test]
fn a_device_that_went_and_came_back_is_driven_again() {
    use PortAction::*;
    assert_eq!(port_action(true, false, true, false), Attach);
    assert_eq!(port_action(false, true, true, false), Detach);
    // Still connected, but the connection changed since it was driven: its
    // slot is a dead one.
    assert_eq!(port_action(true, true, true, false), Reattach);
    // Only another change (a reset's, an enable's) on a driven port.
    assert_eq!(port_action(true, true, false, false), Nothing);
    assert_eq!(port_action(false, false, true, false), Nothing);
}

#[test]
fn a_device_not_driven_is_tried_again_only_when_it_comes_again() {
    use PortAction::*;
    // The reset that trying it caused (PRC, no CSC): not again.
    assert_eq!(port_action(true, false, false, false), Nothing);
    // Plugged in again.
    assert_eq!(port_action(true, false, true, false), Attach);
}

#[test]
fn memory_given_back_is_handed_out_again() {
    let mut a = Arena::new(64 * 1024);
    let ring = a.take(512, 64).unwrap();
    let page = a.take(4096, 4096).unwrap();
    assert_eq!(page % 4096, 0);
    let used = a.used();
    a.give(ring, 512);
    a.give(page, 4096);
    assert_eq!(a.used(), 0, "the padding before the page went back too");
    assert_eq!(
        a,
        Arena::new(64 * 1024),
        "all of it one untouched block again"
    );
    // The same pieces again land where they were.
    assert_eq!(a.take(512, 64), Some(ring));
    assert_eq!(a.take(4096, 4096), Some(page));
    assert_eq!(a.used(), used);
}

#[test]
fn a_piece_given_back_in_the_middle_is_the_best_fit() {
    let mut a = Arena::new(64 * 1024);
    let first = a.take(64, 64).unwrap();
    let mid = a.take(512, 64).unwrap();
    let last = a.take(64, 64).unwrap();
    a.give(mid, 512);
    // A small piece takes the start of the hole; the rest stays free.
    assert_eq!(a.take(64, 64), Some(mid));
    assert_eq!(a.take(448, 64), Some(mid + 64));
    assert!(a.take(64, 64).unwrap() > last);
    assert!(first < mid);
}

#[test]
fn nothing_handed_out_crosses_a_page() {
    let mut a = Arena::new(64 * 1024);
    a.take(4000, 64).unwrap();
    let ctx = a.take(33 * 64, 64).unwrap();
    assert_eq!(ctx / 4096, (ctx + 33 * 64 - 1) / 4096);
    assert_eq!(a.take(64 * 1024, 64), None, "no room");
}

#[test]
fn plugging_a_device_in_and_out_forever_fits() {
    // 64 KiB of controller memory, and a thousand plugs of a device that
    // takes 6 KiB: each one's memory goes back with its slot.
    let mut f = fake(64 * 1024);
    let base = f.x.mem.arena.used();
    for _ in 0..1000 {
        f.device(4);
        let d = f.x.device(4).unwrap();
        let ring = f.x.ring_for(d).unwrap();
        assert!(ring.daddr != 0);
        for _ in 0..IN_FLIGHT {
            f.x.take_for(d, 64, 64).unwrap();
        }
        let at = f.next_command();
        f.answer(at, CC_SUCCESS, 4);
        f.x.forget(4);
    }
    assert_eq!(f.x.mem.arena.used(), base);
}

#[test]
fn a_slot_not_disabled_keeps_its_memory() {
    let mut f = fake(64 * 1024);
    let base = f.x.mem.arena.used();
    f.device(4);
    let at = f.next_command();
    f.answer(at, 11, 4);
    f.x.forget(4);
    assert!(
        f.x.mem.arena.used() > base,
        "the controller may still use it"
    );
}

#[test]
fn what_a_slot_said_before_it_went_is_no_news_of_the_next() {
    let mut f = fake(64 * 1024);
    f.device(4);
    f.x.stash.push_back([
        0,
        0,
        CC_SUCCESS << 24,
        EV_TRANSFER << 10 | 4 << 24 | 3 << 16,
    ]);
    f.x.stash.push_back([
        0,
        0,
        CC_SUCCESS << 24,
        EV_TRANSFER << 10 | 5 << 24 | 3 << 16,
    ]);
    let at = f.next_command();
    f.answer(at, CC_SUCCESS, 4);
    f.x.forget(4);
    assert_eq!(f.x.stash.len(), 1);
    assert_eq!(f.x.stash[0][3] >> 24, 5);
}

#[test]
fn a_boot_report_takes_a_small_buffer() {
    assert_eq!(report_buffer(8, true), 8);
    assert_eq!(report_buffer(1024, true), 64);
    assert_eq!(report_buffer(1024, false), 1024);
    assert_eq!(report_buffer(0, false), 1);
}

impl Fake {
    /// A keyboard of device `slot` (made with [`Fake::device`]) on
    /// endpoint `dci`, its buffers queued.
    fn keyboard(&mut self, slot: u8, dci: u8) -> usize {
        let d = self.x.device(slot).unwrap();
        let mut ep = InEndpoint {
            dci,
            ring: self.x.ring_for(d).unwrap(),
            mps: 8,
            pending: Vec::new(),
            stalled: false,
        };
        for _ in 0..IN_FLIGHT {
            let (p, daddr) = self.x.take_for(d, 8, 64).unwrap();
            queue_in(&mut ep, p, daddr);
        }
        self.x.hids.push(Some(Hid {
            port: 1,
            path: "1".into(),
            slot,
            iface: 0,
            name: "kbd".into(),
            id: [0; 3],
            role: Role::Keyboard(Keyboard::default()),
            ep,
        }));
        self.x.hids.len() - 1
    }

    /// A hub of device `slot` (made with [`Fake::device`]) with `ports`
    /// ports, as `hub_start` leaves one.
    pub(super) fn hub(&mut self, slot: u8, ports: u8) -> usize {
        let d = self.x.device(slot).unwrap();
        let ep = InEndpoint {
            dci: 3,
            ring: self.x.ring_for(d).unwrap(),
            mps: 1,
            pending: Vec::new(),
            stalled: false,
        };
        self.x.hubs.push(Some(Hub {
            slot,
            ports,
            super_speed: false,
            ep,
            tries: vec![0; ports as usize + 1],
        }));
        self.x.hubs.len() - 1
    }

    fn transfer(&mut self, slot: u8, dci: u8, at: u64, cc: u32) {
        self.post([
            at as u32,
            (at >> 32) as u32,
            cc << 24,
            EV_TRANSFER << 10 | (slot as u32) << 24 | (dci as u32) << 16,
        ]);
    }

    /// Answer the command that goes at `at` once it is queued, from
    /// another thread, as the controller would: for commands the driver
    /// sends after it has taken every event there was.
    fn answer_when_queued(&mut self, at: u64, cc: u32, slot: u8) -> std::thread::JoinHandle<()> {
        let i = self.posted;
        self.posted += 1;
        let cycle = (i / EVENT_LEN).is_multiple_of(2) as u32;
        let ev = self.x.events as usize + (i % EVENT_LEN) * 16;
        let trb = at as usize;
        std::thread::spawn(move || {
            // SAFETY: the command's TRB and the event's entry, in memory
            // the test keeps until it joins this thread.
            unsafe {
                let w3 = (trb as *const u32).add(3);
                while trb_type(&[0, 0, 0, std::ptr::read_volatile(w3)]) == 0 {
                    std::thread::yield_now();
                }
                let e = ev as *mut u32;
                std::ptr::write_volatile(e, at as u32);
                std::ptr::write_volatile(e.add(1), (at >> 32) as u32);
                std::ptr::write_volatile(e.add(2), cc << 24);
                fence(Ordering::SeqCst);
                std::ptr::write_volatile(e.add(3), EV_COMMAND << 10 | (slot as u32) << 24 | cycle);
            }
        })
    }

    fn ep(&self, hid: usize) -> &InEndpoint {
        &self.x.hids[hid].as_ref().unwrap().ep
    }
}

#[test]
fn a_transaction_error_resets_the_endpoint_and_requeues_everything() {
    let mut f = fake(64 * 1024);
    f.device(2);
    let k = f.keyboard(2, 3);
    let first = f.ep(k).pending[0].0;
    // A USB Transaction Error: the endpoint is Halted. Reset Endpoint and
    // Set TR Dequeue go to the controller, then every buffer is queued
    // again past what the ring held.
    f.transfer(2, 3, first, 4);
    let reset = f.next_command();
    let a = f.answer_when_queued(reset, CC_SUCCESS, 2);
    let b = f.answer_when_queued(reset + 16, CC_SUCCESS, 2);
    let found = f.x.service();
    a.join().unwrap();
    b.join().unwrap();
    assert!(found.reports.is_empty());
    let ep = f.ep(k);
    assert_eq!(ep.pending.len(), IN_FLIGHT);
    assert!(ep.pending.iter().all(|&(at, _, _)| at != 0 && at != first));
    assert!(!ep.stalled);
    // SAFETY: the two commands' entries of the command ring.
    let (c0, c1) = unsafe {
        let i = ((reset - f.x.cmd.daddr) / 16) as usize;
        (f.x.cmd.ptr.add(i).read(), f.x.cmd.ptr.add(i + 1).read())
    };
    assert_eq!(trb_type(&c0), TRB_RESET_EP);
    assert_eq!(trb_type(&c1), TRB_SET_TR_DEQUEUE);
}

#[test]
fn an_endpoint_that_did_not_halt_keeps_its_live_transfers() {
    let mut f = fake(64 * 1024);
    f.device(2);
    let k = f.keyboard(2, 3);
    let live: Vec<u64> = f.ep(k).pending[1..].iter().map(|p| p.0).collect();
    let first = f.ep(k).pending[0].0;
    f.transfer(2, 3, first, 4);
    let reset = f.next_command();
    let a = f.answer_when_queued(reset, CC_CONTEXT_STATE, 2);
    f.x.service();
    a.join().unwrap();
    let ep = f.ep(k);
    // The seven still on the ring stay as they were; the one that ended
    // is queued again.
    assert_eq!(ep.pending.len(), IN_FLIGHT);
    assert_eq!(
        ep.pending[..IN_FLIGHT - 1]
            .iter()
            .map(|p| p.0)
            .collect::<Vec<_>>(),
        live
    );
    assert!(ep.pending[IN_FLIGHT - 1].0 > *live.last().unwrap());
}

#[test]
fn a_missed_service_only_queues_the_buffer_again() {
    let mut f = fake(64 * 1024);
    f.device(2);
    let k = f.keyboard(2, 3);
    let first = f.ep(k).pending[0].0;
    let cmd_before = f.next_command();
    f.transfer(2, 3, first, 23);
    f.x.service();
    assert_eq!(f.next_command(), cmd_before, "no command for it");
    assert_eq!(f.ep(k).pending.len(), IN_FLIGHT);
}

#[test]
fn an_event_left_on_the_ring_is_pending() {
    let mut f = fake(64 * 1024);
    assert!(!f.x.pending());
    // An event that came after the last one a disk's command took, while
    // its interrupt was held back: whoever let go of the controller must
    // still see it waits.
    f.transfer(2, 3, 0x1000, CC_SUCCESS);
    assert!(f.x.pending());
    f.x.service();
    assert!(!f.x.pending());
}

/// A request with no data stage to device `slot` of `f`: where its setup
/// and status TRBs go.
fn next_control(f: &Fake, slot: u8) -> (u64, u64) {
    let d = &f.x.devices[f.x.device(slot).unwrap()];
    let setup = d.ep0.daddr + d.ep0.at.enq as u64 * 16;
    (setup, setup + 16)
}

const SET_IDLE: Setup = Setup {
    request_type: 0x21,
    request: HID_SET_IDLE,
    value: 0,
    index: 0,
    length: 0,
};

#[test]
fn what_an_earlier_request_said_is_no_answer_to_this_one() {
    let mut f = fake(64 * 1024);
    f.device(2);
    // A request stopped before: its endpoint says so, after the fact.
    f.x.stash
        .push_back([0x40, 0, 26 << 24, EV_TRANSFER << 10 | 2 << 24 | 1 << 16]);
    let (_, status) = next_control(&f, 2);
    f.transfer(2, 1, status, CC_SUCCESS);
    let d = f.x.device(2).unwrap();
    assert_eq!(f.x.control(d, SET_IDLE, &[]), Ok(0));
}

#[test]
fn a_request_that_never_ends_is_taken_off_the_ring() {
    let mut f = fake(64 * 1024);
    f.device(2);
    let stop = f.next_command();
    let a = f.answer_when_queued(stop, CC_SUCCESS, 2);
    let b = f.answer_when_queued(stop + 16, CC_CONTEXT_STATE, 2);
    let c = f.answer_when_queued(stop + 32, CC_SUCCESS, 2);
    let d = f.x.device(2).unwrap();
    assert!(f.x.control(d, SET_IDLE, &[]).is_err());
    for t in [a, b, c] {
        t.join().unwrap();
    }
    // SAFETY: the three commands' entries of the command ring.
    let cmds: Vec<Trb> = (0..3)
        .map(|k| unsafe {
            let i = ((stop - f.x.cmd.daddr) / 16) as usize + k;
            f.x.cmd.ptr.add(i).read()
        })
        .collect();
    assert_eq!(trb_type(&cmds[0]), TRB_STOP_EP);
    assert_eq!(trb_type(&cmds[2]), TRB_SET_TR_DEQUEUE);
    assert_eq!(cmds[2][3] >> 16 & 0x1f, 1, "endpoint 0");
    // The ring starts again where the next request goes.
    let deq = cmds[2][0] as u64 | (cmds[2][1] as u64) << 32;
    assert_eq!(deq, f.x.devices[d].ep0.dequeue());
}

#[test]
fn a_controller_without_64_bit_addressing_gets_low_memory() {
    // AC64 set, an Intel part: anywhere.
    assert!(!dma32(1, 0x8086_a36d));
    // AC64 clear.
    assert!(dma32(0, 0x8086_a36d));
    // An ASM2142 says AC64 and does not mean it.
    assert!(dma32(1, 0x1b21_2142));
    assert!(dma32(1, 0x1b21_3242));
    // A kernel that does not say which part it is: AC64 alone.
    assert!(!dma32(1, 0));
}

#[test]
fn a_hub_clears_the_changes_of_itself() {
    assert_eq!(hub_own_change_features(0), Vec::<u16>::new());
    assert_eq!(hub_own_change_features(1), [0]);
    assert_eq!(hub_own_change_features(3), [0, 1]);
    // Bits it does not have are not features to clear.
    assert_eq!(hub_own_change_features(0x10), Vec::<u16>::new());
    // Bit 0 of the bitmap is the hub itself, never a port.
    assert_eq!(changed_ports(&[0x01], 4), Vec::<u8>::new());
}

#[test]
fn a_hub_port_is_tried_four_times_and_then_left_until_it_changes() {
    // The walk that follows a hub carries no change of any kind, so the
    // first try cannot ask for one.
    let mut tries = 0;
    for expected in 1..=PORT_INIT_TRIES {
        tries = hub_port_tries(tries, false).expect("owed a try");
        assert_eq!(tries, expected);
    }
    assert_eq!(hub_port_tries(tries, false), None, "left alone");
    // Plugged in again: the count starts over.
    assert_eq!(hub_port_tries(tries, true), Some(1));
}

#[test]
fn a_port_is_reset_once_its_connection_has_read_the_same_for_long_enough() {
    let none = Duration::ZERO;
    assert_eq!(debounce(true, none, none), Debounce::Wait);
    assert_eq!(debounce(false, none, none), Debounce::Wait);
    assert_eq!(
        debounce(true, DEBOUNCE_STABLE, DEBOUNCE_STABLE),
        Debounce::Settled
    );
    assert_eq!(
        debounce(false, DEBOUNCE_STABLE, DEBOUNCE_STABLE),
        Debounce::Gone
    );
    // A connection that keeps coming and going never settles, and the
    // port is left alone rather than reset in the middle of the bounce.
    assert_eq!(debounce(true, none, DEBOUNCE_TIMEOUT), Debounce::GaveUp);
}

#[test]
fn an_endpoint_still_halted_is_reset_again_and_its_keys_go_up() {
    let mut f = fake(64 * 1024);
    f.device(2);
    let k = f.keyboard(2, 3);
    let d = f.x.device(2).unwrap();
    let (buf, daddr) = f.x.take_for(d, 8, 64).unwrap();
    // The endpoint halted and the reset of that pass did not take (the
    // controller never answered it): a halted endpoint transfers nothing,
    // so no interrupt of its own ever comes to ask again.
    let mut asked = Vec::new();
    hold_halted(f.x.in_endpoint(2, 3).unwrap(), buf, daddr, 2, &mut asked);
    assert_eq!(asked, [(2, 3)]);
    assert!(f.x.stalled_any());
    assert!(
        f.x.service().reports.is_empty(),
        "nothing arrives from a halted endpoint"
    );
    assert!(f.x.stalled_any(), "and nothing in that pass asks again");
    // Asked again: Reset Endpoint and Set TR Dequeue, and every buffer it
    // held is queued once more.
    let reset = f.next_command();
    let a = f.answer_when_queued(reset, CC_SUCCESS, 2);
    let b = f.answer_when_queued(reset + 16, CC_SUCCESS, 2);
    let mute = f.x.retry_stalls();
    a.join().unwrap();
    b.join().unwrap();
    assert!(mute.is_empty(), "it runs again, so no key is let go");
    assert!(!f.x.stalled_any());
    let ep = f.ep(k);
    assert_eq!(ep.pending.len(), IN_FLIGHT + 1);
    assert!(ep.pending.iter().all(|&(at, _, _)| at != 0));
}

#[test]
fn one_look_at_a_port_says_what_is_on_it_and_acknowledges_what_changed() {
    let mut f = fake(4096);
    f.x.ports = 1;
    let at = FAKE_OP + PORTSC;
    // A device is on the port, enabled, and its connection has changed:
    // the plug that is being waited out.
    f.x.regs.w32(at, PORT_CCS | PORT_PED | PORT_CSC | PORT_PRC);
    assert!(f.x.sample_port(1), "a device is on it");
    // The two changes it read are acknowledged (a write of 1 clears them
    // in the controller), and nothing that a write of 1 would act on --
    // PED, PR, the warm reset -- goes back from the sample.
    let wrote = f.x.regs.r32(at);
    assert_eq!(wrote & PORT_CHANGES, PORT_CSC | PORT_PRC);
    assert_eq!(wrote & (PORT_PED | PORT_PR | 1 << 31), 0);
    assert_eq!(wrote & PORT_CCS, PORT_CCS, "the sample's own bits stay");
    // Nothing on it, nothing changed.
    f.x.regs.w32(at, 0);
    assert!(!f.x.sample_port(1));
}

#[test]
fn a_hub_just_plugged_in_is_handed_over_to_be_walked_port_by_port() {
    let mut f = fake(64 * 1024);
    f.device(3);
    let h = f.hub(3, 4);
    assert_eq!(f.x.hub_ports(h), 4);
    assert_eq!(f.x.hub_ports(h + 1), 0, "a hub that is not there has none");
    // `hub_start` leaves the walk to the caller, with how long its ports
    // need before they are worth reading.
    f.x.fresh_hubs.push((h, Duration::from_millis(100)));
    assert_eq!(f.x.take_fresh_hubs(), [(h, Duration::from_millis(100))]);
    assert!(
        f.x.take_fresh_hubs().is_empty(),
        "handed over once, or the walk runs for ever"
    );
}

#[test]
fn a_root_port_that_could_not_be_driven_is_tried_again_four_times() {
    // What a cold boot leaves: a device sitting on the port, nothing
    // driven on it, and no change of the port ever coming again.
    let mut tries = 0;
    for expected in 1..=PORT_INIT_TRIES {
        tries = root_port_retry(tries, true).expect("owed a try");
        assert_eq!(tries, expected);
    }
    assert_eq!(root_port_retry(tries, true), None, "left alone");
    // Nothing there any more, or something driven there already: there is
    // nothing to try, whatever the count says.
    assert_eq!(root_port_retry(0, false), None);
}

/// SCSI rellena a la derecha con ESPACIOS, y un aparato malo mete control
/// donde deberia haber texto: lo que llega a `/sys` tiene que ser legible.
#[test]
fn el_nombre_de_un_inquiry_sale_sin_relleno_y_sin_control() {
    assert_eq!(scsi_text(b"SanDisk "), "SanDisk");
    assert_eq!(scsi_text(b"Ultra           "), "Ultra");
    // Vacio del todo: un aparato que no dice nada.
    assert_eq!(scsi_text(b"        "), "");
    assert_eq!(scsi_text(b""), "");
    // Control dentro: se ve, y no rompe la linea de quien lo imprima.
    assert_eq!(scsi_text(b"Kings\x00ton"), "Kings.ton");
    assert_eq!(scsi_text(b"a\nb\tc"), "a.b.c");
    // Y el recorte es por los dos lados, que es como lo deja el nucleo.
    assert_eq!(scsi_text(b"  Generic  "), "Generic");
}

#[test]
fn a_root_port_says_in_the_log_what_it_reads() {
    // A keyboard on a USB 2 port: connected, enabled, link U0, speed 2.
    let up = PORT_CCS | PORT_PED | PORT_PP | 2 << 10;
    let said = port_say(up);
    assert!(said.contains("a device"), "{said}");
    assert!(said.contains("enabled"), "{said}");
    assert!(said.contains("speed 2"), "{said}");
    assert!(!said.contains("NO POWER"), "{said}");
    // A port with nothing on it, and one the driver never gave power to:
    // that is the difference the log could not tell before.
    let empty = port_say(up & !(PORT_CCS | PORT_PED));
    assert!(empty.contains("nothing"), "{empty}");
    assert!(empty.contains("not enabled"), "{empty}");
    assert!(port_say(up & !PORT_PP).contains("NO POWER"));
}

#[test]
fn two_interfaces_on_one_endpoint_leave_the_second_out() {
    let at = |number, addr| HidIface {
        number,
        subclass: 1,
        protocol: 1,
        endpoint: (addr, 8, 10),
        burst: Burst::default(),
        report_len: 0,
    };
    // The controller has one context per endpoint: a device that names
    // 0x81 from two interfaces gets ONE driven, and the other is left
    // out rather than writing the same context a second time.
    let (driven, left) = one_per_endpoint(vec![at(0, 0x81), at(1, 0x81)]);
    assert_eq!(driven, vec![at(0, 0x81)]);
    assert_eq!(left, vec![at(1, 0x81)]);
    // Two interfaces with endpoints of their own: both driven, in order.
    let (driven, left) = one_per_endpoint(vec![at(0, 0x81), at(1, 0x82)]);
    assert_eq!(driven, vec![at(0, 0x81), at(1, 0x82)]);
    assert!(left.is_empty());
    // The direction bit is not part of the number: 0x81 and 0x01 are the
    // same endpoint, and an IN one is odd (xHCI 1.2 §4.5.1).
    assert_eq!(endpoint_dci(0x81), 3);
    assert_eq!(endpoint_dci(0x01), 3);
    assert_eq!(endpoint_dci(0x82), 5);
}

#[test]
fn only_the_alternate_setting_the_device_is_on_is_an_interface() {
    // A configuration with one HID interface in two alternate settings,
    // both naming endpoint 0x81. Taken as two interfaces, the second
    // wrote the first's endpoint context a second time and the keyboard
    // went mute. Config header, then alt 0, then alt 1.
    let mut config = vec![9, DESC_CONFIG as u8, 0, 0, 1, 1, 0, 0x80, 50];
    for alt in [0u8, 1] {
        config.extend_from_slice(&[9, DESC_INTERFACE, 0, alt, 1, CLASS_HID, 1, 1, 0]);
        config.extend_from_slice(&[9, DESC_HID, 0x11, 1, 0, 1, DESC_REPORT as u8, 65, 0]);
        config.extend_from_slice(&[7, DESC_ENDPOINT, 0x81, 3, 8, 0, 10]);
    }
    let (_, ifaces) = hid_interfaces(&config);
    assert_eq!(ifaces.len(), 1, "only alt 0: {ifaces:?}");
    assert_eq!(ifaces[0].endpoint.0, 0x81);
}

#[test]
fn a_reset_endpoint_the_controller_refused_leaves_it_halted() {
    assert_eq!(reset_endpoint_took(CC_SUCCESS), Ok(true));
    // Not halted after all: it runs on, nothing to requeue.
    assert_eq!(reset_endpoint_took(CC_CONTEXT_STATE), Ok(false));
    // Refused. Read as "reset done", this marked a halted endpoint
    // healthy, and a halted endpoint raises no interrupt of its own, so
    // nobody ever asked again: mute for good.
    assert_eq!(reset_endpoint_took(CC_STALL), Err(CC_STALL));
    assert_eq!(reset_endpoint_took(11), Err(11));
}

#[test]
fn a_disk_whose_slot_was_disabled_is_not_quarantined() {
    let mut f = fake(256 * 1024);
    f.device(2);
    let k = f.disk(2);
    let at = f.next_command();
    f.answer(at, CC_SUCCESS, 2);
    let gone = f.x.forget(2);
    assert_eq!(gone.quarantined, Vec::<usize>::new());
    assert!(f.x.disks[k].is_none(), "the disk went all the same");
    assert!(!f.x.disk_quarantined(k), "its window may go back");
}

#[test]
fn a_disk_whose_slot_stayed_is_quarantined() {
    let mut f = fake(256 * 1024);
    f.device(2);
    let k = f.disk(2);
    // Disable Slot refused with a Context State Error: the controller may
    // still hold the slot, its endpoint contexts and the rings they name.
    let at = f.next_command();
    f.answer(at, 19, 2);
    let gone = f.x.forget(2);
    assert_eq!(gone.quarantined, vec![k]);
    assert!(f.x.disks[k].is_none());
    assert!(
        f.x.disk_quarantined(k),
        "its window must not be unpinned or unmapped"
    );
}

#[test]
fn every_disk_of_a_slot_that_stayed_is_quarantined() {
    let mut f = fake(512 * 1024);
    f.device(2);
    let a = f.disk(2);
    let b = f.disk(2);
    let at = f.next_command();
    f.answer(at, 19, 2);
    assert_eq!(f.x.forget(2).quarantined, vec![a, b]);
    assert!(f.x.disk_quarantined(a) && f.x.disk_quarantined(b));
}

#[test]
fn a_disk_behind_a_hub_whose_slot_stayed_is_quarantined() {
    let mut f = fake(512 * 1024);
    f.device(2);
    f.device(3);
    f.x.devices[1].parent = Some((2, 1));
    let k = f.disk(3);
    // The child's Disable Slot is refused, the hub's taken.
    let at = f.next_command();
    f.answer(at, 19, 3);
    let at = f.next_command();
    f.answer(at, CC_SUCCESS, 2);
    assert_eq!(
        f.x.forget(2).quarantined,
        vec![k],
        "what the child left comes up through the hub"
    );
    assert!(f.x.disk_quarantined(k));
}

#[test]
fn a_disk_that_failed_on_a_device_that_stays_is_quarantined() {
    let mut f = fake(256 * 1024);
    f.device(2);
    let k = f.disk(2);
    f.keyboard(2, 3);
    // No Disable Slot is sent at all: the device stays for its keyboard,
    // so nothing stopped the disk's two bulk endpoints.
    let at = f.next_command();
    assert!(f.x.disk_failed(k), "quarantined");
    assert_eq!(f.next_command(), at, "no command was sent");
    assert!(f.x.disk_quarantined(k));
    assert!(f.x.hids[0].is_some(), "the keyboard is driven on");
}

#[test]
fn a_disk_that_failed_on_a_device_of_its_own_takes_the_slot_with_it() {
    let mut f = fake(256 * 1024);
    f.device(2);
    let k = f.disk(2);
    let at = f.next_command();
    f.answer(at, CC_SUCCESS, 2);
    assert!(!f.x.disk_failed(k), "the slot went: nothing to quarantine");
    assert!(f.x.devices.is_empty());
    assert!(!f.x.disk_quarantined(k));
}

#[test]
fn a_disk_that_failed_twice_answers_what_it_answered() {
    let mut f = fake(256 * 1024);
    f.device(2);
    let k = f.disk(2);
    let at = f.next_command();
    f.answer(at, 19, 2);
    assert!(f.x.disk_failed(k));
    // Asked again with the disk already gone: still quarantined, and
    // nothing is pushed onto the list a second time.
    assert!(f.x.disk_failed(k));
    assert_eq!(f.x.quarantined, vec![k]);
}

#[test]
fn a_stop_or_a_reset_the_endpoint_was_not_in_the_state_for_is_no_failure() {
    assert_eq!(stop_or_reset_took(CC_SUCCESS), Ok(true));
    // A halted endpoint refuses the stop, a running one the reset, and a
    // stopped one both: the other command of the pair did the work.
    assert_eq!(stop_or_reset_took(CC_CONTEXT_STATE), Ok(false));
    // Everything else leaves the endpoint where it was.
    for cc in [0, 5, CC_STALL, 11, 17, 20, 21, 22] {
        assert_eq!(stop_or_reset_took(cc), Err(cc), "{cc}");
    }
}

impl Fake {
    /// The three answers of one endpoint recovery, in order, queued ahead
    /// of the commands they answer.
    fn answer_restart(&mut self, stop: u32, reset: u32, dequeue: u32) {
        let at = self.next_command();
        for (i, cc) in [stop, reset, dequeue].into_iter().enumerate() {
            self.answer(at + i as u64 * 16, cc, 2);
        }
    }

    /// A stale transfer event of endpoint `dci` of slot 2 in the stash.
    fn stash_transfer(&mut self, dci: u8) {
        self.x
            .stash
            .push_back([0, 0, 0, EV_TRANSFER << 10 | 2 << 24 | (dci as u32) << 16]);
    }
}

#[test]
fn a_stop_endpoint_refused_leaves_the_endpoint_stuck_and_sends_nothing_more() {
    let mut f = fake(64 * 1024);
    let at = f.next_command();
    // 11 is a TRB Error: nothing to do with the endpoint's state.
    f.answer(at, 11, 2);
    assert_eq!(
        f.x.restart_endpoint(2, 3, 0x1000),
        Err(Stuck {
            what: "stop endpoint",
            cc: Some(11)
        })
    );
    assert_eq!(
        f.next_command(),
        at + 16,
        "only the stop went: the reset and the dequeue are not sent"
    );
}

#[test]
fn a_reset_endpoint_refused_leaves_the_endpoint_stuck() {
    let mut f = fake(64 * 1024);
    let at = f.next_command();
    f.answer(at, CC_SUCCESS, 2);
    f.answer(at + 16, 11, 2);
    assert_eq!(
        f.x.restart_endpoint(2, 3, 0x1000),
        Err(Stuck {
            what: "reset endpoint",
            cc: Some(11)
        })
    );
    assert_eq!(f.next_command(), at + 32, "the dequeue is not sent");
}

#[test]
fn a_set_dequeue_refused_leaves_the_endpoint_stuck() {
    let mut f = fake(64 * 1024);
    f.answer_restart(CC_SUCCESS, CC_CONTEXT_STATE, CC_CONTEXT_STATE);
    assert_eq!(
        f.x.restart_endpoint(2, 3, 0x1000),
        Err(Stuck {
            what: "set dequeue",
            cc: Some(CC_CONTEXT_STATE)
        }),
        "its ring is where it was, behind whatever stopped it"
    );
}

#[test]
fn an_endpoint_recovery_the_controller_never_answers_is_stuck_without_a_code() {
    let mut f = fake(64 * 1024);
    // Nothing is put on the event ring at all.
    let stuck = f.x.restart_endpoint(2, 3, 0x1000).unwrap_err();
    assert_eq!(stuck.what, "stop endpoint");
    assert_eq!(stuck.cc, None, "it may still be running the command");
    assert!(
        format!("{stuck}").contains("may still be running"),
        "{stuck}"
    );
}

#[test]
fn only_an_endpoint_proven_stopped_has_its_stale_events_dropped() {
    // Stuck: the controller is not through with the ring, so what it said
    // of it stays where it is.
    let mut f = fake(64 * 1024);
    f.stash_transfer(3);
    f.answer_restart(CC_SUCCESS, CC_CONTEXT_STATE, CC_CONTEXT_STATE);
    assert!(f.x.restart_endpoint(2, 3, 0x1000).is_err());
    assert_eq!(f.x.stash.len(), 1, "nothing is dropped");
    // Stopped: they name nothing that is still coming.
    let mut f = fake(64 * 1024);
    f.stash_transfer(3);
    f.stash_transfer(5);
    f.answer_restart(CC_SUCCESS, CC_CONTEXT_STATE, CC_SUCCESS);
    assert!(f.x.restart_endpoint(2, 3, 0x1000).is_ok());
    assert_eq!(f.x.stash.len(), 1, "only the other endpoint's is left");
    assert_eq!(f.x.stash[0][3] >> 16 & 0x1f, 5);
}

#[test]
fn a_disk_whose_bulk_endpoint_is_stuck_goes_with_its_memory_left_to_the_controller() {
    let mut f = fake(256 * 1024);
    f.device(2);
    let k = f.disk(2);
    f.answer_restart(11, 0, 0);
    let stuck = f.x.bulk_restart(k, true).unwrap_err();
    assert_eq!(stuck.what, "stop endpoint");
    assert!(f.x.disks[k].is_none(), "the disk goes");
    assert!(
        f.x.disk_quarantined(k),
        "nobody may unpin or unmap its window"
    );
}

#[test]
fn a_disk_whose_bulk_endpoint_came_back_keeps_its_memory() {
    let mut f = fake(256 * 1024);
    f.device(2);
    let k = f.disk(2);
    f.answer_restart(CC_SUCCESS, CC_CONTEXT_STATE, CC_SUCCESS);
    assert_eq!(f.x.bulk_restart(k, true).unwrap(), Some((2, 3)));
    assert!(f.x.disks[k].is_some());
    assert!(!f.x.disk_quarantined(k));
}

#[test]
fn a_disk_already_gone_has_no_endpoint_to_bring_back() {
    let mut f = fake(256 * 1024);
    f.device(2);
    let k = f.disk(2);
    f.x.disks[k] = None;
    let at = f.next_command();
    assert_eq!(f.x.bulk_restart(k, true), Ok(None));
    assert_eq!(f.next_command(), at, "no command was sent");
}

#[test]
fn a_reset_recovery_stops_at_the_endpoint_it_could_not_bring_back() {
    let mut f = fake(256 * 1024);
    f.device(2);
    let k = f.disk(2);
    // Its device is gone from the list, so no class reset is sent and
    // the recovery starts at the endpoints.
    f.x.disks[k].as_mut().unwrap().slot = 9;
    let at = f.next_command();
    // The IN endpoint's stop is refused; the OUT endpoint is not tried,
    // and the disk goes with a Disable Slot that the controller takes.
    f.answer(at, 11, 9);
    f.answer(at + 16, CC_SUCCESS, 9);
    let stuck = f.x.disk_reset(k).unwrap_err();
    assert_eq!(stuck.what, "stop endpoint");
    let n = (f.next_command() - at) / 16;
    let cmds: Vec<u32> = (0..n)
        .map(|j| {
            let i = ((at - f.x.cmd.daddr) / 16) as usize + j as usize;
            // SAFETY: entry of the command ring, which the test owns.
            trb_type(&unsafe { f.x.cmd.ptr.add(i).read() })
        })
        .collect();
    assert_eq!(
        cmds,
        vec![TRB_STOP_EP, TRB_DISABLE_SLOT],
        "no reset, no dequeue, and no second endpoint"
    );
    assert!(f.x.disks[k].is_none());
    // Its slot went, so the controller let the rings go with it.
    assert!(!f.x.disk_quarantined(k));
}

/// A device as `enumerate` records it for `/sys/bus/usb/devices`.
fn seen(slot: u8, path: &str) -> crate::usbsys::Seen {
    crate::usbsys::Seen {
        slot,
        path: String::from(path),
        vendor: 0x1a2c,
        product: 0x2d23,
        bcd_device: 0x0110,
        version: 0x0110,
        interfaces: 2,
        speed: 1,
        maker: String::from("DaKai"),
        name: String::from("USB Keyboard"),
        ..Default::default()
    }
}

#[test]
fn what_the_kernel_is_told_changes_only_when_the_devices_do() {
    let mut f = fake(64 * 1024);
    // Nothing to say at revision 0, and nothing new to say either.
    assert!(f.x.usb_announcement("00:14.0", 0).is_none());
    f.x.note(seen(3, "2"));
    let (text, rev) = f.x.usb_announcement("00:14.0", 0).unwrap();
    assert!(text.starts_with("00:14.0\n"));
    assert_eq!(text.lines().count(), 2);
    // Said once: a service pass that changed nothing is not a system call.
    assert!(f.x.usb_announcement("00:14.0", rev).is_none());
    // And the same device enumerated again is the same device.
    f.x.note(seen(3, "2"));
    assert!(f.x.usb_announcement("00:14.0", rev).is_none());
    // A second device is news.
    f.x.note(seen(4, "8"));
    let (text, rev2) = f.x.usb_announcement("00:14.0", rev).unwrap();
    assert_eq!(text.lines().count(), 3);
    assert_ne!(rev2, rev);
}

/// A controller with nothing on it is announced too, once: its bus and
/// root hub are how `lsusb` shows the controller was found at all. The
/// driver's first look passes [`Xhci::NEVER_ANNOUNCED`].
#[test]
fn an_empty_controller_is_announced_once() {
    let f = fake(64 * 1024);
    let (text, rev) =
        f.x.usb_announcement("00:14.0", Xhci::NEVER_ANNOUNCED)
            .expect("the first look says something");
    assert_eq!(text, "00:14.0\n");
    assert!(f.x.usb_announcement("00:14.0", rev).is_none());
}

#[test]
fn a_slot_handed_out_again_is_one_device_and_not_two() {
    let mut f = fake(64 * 1024);
    f.x.note(seen(3, "2"));
    // The device went and another came on the same slot: the record is
    // replaced, not doubled. (`forget` drops it, but a reattach that
    // never reached `forget` must not leave two devices at one address.)
    f.x.note(crate::usbsys::Seen {
        path: String::from("5"),
        ..seen(3, "2")
    });
    let (text, _) = f.x.usb_announcement("00:14.0", 0).unwrap();
    assert_eq!(text.lines().count(), 2);
    assert!(text.lines().nth(1).unwrap().starts_with("4\t5\t"));
}

#[test]
fn an_endpoint_brought_back_whichever_state_it_was_in_passes() {
    // Running: it stops, and the reset finds it is not halted.
    let mut f = fake(64 * 1024);
    f.answer_restart(CC_SUCCESS, CC_CONTEXT_STATE, CC_SUCCESS);
    assert_eq!(f.x.restart_endpoint(2, 3, 0x1000), Ok(()));
    // Halted: the stop finds it is not running, and it is reset.
    let mut f = fake(64 * 1024);
    f.answer_restart(CC_CONTEXT_STATE, CC_SUCCESS, CC_SUCCESS);
    assert_eq!(f.x.restart_endpoint(2, 3, 0x1000), Ok(()));
    // Stopped already, which is where this takes it: both refused.
    let mut f = fake(64 * 1024);
    f.answer_restart(CC_CONTEXT_STATE, CC_CONTEXT_STATE, CC_SUCCESS);
    assert_eq!(f.x.restart_endpoint(2, 3, 0x1000), Ok(()));
}
