use super::*;

fn caller() -> Caller {
    Caller {
        uid: 0,
        gid: 0,
        admin: true,
    }
}

fn info(queues: u16, depth: u16) -> [u8; INFO_SIZE] {
    let mut b = [0u8; INFO_SIZE];
    b[0..2].copy_from_slice(&queues.to_le_bytes());
    b[2..4].copy_from_slice(&depth.to_le_bytes());
    b[8..12].copy_from_slice(&65536u32.to_le_bytes());
    b[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
    b
}

fn fetch_cmd(tag: u16) -> IoCmd {
    IoCmd {
        q_id: 0,
        tag,
        result: 0,
        addr: 0x1000,
    }
}

#[test]
fn command_numbers_plain_and_encoded() {
    // `UBLK_U_CMD_ADD_DEV` is `_IOWR('u', 0x04, struct ublksrv_ctrl_cmd)`.
    assert_eq!(cmd_nr(0xc020_7504), Some(CMD_ADD_DEV));
    assert_eq!(cmd_nr(0x8020_7513), Some(CMD_GET_FEATURES));
    assert_eq!(cmd_nr(0xc010_7521), Some(IO_COMMIT_AND_FETCH_REQ));
    assert_eq!(cmd_nr(CMD_START_DEV), Some(CMD_START_DEV));
    // Another driver's ioctl is not ours.
    assert_eq!(cmd_nr(0xc020_1204), None);
}

#[test]
fn layouts_parse_as_the_uapi_has_them() {
    let mut b = [0u8; 32];
    b[0..4].copy_from_slice(&7u32.to_le_bytes());
    b[4..6].copy_from_slice(&u16::MAX.to_le_bytes());
    b[6..8].copy_from_slice(&64u16.to_le_bytes());
    b[8..16].copy_from_slice(&0xdead_0000u64.to_le_bytes());
    b[16..24].copy_from_slice(&42u64.to_le_bytes());
    let c = CtrlCmd::parse(&b);
    assert_eq!(
        c,
        CtrlCmd {
            dev_id: 7,
            queue_id: u16::MAX,
            len: 64,
            addr: 0xdead_0000,
            data: 42
        }
    );
    let mut io = [0u8; 16];
    io[0..2].copy_from_slice(&1u16.to_le_bytes());
    io[2..4].copy_from_slice(&5u16.to_le_bytes());
    io[4..8].copy_from_slice(&(-5i32).to_le_bytes());
    io[8..16].copy_from_slice(&0x7000u64.to_le_bytes());
    let i = IoCmd::parse(&io);
    assert_eq!((i.q_id, i.tag, i.result, i.addr), (1, 5, -5, 0x7000));
    let r = Request::new(OP_WRITE, 8, vec![0; 4096]);
    let d = r.iod(0x5000);
    assert_eq!(u32_at(&d, 0), OP_WRITE);
    assert_eq!(u32_at(&d, 4), 8);
    assert_eq!(u64_at(&d, 8), 8);
    assert_eq!(u64_at(&d, 16), 0x5000);
}

#[test]
fn a_new_device_is_dead_with_one_queue_per_cpu_at_most() {
    let dev = UblkDev::new(3, &info(64, 128), caller()).unwrap();
    let i = dev.info();
    assert!(u16_at(&i, 0) as usize <= (kernel_hal::cpu::cpu_count() as usize).max(1));
    assert_eq!(u16_at(&i, 2), 128);
    assert_eq!(u16_at(&i, 4), S_DEV_DEAD);
    assert_eq!(u32_at(&i, 12), 3);
    assert_eq!(u64_at(&i, 24) & F_CMD_IOCTL_ENCODE, F_CMD_IOCTL_ENCODE);
    assert!(UblkDev::new(3, &info(0, 128), caller()).is_err());
    assert!(UblkDev::new(3, &info(1, 0), caller()).is_err());
    assert!(UblkDev::new(3, &info(1, 4097), caller()).is_err());
}

fn poll_once<F: Future>(f: Pin<&mut F>) -> Poll<F::Output> {
    let waker = futures::task::noop_waker();
    let mut cx = Context::from_waker(&waker);
    f.poll(&mut cx)
}

use core::pin::Pin;

#[test]
fn a_request_waits_for_a_fetch_and_the_commit_completes_it() {
    let dev = UblkDev::new(0, &info(1, 2), caller()).unwrap();
    // A flush has no data to copy: the whole round trip without user memory.
    let mut submit = Box::pin(dev.submit(OP_FLUSH, 0, Vec::new()));
    assert!(poll_once(submit.as_mut()).is_pending());
    assert_eq!(dev.queues[0].inner.lock().pending.len(), 1);
    let mut fetch = Box::pin(dev.fetch(fetch_cmd(1)));
    assert_eq!(poll_once(fetch.as_mut()), Poll::Ready(IO_RES_OK));
    // The descriptor names the request and the tag's buffer.
    let mut d = [0u8; IOD_SIZE];
    dev.queues[0].iods.read(IOD_SIZE, &mut d).unwrap();
    assert_eq!(u32_at(&d, 0), OP_FLUSH);
    assert_eq!(u64_at(&d, 16), 0x1000);
    assert!(poll_once(submit.as_mut()).is_pending());
    // Committing a tag that has no request is refused.
    assert!(dev.commit(&fetch_cmd(0)).is_err());
    dev.commit(&fetch_cmd(1)).unwrap();
    match poll_once(submit.as_mut()) {
        Poll::Ready((0, _)) => {}
        _ => panic!("the commit did not complete the request"),
    }
}

#[test]
fn a_cancelled_fetch_gives_its_request_to_the_next_one() {
    let dev = UblkDev::new(1, &info(1, 2), caller()).unwrap();
    let mut a = Box::pin(dev.fetch(fetch_cmd(0)));
    assert!(poll_once(a.as_mut()).is_pending());
    // A second fetch on a fetched tag is refused.
    let mut again = Box::pin(dev.fetch(fetch_cmd(0)));
    assert_eq!(
        poll_once(again.as_mut()),
        Poll::Ready(-(LxError::EINVAL as i32))
    );
    drop(again);
    let mut submit = Box::pin(dev.submit(OP_FLUSH, 0, Vec::new()));
    assert!(poll_once(submit.as_mut()).is_pending());
    // Handed to tag 0, whose fetch then goes (its ring closed).
    drop(a);
    let mut b = Box::pin(dev.fetch(fetch_cmd(1)));
    assert_eq!(poll_once(b.as_mut()), Poll::Ready(IO_RES_OK));
    dev.commit(&fetch_cmd(1)).unwrap();
    assert!(matches!(poll_once(submit.as_mut()), Poll::Ready((0, _))));
    // And tag 0 can be fetched again.
    let mut c = Box::pin(dev.fetch(fetch_cmd(0)));
    assert!(poll_once(c.as_mut()).is_pending());
}

#[test]
fn a_stopped_device_fails_its_requests_and_aborts_its_fetches() {
    let dev = UblkDev::new(2, &info(1, 2), caller()).unwrap();
    let mut f = Box::pin(dev.fetch(fetch_cmd(0)));
    assert!(poll_once(f.as_mut()).is_pending());
    let mut a = Box::pin(dev.submit(OP_FLUSH, 0, Vec::new()));
    let mut b = Box::pin(dev.submit(OP_FLUSH, 0, Vec::new()));
    assert!(poll_once(a.as_mut()).is_pending());
    assert!(poll_once(b.as_mut()).is_pending());
    // `a` went to the fetch, `b` waits in line; neither is answered.
    dev.stop();
    let eio = -(LxError::EIO as i32);
    assert!(matches!(poll_once(a.as_mut()), Poll::Ready((r, _)) if r == eio));
    assert!(matches!(poll_once(b.as_mut()), Poll::Ready((r, _)) if r == eio));
    assert!(dev.commit(&fetch_cmd(0)).is_err());
    let mut late = Box::pin(dev.submit(OP_FLUSH, 0, Vec::new()));
    assert!(matches!(poll_once(late.as_mut()), Poll::Ready((r, _)) if r == eio));
    let mut g = Box::pin(dev.fetch(fetch_cmd(1)));
    assert_eq!(poll_once(g.as_mut()), Poll::Ready(IO_RES_ABORT));
}

#[test]
fn start_waits_for_every_tag() {
    let dev = UblkDev::new(4, &info(1, 2), caller()).unwrap();
    assert!(!dev.all_ready());
    let mut a = Box::pin(dev.fetch(fetch_cmd(0)));
    assert!(poll_once(a.as_mut()).is_pending());
    assert!(!dev.all_ready());
    let mut b = Box::pin(dev.fetch(fetch_cmd(1)));
    assert!(poll_once(b.as_mut()).is_pending());
    assert!(dev.all_ready());
}

#[test]
fn the_server_node_opens_once_and_a_path_open_holds_nothing() {
    let dev = UblkDev::new(5, &info(1, 2), caller()).unwrap();
    let node = UblkChar::new(dev.clone());
    // The server's open, then a second one while it is open: `EBUSY`.
    node.claim().unwrap();
    opened(&node, false);
    assert_eq!(node.claim(), Err(LxError::EBUSY));
    // An `O_PATH` descriptor taken meanwhile and kept past the server.
    opened(&node, true);
    // The server goes: its last open closed stops the device, though the
    // path descriptor is still there.
    closed(&node, false);
    assert!(dev.gone());
    closed(&node, true);
    // The node opens again once the server's open is gone.
    node.claim().unwrap();
}
