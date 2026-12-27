//! The RM escapes with an RM behind them: one that a process serves
//! (`nvctl::remote`), played here, which keeps what it is asked and answers
//! what the test says. The kernel's own RM needs a GPU.

use super::tests::{alloc_memory, caller_with_fd, gpu, iowr, registers};
use super::*;
use crate::fs::devfs::drm::test_globals;
use alloc::boxed::Box;
use alloc::vec;
use core::sync::atomic::AtomicUsize;
use nvctl::remote::{self, op};

const SERVER: u64 = 0x5e_0002;

/// A message of the kernel's: the op, its `a`, and its bytes.
type Asked = (u32, u64, Vec<u8>);

/// The process that serves the RM.
struct FakeRm {
    asked: Mutex<Vec<Asked>>,
    /// The status every escape is answered with; and written at this place of
    /// the payload.
    status: Mutex<(u32, usize)>,
    /// What follows the payload of an RM_MAP_MEMORY.
    mapping: Vec<u8>,
}

impl remote::Link for FakeRm {
    fn call(&self, op: u32, a: u64, data: &[u8]) -> core::result::Result<(u64, Vec<u8>), i32> {
        self.asked.lock().push((op, a, data.to_vec()));
        let (status, at) = *self.status.lock();
        let mut back = match op {
            op::RM_ESCAPE | op::RM_MAP_MEMORY | op::MAP_UNRECORDED => {
                data[remote::CALLER_LEN..].to_vec()
            }
            op::RM_ESCAPE_LENDING => {
                let loan = &data[remote::CALLER_LEN..];
                let pages = u32_at(loan, 20) as usize;
                loan[remote::LOAN_LEN + 8 * pages..].to_vec()
            }
            _ => return Err(remote::ENOSYS),
        };
        let written = if op == op::MAP_UNRECORDED {
            a as u32
        } else {
            status
        };
        put_u32(&mut back, at, written);
        if op == op::RM_MAP_MEMORY {
            back.extend_from_slice(&self.mapping);
        }
        Ok((u64::from(status), back))
    }
    // The opens other tests close tell it too.
    fn tell(&self, _op: u32, _a: u64) {}
}

/// The loans made and given back.
static LENT: AtomicUsize = AtomicUsize::new(0);
static RETURNED: AtomicUsize = AtomicUsize::new(0);

struct FakeLoan;
impl remote::Loan for FakeLoan {
    fn give_back(self: Box<Self>) {
        RETURNED.fetch_add(1, Ordering::SeqCst);
    }
}

/// [`FakeRm`] serving, until the drop. Its GPU is instance 1, and its memory
/// is what `owns` says.
struct Serving {
    rm: Arc<FakeRm>,
    link: Arc<dyn remote::Link>,
    _globals: test_globals::Held,
}

impl Serving {
    fn new(mapping: Vec<u8>, owns: fn(u64, u64) -> Option<bool>) -> Serving {
        let globals = test_globals::lock();
        let rm = Arc::new(FakeRm {
            asked: Mutex::new(Vec::new()),
            status: Mutex::new((NV_OK, 0)),
            mapping,
        });
        let link: Arc<dyn remote::Link> = rm.clone();
        let card = nvctl::Card {
            minor: 0,
            domain: 0,
            bus: 0x5c,
            slot: 0,
            device_id: 0x1f06,
            reg_address: 0,
            reg_size: 0,
            fb_address: 0,
            fb_size: 0,
            instance: Some(1),
        };
        let hello = remote::hello_of(
            true,
            &[remote::ServedCard {
                card,
                gpu_id: 0x5c00,
                uuid: Some([0x5c; 16]),
            }],
        );
        let server = remote::Server {
            owns: Arc::new(owns),
            lend: Arc::new(|_| {
                LENT.fetch_add(1, Ordering::SeqCst);
                Some(Box::new(FakeLoan))
            }),
            id: SERVER,
        };
        remote::serve(link.clone(), &hello, server).expect("nobody else serves one");
        Serving {
            rm,
            link,
            _globals: globals,
        }
    }

    fn answer(&self, status: u32, at: usize) {
        *self.rm.status.lock() = (status, at);
    }

    fn asked(&self) -> Vec<Asked> {
        core::mem::take(&mut *self.rm.asked.lock())
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        remote::gone(&self.link);
    }
}

fn nobodys(_start: u64, _len: u64) -> Option<bool> {
    None
}

fn no_fds(_fd: i32) -> Option<Arc<dyn INode>> {
    None
}

/// Every escape that is only the RM's reaches it once with who asks and the
/// payload, and its payload comes back to the caller's memory. The ioctl
/// fails only when the RM's own return does.
#[test]
fn an_escape_goes_to_the_rm_and_its_answer_comes_back() {
    let serving = Serving::new(Vec::new(), nobodys);
    let open = gpu(0);
    let caller = caller_with_fd(&no_fds);
    for (nr, size, at) in [
        (esc::RM_ALLOC, 32, 28),
        (esc::RM_ALLOC, 48, 44),
        (esc::RM_ALLOC_MEMORY, ALLOC_MEMORY_SIZE, 40),
        (esc::RM_VID_HEAP_CONTROL, VID_HEAP_CONTROL_SIZE, 20),
        (esc::RM_FREE, 16, 12),
        (esc::RM_CONTROL, CONTROL_SIZE, 28),
        (esc::RM_DUP_OBJECT, 28, 24),
        (esc::RM_SHARE, 28, 24),
        (esc::RM_UNMAP_MEMORY, 32, 24),
        (esc::RM_UPDATE_DEVICE_MAPPING_INFO, 32, 24),
    ] {
        for status in [NV_OK, 0x51] {
            serving.answer(status, at);
            let sent: Vec<u8> = (0..size as u8).collect();
            let mut p = sent.clone();
            // `pMemory` of an OS descriptor would be pinned: not this class.
            let result = open.ioctl(iowr(nr, size), p.as_mut_ptr() as usize, &caller);
            let expected = if status == NV_OK {
                Ok(0)
            } else {
                Err(LxError::EINVAL)
            };
            assert_eq!(result, expected, "escape {nr:#x}");
            let asked = serving.asked();
            assert_eq!(asked.len(), 1, "escape {nr:#x}");
            let (op, a, data) = &asked[0];
            assert_eq!((*op, *a), (op::RM_ESCAPE, u64::from(nr)));
            let (who, payload) = data.split_at(remote::CALLER_LEN);
            assert_eq!(payload, &sent[..]);
            assert_eq!(u64_at(who, 0), open.os_info() as u64);
            assert_eq!(u32_at(who, 16), 1234);
            assert_eq!(&who[24..30], b"ollama");
            let mut back = sent;
            put_u32(&mut back, at, status);
            assert_eq!(p, back, "escape {nr:#x}");
        }
    }
}

/// Memory libcuda allocated itself: its pages are pinned, lent to the RM with
/// the escape, and unpinned when the RM gives them back, not before.
#[test]
fn an_os_descriptor_goes_with_its_pages_lent() {
    let serving = Serving::new(Vec::new(), nobodys);
    serving.answer(NV_OK, 40);
    let held = Arc::new(());
    let keep = held.clone();
    let pin = move |va: usize, count: usize, writable: bool| {
        Ok(nvctl::UserPages {
            va,
            phys: (0..count as u64)
                .map(|i| 0x9000_0000 + i * 0x3000)
                .collect(),
            writable,
            keep: Box::new(keep.clone()),
        })
    };
    let caller = NvCaller {
        pin_user_pages: &pin,
        ..caller_with_fd(&no_fds)
    };
    let (lent, returned) = (LENT.load(Ordering::SeqCst), RETURNED.load(Ordering::SeqCst));
    let mut p = alloc_memory(OS_DESCRIPTOR_CLASS, 0, 0x7000_0000, 0x2fff);
    let sent = p;
    let command = iowr(esc::RM_ALLOC_MEMORY, p.len());
    assert_eq!(
        gpu(0).ioctl(command, p.as_mut_ptr() as usize, &caller),
        Ok(0)
    );
    let asked = serving.asked();
    assert_eq!(asked.len(), 1);
    let (op, a, data) = &asked[0];
    assert_eq!(
        (*op, *a),
        (op::RM_ESCAPE_LENDING, u64::from(esc::RM_ALLOC_MEMORY))
    );
    let loan = &data[remote::CALLER_LEN..];
    assert_eq!(u64_at(loan, 8), 0x7000_0000);
    assert_eq!((u32_at(loan, 16), u32_at(loan, 20)), (1, 3));
    let pages = &loan[remote::LOAN_LEN..];
    assert_eq!(
        [u64_at(pages, 0), u64_at(pages, 8), u64_at(pages, 16)],
        [0x9000_0000, 0x9000_3000, 0x9000_6000]
    );
    assert_eq!(&pages[24..], &sent[..]);
    assert_eq!(LENT.load(Ordering::SeqCst), lent + 1);
    assert_eq!(RETURNED.load(Ordering::SeqCst), returned);
    // The test's, the pin's, and the pages'.
    assert_eq!(Arc::strong_count(&held), 3);
    assert!(remote::give_back(SERVER, u64_at(loan, 0)));
    assert_eq!(RETURNED.load(Ordering::SeqCst), returned + 1);
    assert_eq!(Arc::strong_count(&held), 2);
    assert!(!remote::give_back(SERVER, u64_at(loan, 0)), "only once");
}

/// The mapping of an RM_MAP_MEMORY is what the open behind the payload's fd
/// maps from then on. One that open cannot take, or of memory that is not the
/// RM's, is undone in the RM, and the payload says why.
#[test]
fn a_mapping_is_recorded_or_undone_in_the_rm() {
    let raw = registers(1).to_raw();
    let mut mapping = Vec::new();
    for word in [
        raw.valid,
        raw.ctl,
        raw.gpu_instance,
        raw.memory_type,
        raw.caching,
        raw.prot,
    ] {
        mapping.extend_from_slice(&word.to_le_bytes());
    }
    mapping.extend_from_slice(&raw.start.to_le_bytes());
    mapping.extend_from_slice(&raw.size.to_le_bytes());
    const STATUS: usize = 40;
    let command = iowr(esc::RM_MAP_MEMORY, MAP_MEMORY_SIZE);
    let target: Arc<dyn INode> = Arc::new(gpu(0));
    let fds = |fd: i32| (fd == 7).then(|| target.clone());
    let caller = caller_with_fd(&fds);
    let map = |fd: u32| {
        let mut p = vec![0u8; MAP_MEMORY_SIZE];
        put_u32(&mut p, MAP_MEMORY_FD, fd);
        let result = gpu(0).ioctl(command, p.as_mut_ptr() as usize, &caller);
        (result, u32_at(&p, STATUS))
    };
    let ops = |serving: &Serving| -> Vec<(u32, u64)> {
        serving.asked().iter().map(|(op, a, _)| (*op, *a)).collect()
    };
    {
        let serving = Serving::new(mapping.clone(), |_, _| Some(true));
        serving.answer(NV_OK, STATUS);
        assert_eq!(map(7), (Ok(0), NV_OK));
        assert_eq!(ops(&serving), [(op::RM_MAP_MEMORY, 0)]);
        let open = target.downcast_ref::<NvidiaOpen>().unwrap();
        assert_eq!(open.state.lock().mapping, Some(registers(1)));
        // It has one already.
        let why = nvctl::NV_ERR_STATE_IN_USE;
        assert_eq!(map(7), (Ok(0), why));
        assert_eq!(
            ops(&serving),
            [(op::RM_MAP_MEMORY, 0), (op::MAP_UNRECORDED, u64::from(why))]
        );
        // No open there.
        let why = NV_ERR_INVALID_ARGUMENT;
        assert_eq!(map(8), (Ok(0), why));
        assert_eq!(
            ops(&serving),
            [(op::RM_MAP_MEMORY, 0), (op::MAP_UNRECORDED, u64::from(why))]
        );
    }
    let serving = Serving::new(mapping, nobodys);
    serving.answer(NV_OK, STATUS);
    let (result, status) = map(7);
    assert_eq!(result, Ok(0));
    assert_ne!(status, NV_OK);
    assert_eq!(
        ops(&serving),
        [
            (op::RM_MAP_MEMORY, 0),
            (op::MAP_UNRECORDED, u64::from(status))
        ]
    );
}
