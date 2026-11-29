use super::*;

/// Plain memory standing in for the MAC's register window.
struct Bench {
    regs: Vec<u32>,
}

const DADDR: u64 = 0x3000_0000;

impl Bench {
    fn new() -> Bench {
        Bench {
            regs: vec![0; WINDOW / 4],
        }
    }

    fn at(&self, off: usize) -> u32 {
        self.regs[off / 4]
    }

    fn set(&mut self, off: usize, v: u32) {
        self.regs[off / 4] = v;
    }

    fn sides(&mut self, rx_cons: u32, tx_prod: u32) -> (Giver, Taker) {
        // SAFETY: WINDOW bytes of the bench's, which outlives the sides in
        // every test.
        let regs = unsafe { Regs::new(self.regs.as_mut_ptr().cast()) };
        sides(regs, DADDR, rx_cons, tx_prod, 1, true)
    }

    fn rx_desc(&self, i: u32) -> usize {
        desc(RX_DESCS, i, RX_RING)
    }

    /// Play the MAC: a frame of `len` bytes (the two before it counted) in
    /// the descriptor of index `i`, and the producer index past it.
    fn receive(&mut self, i: u32, len: usize, flags: u32) {
        let d = self.rx_desc(i);
        self.set(
            d + DESC_LENGTH_STATUS,
            (len as u32) << BUFLENGTH_SHIFT | flags | D_SOP | D_EOP,
        );
        let dropped = self.at(RDMA_PROD_INDEX) & !INDEX_MASK;
        self.set(RDMA_PROD_INDEX, dropped | (i.wrapping_add(1) & INDEX_MASK));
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
    // `drivers/src/net/genet/rings.rs` and `genet.rs`, and the kernel's
    // reset of a dead driver's GENET (`zcore_drivers::user`).
    assert_eq!(RDMA_DMA + DMA_CTRL, 0x2000 + 256 * 12 + 0x40 * 17 + 0x04);
    assert_eq!(TDMA_DMA + DMA_CTRL, 0x4000 + 256 * 12 + 0x40 * 17 + 0x04);
    assert_eq!(RDMA_PROD_INDEX, 0x2000 + 256 * 12 + 16 * 0x40 + 0x08);
    assert_eq!(TDMA_PROD_INDEX, 0x4000 + 256 * 12 + 16 * 0x40 + 0x0C);
    assert_eq!(UMAC_CMD, 0x0808);
    assert_eq!(UMAC_MDIO_CMD, 0x0800 + 0x614);
    assert_eq!(UMAC_MIB_CTRL, 0x0800 + 0x580);
    assert_eq!(UMAC_TX_FLUSH, 0x0800 + 0x334);
}

#[test]
fn the_facts_read_back_what_the_kernel_packed() {
    let f = Facts::from_words([0x1_dca6_3201_0203, 0x101]);
    assert_eq!(f.mac, Some([0xdc, 0xa6, 0x32, 0x01, 0x02, 0x03]));
    assert_eq!(f.phy, Some(1));
    assert!(f.id_mode_dis);
    let none = Facts::from_words([0, 0xff]);
    assert_eq!(none.mac, None);
    assert_eq!(none.phy, None);
    assert!(!none.id_mode_dis);
}

#[test]
fn the_address_is_the_trees_then_the_firmwares_then_a_made_up_one() {
    let tree = [0xdc, 0xa6, 0x32, 0x01, 0x02, 0x03];
    let board = [0xdc, 0xa6, 0x32, 0x0a, 0x0b, 0x0c];
    assert_eq!(pick_mac(Some(tree), board), tree);
    assert_eq!(pick_mac(None, board), board);
    assert_eq!(pick_mac(Some([0xff; 6]), board), board);
    assert_eq!(pick_mac(Some([0x01, 0, 0, 0, 0, 1]), [0; 6]), MAC_FALLBACK);
    assert!(mac_is_usable(&MAC_FALLBACK));
}

#[test]
fn the_silicons_generation_numbers_are_not_the_drivers() {
    assert_eq!(hw_version(6 << 24), 5);
    assert_eq!(hw_version(5 << 24), 4);
    assert_eq!(hw_version(0), 1);
}

#[test]
fn every_receive_slot_is_in_the_ring_and_the_consumer_index_stays() {
    let mut b = Bench::new();
    b.set(RDMA_PROD_INDEX, 0x0003_0005);
    let (_giver, _taker) = b.sides(5, 0);
    for k in 0..RX_RING as u32 {
        let d = b.rx_desc(5 + k);
        let daddr = DADDR + k as u64 * BUF_SIZE as u64;
        assert_eq!(b.at(d + DESC_ADDRESS_LO), daddr as u32, "slot {k}");
        assert_eq!(b.at(d + DESC_ADDRESS_HI), 0);
        assert_ne!(b.at(d + DESC_LENGTH_STATUS) & D_OWN, 0);
    }
    assert_eq!(b.at(RDMA_CONS_INDEX), 0, "the bench's: nothing wrote it");
}

#[test]
fn a_frame_comes_with_its_slot_and_two_bytes_in_and_a_bad_one_empty() {
    let mut b = Bench::new();
    let (_giver, mut taker) = b.sides(0, 0);
    let mut out = [Msg::default(); RX_BUFS + TX_BUFS];
    assert_eq!(taker.collect(&mut out), 0);
    b.receive(0, 60 + RX_OFFSET, 0);
    b.receive(1, 1514 + RX_OFFSET, 0x40);
    b.receive(2, 100 + RX_OFFSET, 0x02);
    b.receive(3, 1, 0);
    assert_eq!(taker.collect(&mut out), 4);
    assert_eq!(
        out[0],
        Msg {
            op: OP_RX,
            slot: 0,
            len: 60,
            off: 2
        }
    );
    // Broadcast is a frame, not an error.
    assert_eq!(
        out[1],
        Msg {
            op: OP_RX,
            slot: 1,
            len: 1514,
            off: 2
        }
    );
    // A bad CRC, and a length that cannot be: empty, slot and all.
    assert_eq!(
        out[2],
        Msg {
            op: OP_RX,
            slot: 2,
            len: 0,
            off: 0
        }
    );
    assert_eq!(
        out[3],
        Msg {
            op: OP_RX,
            slot: 3,
            len: 0,
            off: 0
        }
    );
    assert_eq!(taker.collect(&mut out), 0);
}

#[test]
fn the_dropped_count_in_the_producers_high_half_is_not_frames() {
    let mut b = Bench::new();
    let (_giver, mut taker) = b.sides(0, 0);
    b.set(RDMA_PROD_INDEX, 0x0007_0000);
    let mut out = [Msg::default(); RX_BUFS + TX_BUFS];
    assert_eq!(taker.collect(&mut out), 0);
    assert_eq!(taker.regs().rx_dropped(), 7);
}

#[test]
fn a_slot_given_back_goes_in_the_oldest_frames_descriptor_and_moves_the_consumer() {
    let mut b = Bench::new();
    let (mut giver, mut taker) = b.sides(0xfffe, 0);
    let mut out = [Msg::default(); RX_BUFS + TX_BUFS];
    b.receive(0xfffe, 64, 0);
    b.receive(0xffff, 64, 0);
    b.receive(0, 64, 0);
    assert_eq!(taker.collect(&mut out), 3);
    // Given back out of order: each goes where the consumer index is.
    giver
        .give(&[refill(out[2].slot), refill(out[0].slot)])
        .unwrap();
    assert_eq!(b.at(RDMA_CONS_INDEX), 0, "0xfffe + 2, wrapped");
    let d = b.rx_desc(0xfffe);
    assert_eq!(
        b.at(d + DESC_ADDRESS_LO) as u64,
        DADDR + out[2].slot as u64 * BUF_SIZE as u64
    );
    // The next frame is in the slot armed at bring-up for its index.
    b.receive(1, 64, 0);
    assert_eq!(taker.collect(&mut out), 1);
    assert_eq!(out[0].slot, 3);
}

#[test]
fn a_frame_to_send_is_pointed_at_past_the_headroom_and_comes_back_when_sent() {
    let mut b = Bench::new();
    // The MAC's consumer index is where the producer was put.
    b.set(TDMA_CONS_INDEX, 0x0010);
    let (mut giver, mut taker) = b.sides(0, 0x0010);
    giver.give(&[send(3, 60), send(5, 1514)]).unwrap();
    assert_eq!(b.at(TDMA_PROD_INDEX), 0x12);
    let d = desc(TX_DESCS, 0x10, TX_RING);
    let daddr = DADDR + ((RX_BUFS + 3) * BUF_SIZE + TX_HEADROOM) as u64;
    assert_eq!(b.at(d + DESC_ADDRESS_LO), daddr as u32);
    assert_eq!(b.at(d + DESC_LENGTH_STATUS), tx_status(60));
    assert_eq!(tx_status(60) >> BUFLENGTH_SHIFT & BUFLENGTH_MASK, 60);
    let mut out = [Msg::default(); RX_BUFS + TX_BUFS];
    assert_eq!(taker.collect(&mut out), 0);
    b.set(TDMA_CONS_INDEX, 0x11);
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
    b.set(TDMA_CONS_INDEX, 0x12);
    assert_eq!(taker.collect(&mut out), 1);
    assert_eq!(out[0].slot, 5);
}

#[test]
fn a_message_that_means_nothing_ends_the_turn_with_what_came_before_given() {
    let mut b = Bench::new();
    let (mut giver, _taker) = b.sides(0, 0);
    let bad = Msg {
        op: 9,
        slot: 0,
        len: 0,
        off: 0,
    };
    assert_eq!(giver.give(&[send(1, 60), bad, send(2, 60)]), Err(bad));
    assert_eq!(b.at(TDMA_PROD_INDEX), 1);
    // An empty frame is not one to send.
    assert!(giver.give(&[send(1, 0)]).is_err());
}

#[test]
fn the_link_is_the_fastest_mode_both_ends_offer() {
    assert_eq!(
        negotiated(
            ADVERTISE_1000FULL,
            LPA_1000FULL,
            ADVERTISE_100FULL,
            LPA_100FULL
        ),
        Link {
            mbps: 1000,
            full_duplex: true
        }
    );
    assert_eq!(
        negotiated(ADVERTISE_1000FULL, 0, ADVERTISE_100FULL, LPA_100FULL),
        Link {
            mbps: 100,
            full_duplex: true
        }
    );
    assert_eq!(
        negotiated(0, 0, 0, 0),
        Link {
            mbps: 10,
            full_duplex: false
        }
    );
    // BMSR read twice: the first is the latched value.
    let mut reads = vec![
        0u16,
        BMSR_LSTATUS | BMSR_ANEGCOMPLETE,
        0,
        0,
        ADVERTISE_100HALF,
        LPA_100HALF,
    ]
    .into_iter();
    let link = read_link_with::<()>(|_| Ok(reads.next().unwrap())).unwrap();
    assert_eq!(
        link,
        Some(Link {
            mbps: 100,
            full_duplex: false
        })
    );
    let mut down = [BMSR_LSTATUS, 0].into_iter();
    assert_eq!(
        read_link_with::<()>(|_| Ok(down.next().unwrap())).unwrap(),
        None
    );
    assert_eq!(umac_speed(1000), 2);
    assert_eq!(umac_speed(100), 1);
    assert_eq!(umac_speed(10), 0);
}
