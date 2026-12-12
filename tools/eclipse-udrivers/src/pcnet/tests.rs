use super::*;

/// Plain memory standing in for the card: a register window and DMA memory.
struct Bench {
    regs: Vec<u16>,
    dma: Vec<u64>,
}

impl Bench {
    fn new() -> Bench {
        Bench {
            regs: vec![0; REGS_SPAN / 2],
            dma: vec![0; DMA_SIZE / 8],
        }
    }

    fn sides(&mut self) -> (Giver, Taker) {
        let regs = unsafe { Regs::new(self.regs.as_mut_ptr().cast()) };
        let mem = Mem {
            ptr: self.dma.as_mut_ptr().cast(),
            daddr: 0x10_0000,
        };
        sides(regs, mem)
    }

    fn desc(&mut self, at: usize) -> *mut u8 {
        unsafe { self.dma.as_mut_ptr().cast::<u8>().add(at) }
    }

    /// Play the card: receive descriptor `i` got a frame of `mcnt` bytes,
    /// the FCS counted.
    fn receive(&mut self, i: usize, status: u16, mcnt: u32) {
        let d = self.desc(RX_RING_AT + i * DESC);
        unsafe {
            put_u32(d, RXD_MCNT, mcnt);
            put_u16(d, D_STATUS, status);
        }
    }

    fn sent(&mut self, i: usize) {
        let d = self.desc(TX_RING_AT + i * DESC);
        unsafe { put_u16(d, D_STATUS, get_u16(d, D_STATUS) & !D_OWN) };
    }

    fn status(&mut self, at: usize) -> u16 {
        let d = self.desc(at);
        unsafe { get_u16(d, D_STATUS) }
    }
}

fn rx(slot: u32) -> Msg {
    Msg {
        op: OP_RX,
        slot,
        len: 0,
        off: 0,
    }
}

fn tx(slot: u32, len: u32) -> Msg {
    Msg {
        op: OP_TX,
        slot,
        len,
        off: TX_HEADROOM as u32,
    }
}

#[test]
fn byte_counts_are_negated_with_the_top_bits_set() {
    assert_eq!(neg_len(BUF_SIZE), 0xf800);
    assert_eq!(neg_len(60), 0xffc4);
    assert_eq!(neg_len(1514), 0xfa16);
}

#[test]
fn a_frame_is_passed_on_whole_and_without_its_fcs() {
    assert_eq!(rx_len(D_STP | D_ENP, 64), Some(60));
    assert_eq!(rx_len(D_STP | D_ENP, 1518), Some(1514));
    assert_eq!(rx_len(D_STP | D_ENP | D_ERR, 100), None);
    assert_eq!(rx_len(D_STP, 100), None);
    assert_eq!(rx_len(D_STP | D_ENP, 63), None);
}

#[test]
fn the_init_block_says_the_rings_and_takes_every_group() {
    let b = init_block([1, 2, 3, 4, 5, 6], 0x1234_5000, 0x1234_5800);
    assert_eq!(u16::from_le_bytes([b[2], b[3]]), 0x6070);
    assert_eq!(&b[4..10], &[1, 2, 3, 4, 5, 6]);
    assert!(b[12..20].iter().all(|&x| x == 0xff));
    assert_eq!(
        u32::from_le_bytes(b[20..24].try_into().unwrap()),
        0x1234_5000
    );
    assert_eq!(
        u32::from_le_bytes(b[24..28].try_into().unwrap()),
        0x1234_5800
    );
}

#[test]
fn only_pcnets_are_taken() {
    assert!(takes(0x1022_2000));
    assert!(takes(0x1022_2001));
    assert!(!takes(0x8086_100e));
    assert!(!takes(0x1022_2002));
}

#[test]
fn given_slots_are_the_cards_and_come_back_with_their_frames() {
    let mut bench = Bench::new();
    let (mut giver, mut taker) = bench.sides();
    giver.give(&[rx(5), rx(6)]).unwrap();
    assert_eq!(bench.status(RX_RING_AT), D_OWN);
    assert_eq!(bench.status(RX_RING_AT + DESC), D_OWN);
    // Nothing back while the card owns them, nor past what was given.
    let mut out = [Msg::default(); RX_BUFS + TX_BUFS];
    assert_eq!(taker.collect(&mut out), 0);
    bench.receive(0, D_STP | D_ENP, 104);
    assert_eq!(taker.collect(&mut out), 1);
    assert_eq!((out[0].op, out[0].slot, out[0].len), (OP_RX, 5, 100));
    assert_eq!(taker.collect(&mut out), 0);
    bench.receive(1, D_STP | D_ERR, 104);
    assert_eq!(taker.collect(&mut out), 1);
    assert_eq!((out[0].slot, out[0].len), (6, 0));
}

#[test]
fn a_frame_sent_gives_its_slot_back() {
    let mut bench = Bench::new();
    let (mut giver, mut taker) = bench.sides();
    assert!(!taker.arm());
    giver.give(&[tx(3, 60)]).unwrap();
    assert_eq!(bench.status(TX_RING_AT), D_OWN | D_STP | D_ENP);
    assert!(taker.arm());
    assert_eq!(bench.regs[RDP / 2] & CSR3_TINTM, 0, "unmasked");
    let mut out = [Msg::default(); RX_BUFS + TX_BUFS];
    assert_eq!(taker.collect(&mut out), 0);
    bench.sent(0);
    assert_eq!(taker.collect(&mut out), 1);
    assert_eq!((out[0].op, out[0].slot), (OP_TX, 3));
    assert!(!taker.arm());
    assert_eq!(bench.regs[RDP / 2] & CSR3_TINTM, CSR3_TINTM, "masked");
}

#[test]
fn many_frames_on_a_card_whose_thread_sleeps_unmask_the_end_of_a_send() {
    let mut bench = Bench::new();
    let (mut giver, mut taker) = bench.sides();
    assert!(!taker.arm());
    // One RAP and one RDP in the window of plain memory: what was
    // written last is what they hold.
    let frames: Vec<Msg> = (0..TX_ARM as u32 - 1).map(|s| tx(s, 60)).collect();
    giver.give(&frames).unwrap();
    assert_eq!(bench.regs[RAP / 2], CSR0, "the demand, and nothing after");
    giver.give(&[tx(TX_ARM as u32 - 1, 60)]).unwrap();
    assert_eq!(bench.regs[RAP / 2], CSR3, "CSR3 written after the demand");
    assert_eq!(bench.regs[RDP / 2] & CSR3_TINTM, 0, "unmasked");
    // Unmasked once: the next frame only demands.
    giver.give(&[tx(TX_ARM as u32, 60)]).unwrap();
    assert_eq!(bench.regs[RAP / 2], CSR0);
    bench.sent(TX_ARM);
    for i in 0..TX_ARM {
        bench.sent(i);
    }
    let mut out = [Msg::default(); RX_BUFS + TX_BUFS];
    assert_eq!(taker.collect(&mut out), TX_ARM + 1);
    assert!(!taker.arm());
    assert_eq!(bench.regs[RAP / 2], CSR3);
    assert_eq!(bench.regs[RDP / 2] & CSR3_TINTM, CSR3_TINTM, "masked again");
}

#[test]
fn nonsense_is_refused_with_what_came_before_given() {
    let mut bench = Bench::new();
    let (mut giver, _) = bench.sides();
    let bad = tx(TX_BUFS as u32, 60);
    assert_eq!(giver.give(&[rx(0), bad, rx(1)]), Err(bad));
    assert_eq!(bench.status(RX_RING_AT), D_OWN);
    assert_eq!(bench.status(RX_RING_AT + DESC), 0);
    assert_eq!(giver.give(&[tx(0, FRAME_MAX as u32 + 1)]).is_err(), true);
}
