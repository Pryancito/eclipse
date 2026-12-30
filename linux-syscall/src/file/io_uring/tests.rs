use super::*;

#[test]
fn sizes_round_up_and_the_cq_is_twice_the_sq() {
    let p = IoUringParams::default();
    assert_eq!(ring_sizes(1, &p), Ok((1, 2)));
    assert_eq!(ring_sizes(5, &p), Ok((8, 16)));
    assert_eq!(ring_sizes(0, &p), Err(LxError::EINVAL));
    assert_eq!(ring_sizes(IORING_MAX_ENTRIES + 1, &p), Err(LxError::EINVAL));
    let clamp = IoUringParams {
        flags: IORING_SETUP_CLAMP,
        ..Default::default()
    };
    assert_eq!(
        ring_sizes(u32::MAX, &clamp),
        Ok((IORING_MAX_ENTRIES, 2 * IORING_MAX_ENTRIES))
    );
    let cq = IoUringParams {
        flags: IORING_SETUP_CQSIZE,
        cq_entries: 100,
        ..Default::default()
    };
    assert_eq!(ring_sizes(8, &cq), Ok((8, 128)));
    let small = IoUringParams {
        flags: IORING_SETUP_CQSIZE,
        cq_entries: 4,
        ..Default::default()
    };
    assert_eq!(ring_sizes(8, &small), Err(LxError::EINVAL));
}

#[test]
fn the_probe_knows_the_opcodes_carried_out() {
    assert!(supported(op::NOP) && supported(op::READV) && supported(op::SOCKET));
    assert!(supported(op::SEND_ZC) && !supported(58) && !supported(200));
    assert!(supported(op::LAST));
}
