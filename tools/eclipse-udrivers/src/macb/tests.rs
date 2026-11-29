use super::*;

const DADDR: u64 = 0x2_0000_0000;

/// Plain memory standing in for the GEM: a register window and the rings'
/// page (the slots are never read here).
struct Bench {
    regs: Vec<u32>,
    rings: Vec<u32>,
}

impl Bench {
    fn new() -> Bench {
        Bench {
            regs: vec![0; WINDOW / 4],
            rings: vec![0; PAGE / 4],
        }
    }

    fn sides(&mut self, addr64: bool) -> (Giver, Taker) {
        // SAFETY: the bench's, which outlives the sides in every test.
        let regs = unsafe { Regs::new(self.regs.as_mut_ptr().cast()) };
        let mem = Mem {
            ptr: self.rings.as_mut_ptr().cast(),
            daddr: DADDR,
        };
        sides(regs, mem, addr64, 1)
    }

    fn word(&self, at: usize) -> u32 {
        self.rings[at / 4]
    }

    fn set(&mut self, at: usize, v: u32) {
        self.rings[at / 4] = v;
    }

    /// Play the GEM: a frame of `len` bytes in receive place `i`.
    fn receive(&mut self, i: u32, len: u32) {
        let d = Mem::rx_desc(i);
        self.set(d + D_CTRL, len | RX_SOF | RX_EOF);
        let a = self.word(d + D_ADDR);
        self.set(d + D_ADDR, a | RX_USED);
    }

    fn sent(&mut self, i: u32) {
        let d = Mem::tx_desc(i);
        let c = self.word(d + D_CTRL);
        self.set(d + D_CTRL, c | TX_USED);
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
    // `drivers/src/net/macb.rs`, and the kernel's reset of a dead driver's
    // GEM (`zcore_drivers::user`).
    assert_eq!(
        (NCR, IDR, ISR, MAN, RBQP, TBQP),
        (0x000, 0x02C, 0x024, 0x034, 0x018, 0x01C)
    );
    assert_eq!((RBQPH, TBQPH, GEM_SA1B), (0x4D4, 0x4C8, 0x088));
    assert_eq!(NCR_RE | NCR_TE, 0b1100);
}

#[test]
fn the_facts_read_back_what_the_kernel_packed() {
    let f = Facts::from_words([0x1_2ccf_6701_0203, 125_000_000]);
    assert_eq!(f.mac, Some([0x2c, 0xcf, 0x67, 0x01, 0x02, 0x03]));
    assert_eq!(f.pclk_hz, 125_000_000);
    let none = Facts::from_words([0, 0]);
    assert_eq!(
        none,
        Facts {
            mac: None,
            pclk_hz: 200_000_000
        }
    );
}

#[test]
fn the_mdio_clock_is_divided_as_linux_divides_it() {
    assert_eq!(mdc_clk_div(20_000_000), 0);
    assert_eq!(mdc_clk_div(20_000_001), 1 << NCFGR_CLK_SHIFT);
    assert_eq!(mdc_clk_div(200_000_000), 5 << NCFGR_CLK_SHIFT);
    assert_eq!(mdc_clk_div(400_000_000), 7 << NCFGR_CLK_SHIFT);
    assert_eq!(dbw_field(2 << DCFG1_DBWDEF_SHIFT), 1 << NCFGR_DBW_SHIFT);
    // A clause 22 read of register 2 of PHY 1.
    assert_eq!(Regs::man_word(2, 1, 2, 0), 0x608A_0000);
}

#[test]
fn every_receive_slot_is_in_the_ring_the_last_wrapping() {
    let mut b = Bench::new();
    let (_giver, _taker) = b.sides(true);
    for i in 0..RX_RING as u32 {
        let d = Mem::rx_desc(i);
        let daddr = DADDR + (WIN_AT + i as usize * BUF_SIZE) as u64;
        let wrap = if i as usize == RX_RING - 1 {
            RX_WRAP
        } else {
            0
        };
        assert_eq!(b.word(d + D_ADDR), daddr as u32 | wrap, "{i}");
        assert_eq!(b.word(d + D_ADDRH), (daddr >> 32) as u32);
    }
    // Every transmit descriptor is a stop.
    for i in 0..TX_RING as u32 {
        assert_ne!(b.word(Mem::tx_desc(i) + D_CTRL) & TX_USED, 0);
    }
    assert_ne!(
        b.word(Mem::tx_desc(TX_RING as u32 - 1) + D_CTRL) & TX_WRAP,
        0
    );
}

#[test]
fn a_frame_taken_is_not_read_again_before_its_descriptor_is_given_back() {
    let mut b = Bench::new();
    let (mut giver, mut taker) = b.sides(false);
    let mut out = [Msg::default(); RX_BUFS + TX_BUFS];
    for i in 0..RX_RING as u32 {
        b.receive(i, 60);
    }
    assert_eq!(taker.collect(&mut out), RX_RING);
    assert_eq!(
        out[0],
        Msg {
            op: OP_RX,
            slot: 0,
            len: 60,
            off: 2
        }
    );
    // The whole ring taken, nothing given back: the descriptors still say
    // `RX_USED`, and they are not frames.
    assert_eq!(taker.collect(&mut out), 0);
    // Slot 9 back, in place 0 (the oldest taken), the GEM's again.
    giver.give(&[refill(9)]).unwrap();
    let a = b.word(Mem::rx_desc(0) + D_ADDR);
    assert_eq!(a & RX_USED, 0);
    assert_eq!(
        a as u64,
        DADDR + (WIN_AT + 9 * BUF_SIZE) as u64 & 0xffff_ffff
    );
    assert_eq!(taker.collect(&mut out), 0);
    b.receive(RX_RING as u32, 1514);
    assert_eq!(taker.collect(&mut out), 1);
    assert_eq!(
        out[0],
        Msg {
            op: OP_RX,
            slot: 9,
            len: 1514,
            off: 2
        }
    );
}

#[test]
fn a_frame_in_pieces_or_too_long_comes_empty() {
    assert_eq!(rx_len(60 | RX_SOF | RX_EOF), Some(60));
    assert_eq!(rx_len(60 | RX_SOF), None);
    assert_eq!(rx_len(1515 | RX_SOF | RX_EOF), None);
    assert_eq!(rx_len(RX_SOF | RX_EOF), None);
}

#[test]
fn a_frame_to_send_has_a_stop_after_it_and_comes_back_when_sent() {
    let mut b = Bench::new();
    let (mut giver, mut taker) = b.sides(true);
    giver.give(&[send(4, 60), send(7, 1514)]).unwrap();
    let d = Mem::tx_desc(0);
    let daddr = DADDR + (WIN_AT + (RX_BUFS + 4) * BUF_SIZE + TX_HEADROOM) as u64;
    assert_eq!(b.word(d + D_ADDR), daddr as u32);
    assert_eq!(b.word(d + D_ADDRH), (daddr >> 32) as u32);
    assert_eq!(b.word(d + D_CTRL), 60 | TX_LAST);
    assert_eq!(b.word(Mem::tx_desc(1) + D_CTRL), 1514 | TX_LAST);
    assert_ne!(b.word(Mem::tx_desc(2) + D_CTRL) & TX_USED, 0, "the stop");
    assert_ne!(b.regs[NCR / 4] & NCR_TSTART, 0);
    let mut out = [Msg::default(); RX_BUFS + TX_BUFS];
    assert_eq!(taker.collect(&mut out), 0);
    b.sent(0);
    assert_eq!(taker.collect(&mut out), 1);
    assert_eq!(
        out[0],
        Msg {
            op: OP_TX,
            slot: 4,
            len: 0,
            off: 0
        }
    );
    b.sent(1);
    assert_eq!(taker.collect(&mut out), 1);
    assert_eq!(out[0].slot, 7);
    // The stop is no frame.
    assert_eq!(taker.collect(&mut out), 0);
}

#[test]
fn the_last_place_of_the_transmit_ring_wraps() {
    assert_eq!(tx_ctrl(TX_RING as u32 - 1, 60), 60 | TX_LAST | TX_WRAP);
    assert_eq!(tx_ctrl(TX_RING as u32, 60), 60 | TX_LAST);
}

#[test]
fn a_message_that_means_nothing_ends_the_turn() {
    let mut b = Bench::new();
    let (mut giver, _taker) = b.sides(false);
    let bad = Msg {
        op: 9,
        slot: 0,
        len: 0,
        off: 0,
    };
    assert_eq!(giver.give(&[send(1, 60), bad]), Err(bad));
    assert_eq!(b.word(Mem::tx_desc(0) + D_CTRL), 60 | TX_LAST);
    assert!(giver.give(&[send(1, 0)]).is_err());
}
