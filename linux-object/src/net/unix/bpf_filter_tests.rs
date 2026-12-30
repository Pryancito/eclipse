use super::*;
use crate::bpf::{BpfProg, SocketFilter};
use ebpf::insn::Insn;

fn pair(ty: SocketType) -> (Arc<UnixSocketState>, Arc<UnixSocketState>) {
    let a = UnixSocketState::new();
    let b = UnixSocketState::new();
    UnixSocketState::connect_pair(&a, &b);
    a.set_socket_type(ty);
    b.set_socket_type(ty);
    (a, b)
}

/// `r0 = ret; exit` as a loaded socket filter.
fn returning(ret: i32) -> SocketFilter {
    let insns = [
        Insn {
            code: 0xb7,
            dst: 0,
            src: 0,
            off: 0,
            imm: ret,
        },
        Insn {
            code: 0x95,
            ..Insn::default()
        },
    ];
    let opts = ebpf::verifier::Options {
        prog_type: ebpf::prog_type::SOCKET_FILTER,
        capable: false,
        leaks: false,
    };
    let mut log = ebpf::verifier::Log::new(0);
    let prog = ebpf::verifier::verify(&insns, &opts, &mut |_| None, &mut log).unwrap();
    SocketFilter(BpfProg::new(prog, [0; 16], crate::kmem::Charge::none()))
}

async fn read(at: &Arc<UnixSocketState>, n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    let got = Socket::read(&**at, &mut buf).await.0.expect("read");
    buf.truncate(got);
    buf
}

#[async_std::test]
async fn zero_drops_and_the_sender_is_told_it_went() {
    let (a, b) = pair(SocketType::SOCK_DGRAM);
    b.inner.lock().filter = Some(returning(0));
    assert_eq!(Socket::write(&*a, b"Ahoj!", None), Ok(5));
    assert!(b.inner.lock().buffer.is_empty());
    // Detached: the next one arrives.
    b.inner.lock().filter = None;
    Socket::write(&*a, b"dos", None).unwrap();
    assert_eq!(read(&b, 64).await, b"dos");
}

#[async_std::test]
async fn an_answer_trims_the_message() {
    let (a, b) = pair(SocketType::SOCK_SEQPACKET);
    b.inner.lock().filter = Some(returning(2));
    assert_eq!(Socket::write(&*a, b"Ahoj!", None), Ok(2));
    assert_eq!(read(&b, 64).await, b"Ah");
    // Bigger than the message keeps it whole.
    b.inner.lock().filter = Some(returning(-1));
    Socket::write(&*a, b"Ahoj!", None).unwrap();
    assert_eq!(read(&b, 64).await, b"Ahoj!");
}

#[async_std::test]
async fn a_stream_does_not_run_the_filter() {
    let (a, b) = pair(SocketType::SOCK_STREAM);
    b.inner.lock().filter = Some(returning(0));
    Socket::write(&*a, b"abc", None).unwrap();
    assert_eq!(read(&b, 64).await, b"abc");
}

#[test]
fn detach_without_a_filter_is_enoent() {
    let (_a, b) = pair(SocketType::SOCK_DGRAM);
    assert_eq!(b.set_filter_option(27, &[]), Some(Err(LxError::ENOENT)));
    b.inner.lock().filter = Some(returning(1));
    assert_eq!(b.set_filter_option(27, &[]), Some(Ok(0)));
    // Classic filters are refused, not ignored.
    assert_eq!(
        b.set_filter_option(26, &[0; 16]),
        Some(Err(LxError::ENOPROTOOPT))
    );
}
