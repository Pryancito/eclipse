use super::*;
use alloc::task::Wake;
use core::task::Waker;

struct Nop;

impl Wake for Nop {
    fn wake(self: Arc<Self>) {}
}

#[async_std::test]
async fn a_sender_the_full_target_could_not_list_still_sends_again() {
    let path = "/run/dgram-test-cap";
    let rx = UnixSocketState::new();
    rx.set_socket_type(SocketType::SOCK_DGRAM);
    Socket::bind(&*rx, Endpoint::Unix(path.into())).unwrap();
    UnixSocketState::register(path.into(), rx.clone()).unwrap();
    let to = || Some(Endpoint::Unix(path.into()));
    let dgram = || {
        let s = UnixSocketState::new();
        s.set_socket_type(SocketType::SOCK_DGRAM);
        s
    };
    rx.make_roomy();
    let big = vec![7u8; UNIX_STREAM_BUF_MAX - 8];
    let filler = dgram();
    filler.make_roomy();
    assert_eq!(Socket::write(&*filler, &big, to()), Ok(big.len()));
    let senders: Vec<_> = (0..ROOM_WAITERS_MAX + 1).map(|_| dgram()).collect();
    for tx in &senders {
        assert_eq!(Socket::write(&**tx, &[1u8; 16], to()), Err(LxError::EAGAIN));
    }
    let last = senders.last().unwrap();
    // The one left off the list parks with a tick of its own.
    let waker = Waker::from(Arc::new(Nop));
    let mut cx = Context::from_waker(&waker);
    let mut wait = UnixPollWait {
        sock: last,
        events: PollEvents::OUT,
        sub_id: None,
        until: None,
        timer: None,
        need: 0,
    };
    assert!(Pin::new(&mut wait).poll(&mut cx).is_pending());
    assert!(wait.timer.is_some(), "nothing else would ever wake it");
    drop(wait);

    let mut buf = vec![0u8; big.len()];
    assert_eq!(Socket::read(&*rx, &mut buf).await.0, Ok(big.len()));
    async_std::task::sleep(ROOM_RETRY * 3).await;
    for (i, tx) in senders.iter().enumerate() {
        assert!(
            Socket::poll(&**tx, PollEvents::OUT).1,
            "sender {} is still waiting for a wake nobody owes it",
            i
        );
        assert_eq!(Socket::write(&**tx, &[1u8; 16], to()), Ok(16));
    }
}
