use super::*;

/// Plain memory standing in for the GMAC's register window and its DMA
/// memory (no caches to write back: `caches` is `None`).
struct Bench {
    regs: Vec<u32>,
    dma: Vec<u64>,
}

const DADDR: u64 = 0x4800_0000;

impl Bench {
    fn new() -> Bench {
        Bench {
            regs: vec![0; WINDOW / 4],
            dma: vec![0; DMA_SIZE / 8],
        }
    }

    fn reg(&self, off: usize) -> u32 {
        self.regs[off / 4]
    }

    fn mem(&mut self) -> Mem {
        Mem {
            ptr: self.dma.as_mut_ptr().cast(),
            daddr: DADDR,
            caches: None,
        }
    }

    fn sides(&mut self) -> (Giver, Taker) {
        let mem = self.mem();
        // SAFETY: WINDOW bytes of the bench's, which outlives the sides in
        // every test.
        let regs = unsafe { Regs::new(self.regs.as_mut_ptr().cast()) };
        sides(regs, mem, 0)
    }

    fn word(&self, at: usize) -> u32 {
        let bytes: &[u8] =
            unsafe { core::slice::from_raw_parts(self.dma.as_ptr().cast(), DMA_SIZE) };
        u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
    }

    fn put(&mut self, at: usize, v: u32) {
        let bytes: &mut [u8] =
            unsafe { core::slice::from_raw_parts_mut(self.dma.as_mut_ptr().cast(), DMA_SIZE) };
        bytes[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }

    /// Play the GMAC: a whole frame of `len` bytes (its FCS counted) in
    /// the receive descriptor of place `i`, with `errors`.
    fn receive(&mut self, i: u32, len: usize, errors: u32) {
        let d = Mem::rx_desc(i);
        self.put(
            d + D_STATUS,
            (len as u32) << RX_LEN_SHIFT | RX_FIRST | RX_LAST | errors,
        );
    }

    /// Play the GMAC: the frame of transmit place `i` sent.
    fn sent(&mut self, i: u32, errors: u32) {
        let d = Mem::tx_desc(i);
        self.put(d + D_STATUS, errors);
    }
}

fn refill(slot: u32) -> Msg {
    Msg {
        op: OP_RX,
        slot,
        len: 0,
        off: 0,
    }
}

fn send(slot: u32, len: u32) -> Msg {
    Msg {
        op: OP_TX,
        slot,
        len,
        off: TX_HEADROOM as u32,
    }
}

#[test]
fn the_registers_sit_where_the_kernel_driver_has_them() {
    // `drivers/src/net/realtek/rtl8211f.rs`, and the kernel's reset of a
    // dead driver's GMAC (`zcore_drivers::user`).
    assert_eq!(
        (INT_EN, TX_CTL0, TX_CTL1, RX_CTL0, RX_CTL1),
        (0x0C, 0x10, 0x14, 0x24, 0x28)
    );
    assert_eq!((TX_DESC_LIST, RX_DESC_LIST, RX_FRM_FLT), (0x20, 0x34, 0x38));
    assert_eq!(
        (MDIO_ADDR, MDIO_DATA, ADDR_HI, ADDR_LO),
        (0x48, 0x4C, 0x50, 0x54)
    );
    const _: () = assert!(RGMII_STA < WINDOW);
}

#[test]
fn every_descriptor_is_a_cache_line_from_the_next_and_chained_to_it() {
    const _: () = assert!(DESC >= 64);
    assert_eq!(TX_RING_AT % PAGE, 0);
    assert_eq!(WIN_AT % PAGE, 0);
    let mut b = Bench::new();
    let (_giver, _taker) = b.sides();
    for i in 0..RX_RING as u32 {
        let next = Mem::rx_desc(i + 1);
        assert_eq!(
            b.word(Mem::rx_desc(i) + D_NEXT) as u64,
            DADDR + next as u64,
            "{i}"
        );
    }
    let last = Mem::tx_desc(TX_RING as u32 - 1);
    assert_eq!(b.word(last + D_NEXT) as u64, DADDR + TX_RING_AT as u64);
}

#[test]
fn every_receive_slot_is_in_the_ring_and_the_gmacs() {
    let mut b = Bench::new();
    let (_giver, _taker) = b.sides();
    for k in 0..RX_RING as u32 {
        let d = Mem::rx_desc(k);
        assert_eq!(
            b.word(d + D_BUF) as u64,
            DADDR + (WIN_AT + k as usize * BUF_SIZE) as u64
        );
        assert_eq!(b.word(d + D_CTRL), CTRL_CHAIN | RX_BUF_LEN);
        assert_eq!(b.word(d + D_STATUS), OWN);
    }
    // The transmit ring: nothing to send, the driver's.
    assert_eq!(b.word(Mem::tx_desc(0) + D_STATUS), 0);
}

#[test]
fn a_frame_comes_without_its_fcs_and_a_bad_one_empty() {
    let mut b = Bench::new();
    let (_giver, mut taker) = b.sides();
    let mut out = [Msg::default(); RX_BUFS + TX_BUFS];
    assert_eq!(taker.collect(&mut out), 0);
    b.receive(0, 60 + FCS, 0);
    b.receive(1, 1514 + FCS, 0);
    b.receive(2, 100 + FCS, 1 << 15);
    b.receive(3, 2, 0);
    assert_eq!(taker.collect(&mut out), 4);
    let rx = |slot, len| Msg {
        op: OP_RX,
        slot,
        len,
        off: 0,
    };
    assert_eq!(out[..4], [rx(0, 60), rx(1, 1514), rx(2, 0), rx(3, 0)]);
    assert_eq!(taker.collect(&mut out), 0);
    assert_eq!(
        rx_len(1514 << RX_LEN_SHIFT | RX_FIRST),
        None,
        "not the last"
    );
}

#[test]
fn a_slot_given_back_goes_in_the_oldest_frames_descriptor() {
    let mut b = Bench::new();
    let (mut giver, mut taker) = b.sides();
    let mut out = [Msg::default(); RX_BUFS + TX_BUFS];
    b.receive(0, 64, 0);
    b.receive(1, 64, 0);
    assert_eq!(taker.collect(&mut out), 2);
    giver.give(&[refill(1)]).unwrap();
    let d = Mem::rx_desc(0);
    assert_eq!(b.word(d + D_BUF) as u64, DADDR + (WIN_AT + BUF_SIZE) as u64);
    assert_eq!(b.word(d + D_STATUS), OWN);
    assert_ne!(b.reg(RX_CTL1) & CTL1_DMA_START, 0, "the GMAC told to look");
    // Not read as a new frame: the GMAC owns it again.
    assert_eq!(taker.collect(&mut out), 0);
}

#[test]
fn a_frame_to_send_is_pointed_at_past_the_headroom_and_comes_back_when_sent() {
    let mut b = Bench::new();
    let (mut giver, mut taker) = b.sides();
    giver.give(&[send(3, 60), send(5, 1514)]).unwrap();
    assert_ne!(b.reg(TX_CTL1) & CTL1_DMA_START, 0);
    let d = Mem::tx_desc(0);
    let daddr = DADDR + (WIN_AT + (RX_BUFS + 3) * BUF_SIZE + TX_HEADROOM) as u64;
    assert_eq!(b.word(d + D_BUF) as u64, daddr);
    assert_eq!(b.word(d + D_CTRL), tx_ctrl(60));
    assert_eq!(tx_ctrl(60) & BUF_LEN_MASK, 60);
    assert_eq!(b.word(d + D_STATUS), OWN);
    let mut out = [Msg::default(); RX_BUFS + TX_BUFS];
    assert_eq!(taker.collect(&mut out), 0);
    b.sent(0, 0);
    assert_eq!(taker.collect(&mut out), 1);
    assert_eq!(
        out[0],
        Msg {
            op: OP_TX,
            slot: 3,
            len: 0,
            off: 0
        }
    );
    b.sent(1, 1 << 1);
    assert_eq!(taker.collect(&mut out), 1);
    assert_eq!(out[0].slot, 5);
    assert_eq!(taker.tx_errors, 1);
}

#[test]
fn a_message_that_means_nothing_ends_the_turn_with_what_came_before_given() {
    let mut b = Bench::new();
    let (mut giver, _taker) = b.sides();
    let bad = Msg {
        op: 9,
        slot: 0,
        len: 0,
        off: 0,
    };
    assert_eq!(giver.give(&[send(1, 60), bad, send(2, 60)]), Err(bad));
    assert_eq!(b.word(Mem::tx_desc(0) + D_STATUS), OWN);
    assert_eq!(b.word(Mem::tx_desc(1) + D_STATUS), 0);
    assert!(giver.give(&[send(1, 0)]).is_err());
}

#[test]
fn the_link_sets_the_speed_and_duplex_bits_only() {
    let other = 1 << 5;
    let gig = Link {
        mbps: 1000,
        full_duplex: true,
    };
    assert_eq!(link_mode(other | CTL0_SPEED_MASK, gig), other | CTL0_DM);
    let fast = Link {
        mbps: 100,
        full_duplex: false,
    };
    assert_eq!(link_mode(CTL0_DM, fast), CTL0_SPEED_100);
    let slow = Link {
        mbps: 10,
        full_duplex: true,
    };
    assert_eq!(link_mode(0, slow), CTL0_SPEED_10 | CTL0_DM);
}

#[test]
fn an_mdio_frame_names_the_phy_the_register_and_the_way() {
    // As the kernel's `mdio_read` and `mdio_write` build it.
    assert_eq!(Regs::mdio_word(1, 2, false), 3 << 20 | 1 << 12 | 2 << 4 | 1);
    assert_eq!(Regs::mdio_word(0, 1, true), 3 << 20 | 1 << 4 | 0b11);
}

#[test]
fn the_address_is_the_kernels_unless_it_cannot_be_one() {
    let f = Facts::from_words([0x1_3ac5_31d5_de88, 0]);
    assert_eq!(f.mac, Some(MAC_FALLBACK));
    assert_eq!(Facts::from_words([0, 0]).mac, None);
    assert!(mac_is_usable(&MAC_FALLBACK));
    let mut b = Bench::new();
    let regs = unsafe { Regs::new(b.regs.as_mut_ptr().cast()) };
    regs.write_mac(&[1, 2, 3, 4, 5, 6]);
    assert_eq!(b.reg(ADDR_HI), 0x0605);
    assert_eq!(b.reg(ADDR_LO), 0x0403_0201);
}

#[test]
fn every_interrupt_raised_is_cleared_and_only_the_wanted_ones_answered() {
    let mut b = Bench::new();
    b.regs[INT_STA / 4] = RX_INT | RX_UA_INT | 1 << 16;
    let regs = unsafe { Regs::new(b.regs.as_mut_ptr().cast()) };
    assert_eq!(regs.causes(), RX_INT);
    // Written back: the bench keeps it, the GMAC clears what was written.
    assert_eq!(b.reg(INT_STA), RX_INT | RX_UA_INT);
}
