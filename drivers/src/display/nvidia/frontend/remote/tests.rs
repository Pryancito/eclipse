use super::super::{
    alloc_os_event, cards, free_os_event, map_unrecorded, release, rm_escape, rm_escape_lending,
    rm_map_memory, rm_up, service_nonstall, uvm_free, uvm_map_external, uvm_move_block,
    uvm_p2p_caps, uvm_pages, uvm_sked_reflected, uvm_user_pages, uvm_va_space_device,
    uvm_video_memory,
};
use super::*;
use alloc::vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use nvidia_rm_sys::types::{
    NV_ERR_INSUFFICIENT_RESOURCES, NV_ERR_INVALID_STATE, NV_ERR_NOT_READY, NV_OK,
};

fn card(minor: u32, instance: Option<u32>) -> ServedCard {
    ServedCard {
        card: Card {
            minor,
            domain: 0,
            bus: 0x2d + minor as u8,
            slot: 0,
            device_id: 0x2684,
            reg_address: 0xfb00_0000,
            reg_size: 16 << 20,
            fb_address: 0xd000_0000_0000 + minor as u64,
            fb_size: 256 << 20,
            instance,
        },
        gpu_id: 0x2d00 + minor,
        uuid: instance.map(|i| [i as u8 + 1; GPU_UUID_LEN]),
    }
}

fn a_caller() -> Caller {
    Caller {
        os_info: 0xffff_8000_1234_0000,
        ctl: true,
        admin: false,
        gpu_mask: 0b10,
        pid: 4242,
        name: Caller::name_of(b"nvidia-smi"),
    }
}

#[test]
fn a_hello_says_the_rm_and_its_gpus() {
    let cards = vec![card(0, Some(0)), card(1, None)];
    let b = hello_of(true, &cards);
    assert_eq!(parse_hello(&b), Some((true, cards.clone())));
    assert_eq!(parse_hello(&hello_of(false, &[])), Some((false, vec![])));
}

#[test]
fn a_hello_that_is_not_one_is_refused() {
    let b = hello_of(true, &[card(0, Some(0))]);
    assert_eq!(parse_hello(&b[..b.len() - 1]), None, "short");
    let mut magic = b.clone();
    magic[0] ^= 1;
    assert_eq!(parse_hello(&magic), None, "not ours");
    let mut up = b.clone();
    up[8] = 2;
    assert_eq!(parse_hello(&up), None, "rm_up is a flag");
    let mut flag = b.clone();
    flag[HEAD_LEN + 12] = 7;
    assert_eq!(parse_hello(&flag), None, "instance is a flag");
    // A minor out of its place.
    let b = hello_of(true, &[card(1, Some(0))]);
    assert_eq!(parse_hello(&b), None);
    let many: Vec<ServedCard> = (0..=CARDS_MAX as u32).map(|m| card(m, None)).collect();
    assert_eq!(parse_hello(&hello_of(true, &many)), None, "too many");
}

#[test]
fn a_caller_goes_whole_and_its_name_always_ends() {
    let c = a_caller();
    let b = encode_caller(&c);
    let back = decode_caller(&b).unwrap();
    assert_eq!(
        (
            back.os_info,
            back.ctl,
            back.admin,
            back.gpu_mask,
            back.pid,
            back.name
        ),
        (c.os_info, c.ctl, c.admin, c.gpu_mask, c.pid, c.name)
    );
    let mut long = b;
    long[24..].fill(b'x');
    assert_eq!(decode_caller(&long).unwrap().name[CALLER_NAME_LEN - 1], 0);
    let mut bad = b;
    bad[8] = 2;
    assert!(decode_caller(&bad).is_none(), "ctl is a flag");
}

/// An RM that answers an escape by turning its payload around, and counts
/// what it was told.
#[derive(Default)]
struct Mirror {
    released: AtomicUsize,
    last_pid: AtomicUsize,
    /// What `map_memory` grants, and the last `why` it was told.
    grants: lock::Mutex<Option<MmapContext>>,
    unrecorded: AtomicUsize,
    /// The pages it was last lent, as it took them, while it keeps them;
    /// and whether it keeps the next ones.
    kept: lock::Mutex<Option<UserPages>>,
    keeps: core::sync::atomic::AtomicBool,
    lent: lock::Mutex<Option<(usize, Vec<u64>, bool)>>,
    /// The last OS event registered and freed, as (client, os_info, fd).
    registered: lock::Mutex<Option<(u32, usize, u32)>>,
    freed: lock::Mutex<Option<(u32, u32)>>,
    /// What a look at the nonstall interrupts finds.
    nonstall: lock::Mutex<Option<NonstallPoll>>,
    /// UVM: the last mapping, object freed, block of pages (held while
    /// the RM would have memory of them) and user pages it was given.
    mapped: lock::Mutex<Option<ExternalMapping>>,
    uvm_freed: lock::Mutex<Option<(u32, u32)>>,
    held: lock::Mutex<Option<(u64, u64, Arc<dyn core::any::Any + Send + Sync>)>>,
    uvm_moved: lock::Mutex<Option<BlockMove>>,
    uvm_lent: lock::Mutex<Option<(usize, Vec<u64>, u32, bool)>>,
    /// How many times it was asked to enable HDMI audio.
    kicked: AtomicUsize,
    /// What it says it has now, and how many times it was asked.
    hello: lock::Mutex<Vec<u8>>,
    hellos: AtomicUsize,
}

impl Rm for Mirror {
    fn escape(&self, cmd: u32, payload: &mut [u8], caller: &Caller) -> NV_STATUS {
        self.last_pid.store(caller.pid as usize, Ordering::SeqCst);
        payload.reverse();
        cmd + 1
    }

    fn release(&self, os_info: usize) {
        self.released.store(os_info, Ordering::SeqCst);
    }

    fn escape_lending(
        &self,
        cmd: u32,
        payload: &mut [u8],
        _caller: &Caller,
        pages: UserPages,
    ) -> NV_STATUS {
        *self.lent.lock() = Some((pages.va, pages.phys.clone(), pages.writable));
        payload.reverse();
        if self.keeps.load(Ordering::SeqCst) {
            *self.kept.lock() = Some(pages);
        }
        cmd + 2
    }

    fn map_memory(&self, payload: &mut [u8], _caller: &Caller) -> (NV_STATUS, Option<MmapContext>) {
        payload.fill(0xee);
        (NV_OK, *self.grants.lock())
    }

    fn map_unrecorded(&self, payload: &mut [u8], _caller: &Caller, why: NV_STATUS) {
        payload[0] = 0x55;
        self.unrecorded.store(why as usize, Ordering::SeqCst);
    }

    fn alloc_os_event(&self, client: u32, os_info: usize, fd: u32) -> NV_STATUS {
        *self.registered.lock() = Some((client, os_info, fd));
        0x31
    }

    fn free_os_event(&self, client: u32, fd: u32) -> NV_STATUS {
        *self.freed.lock() = Some((client, fd));
        0x32
    }

    fn service_nonstall(&self) -> NonstallPoll {
        self.nonstall.lock().unwrap_or(NonstallPoll::Serviced(0))
    }

    fn kick_hdmi_audio(&self) -> String {
        let n = self.kicked.fetch_add(1, Ordering::SeqCst) + 1;
        alloc::format!("[hdmi-audio] 2d:00.0 [console GPU, drives the monitor]: kick {n}\n")
    }

    fn hello(&self) -> Vec<u8> {
        self.hellos.fetch_add(1, Ordering::SeqCst);
        self.hello.lock().clone()
    }

    fn uvm_va_space_device(
        &self,
        caller: &Caller,
        h_client: u32,
        h_va_space: u32,
        gpu_instance: u32,
    ) -> Result<u32, NV_STATUS> {
        assert_eq!(caller.pid, 4242);
        match gpu_instance {
            0 => Ok(h_client ^ h_va_space),
            _ => Err(0x33),
        }
    }

    fn uvm_map_external(&self, _caller: &Caller, m: &ExternalMapping) -> Result<u32, NV_STATUS> {
        *self.mapped.lock() = Some(*m);
        if m.base == REFUSED_BASE {
            return Err(0x1a);
        }
        Ok(0x7171)
    }

    fn uvm_take_map_failure(&self) -> Option<MapFailure> {
        let m = (*self.mapped.lock())?;
        (m.base == REFUSED_BASE).then(|| a_failure(m.base))
    }

    fn uvm_free(&self, _caller: &Caller, h_client: u32, h_object: u32) -> NV_STATUS {
        *self.uvm_freed.lock() = Some((h_client, h_object));
        if h_object == 0x9191 {
            // The memory made of the pool: the RM lets the pages go.
            *self.held.lock() = None;
        }
        NV_OK
    }

    fn uvm_sked_reflected(&self, _caller: &Caller, r: &SkedRange) -> Result<(u32, u32), NV_STATUS> {
        Ok((r.h_client + 1, r.h_device + 1))
    }

    fn uvm_video_memory(
        &self,
        _caller: &Caller,
        h_client: u32,
        h_device: u32,
        length: u64,
    ) -> Result<u32, NV_STATUS> {
        if length == 0 {
            return Err(NV_ERR_INVALID_STATE);
        }
        Ok(h_client + h_device + (length >> 32) as u32)
    }

    fn uvm_move_block(&self, _caller: &Caller, m: &BlockMove) -> (Moved, NV_STATUS) {
        *self.uvm_moved.lock() = Some(*m);
        (Moved::from_raw(m.h_to), m.h_from)
    }

    fn uvm_p2p_caps(&self, a: u32, b: u32) -> Result<P2pCaps, NV_STATUS> {
        if a == b {
            return Err(0x44);
        }
        Ok(P2pCaps {
            read: 1,
            write: 1,
            atomics: 0,
            connectivity: a << 8 | b,
        })
    }

    fn uvm_pages(
        &self,
        _caller: &Caller,
        _h_client: u32,
        _h_device: u32,
        pages: &Pages,
        gpu_cached: bool,
    ) -> Result<u32, NV_STATUS> {
        assert!(gpu_cached);
        *self.held.lock() = Some((pages.phys, pages.size, pages.keep.clone()));
        Ok(0x9191)
    }

    fn uvm_user_pages(
        &self,
        _caller: &Caller,
        h_client: u32,
        _h_device: u32,
        pages: UserPages,
        gpu_cached: bool,
    ) -> Result<u32, NV_STATUS> {
        *self.uvm_lent.lock() = Some((pages.va, pages.phys.clone(), h_client, gpu_cached));
        Ok(0xa1a1)
    }
}

fn system(start: u64, size: u64) -> MmapContext {
    MmapContext::from_raw(&RawMmapContext {
        valid: 1,
        ctl: 1,
        gpu_instance: 0,
        memory_type: 0,
        caching: 0,
        prot: 2,
        start,
        size,
    })
    .unwrap()
}

#[test]
fn the_server_answers_an_escape_and_a_release() {
    let rm = Mirror::default();
    let mut msg = encode_caller(&a_caller()).to_vec();
    msg.extend_from_slice(&[1, 2, 3]);
    let mut out = Vec::new();
    assert_eq!(answer(&rm, op::RM_ESCAPE, 0x2a, &msg, &mut out), Ok(0x2b));
    assert_eq!(out, [3, 2, 1]);
    assert_eq!(rm.last_pid.load(Ordering::SeqCst), 4242);
    assert_eq!(answer(&rm, op::RELEASE, 0x77, &[], &mut out), Ok(0));
    assert_eq!(rm.released.load(Ordering::SeqCst), 0x77);
    assert_eq!(
        answer(&rm, op::RM_ESCAPE, 0x2a, &msg[..CALLER_LEN - 1], &mut out),
        Err(EINVAL)
    );
    assert_eq!(
        answer(&rm, op::RM_ESCAPE, 1 << 40, &msg, &mut out),
        Err(EINVAL)
    );
    assert_eq!(answer(&rm, 7, 0, &[], &mut out), Err(ENOSYS));
}

/// What the loader would say: pins at 0x1000_0000.., a BAR at
/// 0xe000_0000..; pages lent as they are, counted in [`LENT`], those given
/// back in [`GIVEN`].
fn server() -> Server {
    Server {
        owns: owns_of(),
        lend: Arc::new(|pages| {
            if pages.phys.contains(&0) {
                return None;
            }
            LENT.fetch_add(1, Ordering::SeqCst);
            Some(Box::new(Counted))
        }),
        id: SERVER,
    }
}

const SERVER: u64 = 0x5e;
static LENT: AtomicUsize = AtomicUsize::new(0);
static GIVEN: AtomicUsize = AtomicUsize::new(0);

struct Counted;

impl Loan for Counted {
    fn give_back(self: Box<Self>) {
        GIVEN.fetch_add(1, Ordering::SeqCst);
    }
}

fn owns_of() -> Owns {
    Arc::new(|start, size| {
        let end = start + size;
        if start >= 0x1000_0000 && end <= 0x1010_0000 {
            Some(false)
        } else if start >= 0xe000_0000 && end <= 0xf000_0000 {
            Some(true)
        } else {
            None
        }
    })
}

/// The base a [`Mirror`] refuses to map at, and what it says of it.
const REFUSED_BASE: u64 = 0x7fff_e442_3000;

fn a_failure(base: u64) -> MapFailure {
    MapFailure {
        stage: 1,
        status: 0x1a,
        small_pages: 1,
        ranges: 1,
        base,
        length: 16 << 20,
        offset: 0,
        va_start: 0x20_0000,
        va_limit: 0x7fff_ffff_ffff,
        internal_start: 0xff_0000_0000,
        internal_limit: 0xff_ffff_ffff,
        server_start: 1 << 32,
        server_limit: (1 << 32) + (512 << 20) - 1,
    }
}

#[test]
fn a_map_failure_goes_whole() {
    let f = a_failure(0x1234_5000);
    assert_eq!(decode_failure(&encode_failure(&f)), Some(f));
    assert_eq!(decode_failure(&encode_failure(&f)[1..]), None);
}

/// The kernel's end of a link straight to [`answer`] on a [`Mirror`].
struct Direct(Mirror, AtomicUsize);

impl Link for Direct {
    fn call(&self, op: u32, a: u64, data: &[u8]) -> Result<(u64, Vec<u8>), i32> {
        let mut out = Vec::new();
        let word = answer(&self.0, op, a, data, &mut out)?;
        Ok((word, out))
    }

    fn tell(&self, op: u32, a: u64) {
        self.1.fetch_add(1, Ordering::SeqCst);
        let _ = answer(&self.0, op, a, &[], &mut Vec::new());
    }
}

/// With a process serving the RM, the device files' calls are its: the
/// escapes and closes go over the link, the GPUs are its, and what is not
/// carried yet is refused without entering this address space's RM (which
/// was never built). Once it is gone, there is no RM again.
#[test]
fn a_served_rm_is_the_one_the_device_files_reach() {
    let _g = crate::test_globals::LOCK.lock();
    assert!(!rm_up());
    let direct = Arc::new(Direct(Mirror::default(), AtomicUsize::new(0)));
    let link: Arc<dyn Link> = direct.clone();
    let served = vec![card(0, Some(0)), card(1, Some(3))];
    assert_eq!(
        serve(link.clone(), &hello_of(true, &served), server()),
        Ok(served.clone())
    );
    assert!(rm_up());
    let listed = cards();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[1].gpu_id(), 0x2d01, "the process's RM's id");
    assert_eq!(listed[1].uuid(), Some([4; GPU_UUID_LEN]));

    let mut payload = [1u8, 2, 3, 4];
    assert_eq!(rm_escape(0x2a, &mut payload, &a_caller()), 0x2b);
    assert_eq!(payload, [4, 3, 2, 1]);
    release(0x99);
    assert_eq!(direct.0.released.load(Ordering::SeqCst), 0x99);
    assert_eq!(direct.1.load(Ordering::SeqCst), 1, "told, not asked");
    assert_eq!(alloc_os_event(1, 0xffff_8000_0000_1000, 3), 0x31);
    assert_eq!(
        *direct.0.registered.lock(),
        Some((1, 0xffff_8000_0000_1000, 3))
    );
    assert_eq!(free_os_event(1, 3), 0x32);
    assert_eq!(*direct.0.freed.lock(), Some((1, 3)));
    for poll in [
        NonstallPoll::Serviced(0b101),
        NonstallPoll::Busy,
        NonstallPoll::Failed(0x1f),
    ] {
        *direct.0.nonstall.lock() = Some(poll);
        assert_eq!(service_nonstall(), poll, "the process's look");
    }
    assert!(is_server(SERVER) && !is_server(SERVER + 1));

    let other: Arc<dyn Link> = Arc::new(Direct(Mirror::default(), AtomicUsize::new(0)));
    assert_eq!(
        serve(other.clone(), &hello_of(true, &[]), server()),
        Err(Refused::Taken)
    );
    gone(&other);
    assert!(rm_up(), "only the server's own going ends it");

    gone(&link);
    assert!(!rm_up());
    assert!(!is_server(SERVER));
    assert_eq!(service_nonstall(), NonstallPoll::Serviced(0));
    assert_eq!(rm_escape(0x2a, &mut payload, &a_caller()), NV_ERR_NOT_READY);
    assert_eq!(alloc_os_event(1, 2, 3), NV_OK);
    let _ = nvidia_rm_sys::frontend::events::free_os_event(1, 3);
}

/// A process whose RM is not up yet serves no escape: they are refused as
/// with no RM.
#[test]
fn a_served_rm_that_is_down_takes_no_escape() {
    let _g = crate::test_globals::LOCK.lock();
    let direct = Arc::new(Direct(Mirror::default(), AtomicUsize::new(0)));
    let link: Arc<dyn Link> = direct.clone();
    assert!(serve(link.clone(), &hello_of(false, &[card(0, None)]), server()).is_ok());
    assert!(!rm_up());
    let mut payload = [1u8, 2];
    assert_eq!(rm_escape(0x2a, &mut payload, &a_caller()), NV_ERR_NOT_READY);
    assert_eq!(payload, [1, 2]);
    assert_eq!(cards().len(), 1);
    assert_eq!(cards()[0].gpu_id(), u32::MAX);
    gone(&link);
    assert_eq!(serve(link.clone(), b"no", server()), Err(Refused::Invalid));
}

/// A mapping the process's RM grants is the kernel's only if it is the
/// process's memory, of the kind it says: system memory it pinned, an
/// aperture in a BAR. Anything else is refused, and the RM told so.
#[test]
fn a_served_rm_maps_only_its_process_s_memory() {
    let _g = crate::test_globals::LOCK.lock();
    let direct = Arc::new(Direct(Mirror::default(), AtomicUsize::new(0)));
    let link: Arc<dyn Link> = direct.clone();
    serve(link.clone(), &hello_of(true, &[card(0, Some(0))]), server()).unwrap();
    let grant = |m: Option<MmapContext>| *direct.0.grants.lock() = m;

    let mut payload = [0u8; 56];
    grant(Some(system(0x1000_0000, 0x2000)));
    assert_eq!(
        rm_map_memory(&mut payload, &a_caller()),
        (NV_OK, Some(system(0x1000_0000, 0x2000)))
    );
    assert_eq!(payload, [0xee; 56], "the payload as the RM left it");

    grant(None);
    assert_eq!(rm_map_memory(&mut payload, &a_caller()), (NV_OK, None));

    // System memory it never pinned, and a BAR called system memory. The
    // refusal is the CLIENT's answer, in the payload's status as the RM's
    // unmap leaves it, and the escape itself succeeded: Linux escape.c puts
    // a failed `nv_add_mapping_context_to_file` in `pParms->status` and the
    // ioctl returns 0, and the in-kernel path does the same
    // (`nvidia-rm-sys` `a_record_that_does_not_hold_up_is_unmapped_at_once`).
    // An escape status here turned the same failure into an ioctl error on
    // one path and a payload status on the other.
    for start in [0x2000_0000, 0xe000_0000] {
        grant(Some(system(start, 0x1000)));
        assert_eq!(rm_map_memory(&mut payload, &a_caller()), (NV_OK, None));
        assert_eq!(payload[0], 0x55, "the RM was told");
        assert_eq!(
            direct.0.unrecorded.swap(0, Ordering::SeqCst),
            NV_ERR_INVALID_STATE as usize
        );
    }
    // An aperture in its BAR.
    let mut aperture = system(0xe000_0000, 0x1000).to_raw();
    aperture.ctl = 0;
    aperture.memory_type = 2;
    let aperture = MmapContext::from_raw(&aperture).unwrap();
    grant(Some(aperture));
    assert_eq!(
        rm_map_memory(&mut payload, &a_caller()),
        (NV_OK, Some(aperture))
    );

    map_unrecorded(&mut payload, &a_caller(), 0x77);
    assert_eq!(direct.0.unrecorded.load(Ordering::SeqCst), 0x77);
    gone(&link);
}

#[test]
fn a_mapping_goes_whole() {
    let m = system(0x1000_0000, 0x3000);
    assert_eq!(
        MmapContext::from_raw(&decode_mapping(&encode_mapping(Some(&m)))),
        Some(m)
    );
    assert_eq!(decode_mapping(&encode_mapping(None)).valid, 0);
}

/// The kernel's pinned pages, with a count of their unpinning.
fn pinned(va: usize, phys: Vec<u64>) -> UserPages {
    struct Unpinned;
    impl Drop for Unpinned {
        fn drop(&mut self) {
            UNPINNED.fetch_add(1, Ordering::SeqCst);
        }
    }
    UserPages {
        va,
        phys,
        writable: true,
        keep: Box::new(Unpinned),
    }
}

static UNPINNED: AtomicUsize = AtomicUsize::new(0);

/// The process gives a loan back as the gateway call would.
fn give_back_as_server(loan: u64) {
    let _ = give_back(SERVER, loan);
}

/// Pages lent with an escape reach the process's RM with their addresses;
/// they go back (granted, then unpinned) when its RM drops them, whether at
/// once or later, and are not given back for a process that is gone.
#[test]
fn pages_lent_to_a_served_rm_come_back_when_it_lets_them_go() {
    let _g = crate::test_globals::LOCK.lock();
    set_give_back(give_back_as_server);
    let counts = || {
        (
            LENT.load(Ordering::SeqCst),
            GIVEN.load(Ordering::SeqCst),
            UNPINNED.load(Ordering::SeqCst),
        )
    };
    let start = counts();
    let at = |d: (usize, usize, usize)| (start.0 + d.0, start.1 + d.1, start.2 + d.2);
    let direct = Arc::new(Direct(Mirror::default(), AtomicUsize::new(0)));
    let link: Arc<dyn Link> = direct.clone();
    serve(link.clone(), &hello_of(true, &[card(0, Some(0))]), server()).unwrap();

    // Untaken: back by the end of the call.
    let mut payload = [1u8, 2, 3];
    let pages = pinned(0x7000_0000, vec![0x1234_5000, 0x2000_0000]);
    assert_eq!(
        rm_escape_lending(0x2a, &mut payload, &a_caller(), Some(pages)),
        0x2c
    );
    assert_eq!(payload, [3, 2, 1]);
    assert_eq!(
        *direct.0.lent.lock(),
        Some((0x7000_0000, vec![0x1234_5000, 0x2000_0000], true))
    );
    assert_eq!(counts(), at((1, 1, 1)));

    // Taken, and let go later.
    direct.0.keeps.store(true, Ordering::SeqCst);
    let pages = pinned(0x7100_0000, vec![0x3000]);
    assert_eq!(
        rm_escape_lending(0x2a, &mut payload, &a_caller(), Some(pages)),
        0x2c
    );
    assert_eq!(counts(), at((2, 1, 1)), "still the process's");
    assert!(!give_back(SERVER + 1, 2), "only the server gives back");
    drop(direct.0.kept.lock().take());
    assert_eq!(counts(), at((2, 2, 2)));
    assert!(!give_back(SERVER, 2), "once");

    // None lent: a plain escape.
    assert_eq!(
        rm_escape_lending(0x2a, &mut payload, &a_caller(), None),
        0x2b
    );
    // Pages the GPUs cannot be granted.
    let pages = pinned(0x7200_0000, vec![0x3000, 0]);
    assert_eq!(
        rm_escape_lending(0x2a, &mut payload, &a_caller(), Some(pages)),
        NV_ERR_INSUFFICIENT_RESOURCES
    );
    assert_eq!(counts(), at((2, 2, 3)));

    // More than a message holds (cuMemAllocHost of 64 MiB is 16384
    // pages): the rest go ahead of the loan, and the RM gets them all, in
    // order.
    let many: Vec<u64> = (1..=2 * MESSAGE_MAX as u64 / 8 + 5)
        .map(|i| i << 12)
        .collect();
    direct.0.keeps.store(false, Ordering::SeqCst);
    let pages = pinned(0x7200_0000, many.clone());
    assert_eq!(
        rm_escape_lending(0x2a, &mut payload, &a_caller(), Some(pages)),
        0x2c
    );
    assert_eq!(*direct.0.lent.lock(), Some((0x7200_0000, many, true)));
    assert_eq!(counts(), at((3, 3, 4)));
    assert!(AHEAD.lock().is_empty(), "nothing left waiting");

    // Kept when the process goes: the kernel's own pin ends, and the loan
    // is dropped, never given back. That is the safe half, not a leak: a
    // give-back is what takes the pages from the GPUs, and those are still
    // running. What keeps the pages from being anyone else's meanwhile is
    // the lender's (the loader's `lender_for`, and its tests).
    direct.0.keeps.store(true, Ordering::SeqCst);
    let pages = pinned(0x7300_0000, vec![0x4000]);
    rm_escape_lending(0x2a, &mut payload, &a_caller(), Some(pages));
    gone(&link);
    assert_eq!(counts(), at((4, 3, 5)));
    let kept = direct.0.kept.lock().take();
    drop(kept);
    assert_eq!(counts(), at((4, 3, 5)), "nobody to give it back to");
}

/// A loan on the link goes whole, and one that is not is refused.
#[test]
fn a_loan_goes_whole() {
    // The loans `answer` makes here are given back when they drop, through
    // whatever give-back a test set last (`pages_lent_...`'s, to the RM it
    // serves): not while one serves.
    let _g = crate::test_globals::LOCK.lock();
    let rm = Mirror::default();
    let pages = pinned(0x7000_0000, vec![0x1000, 0x5000]);
    let mut msg = encode_caller(&a_caller()).to_vec();
    msg.extend_from_slice(&encode_loan(9, &pages, 0));
    for p in &pages.phys {
        msg.extend_from_slice(&p.to_le_bytes());
    }
    msg.extend_from_slice(&[7, 8]);
    let mut out = Vec::new();
    assert_eq!(answer(&rm, op::RM_ESCAPE_LENDING, 1, &msg, &mut out), Ok(3));
    assert_eq!(out, [8, 7]);
    assert_eq!(
        *rm.lent.lock(),
        Some((0x7000_0000, vec![0x1000, 0x5000], true))
    );
    let short = &msg[..CALLER_LEN + LOAN_LEN + 8];
    assert_eq!(
        answer(&rm, op::RM_ESCAPE_LENDING, 1, short, &mut out),
        Err(EINVAL)
    );
    // One page said to have gone ahead that never came.
    let mut ahead = msg.clone();
    ahead[CALLER_LEN + 24] = 1;
    assert_eq!(
        answer(&rm, op::RM_ESCAPE_LENDING, 1, &ahead, &mut out),
        Err(EINVAL)
    );
    // It comes: the loan takes it first, and the one after it.
    assert_eq!(
        answer(&rm, op::LOAN_PAGES, 9, &0x9000u64.to_le_bytes(), &mut out),
        Ok(0)
    );
    let mut whole = encode_caller(&a_caller()).to_vec();
    whole.extend_from_slice(&encode_loan(9, &pages, 1));
    whole.extend_from_slice(&0x5000u64.to_le_bytes());
    whole.extend_from_slice(&[7, 8]);
    assert_eq!(
        answer(&rm, op::RM_ESCAPE_LENDING, 1, &whole, &mut out),
        Ok(3)
    );
    assert_eq!(
        *rm.lent.lock(),
        Some((0x7000_0000, vec![0x9000, 0x5000], true))
    );
    // More went ahead than the loan says: refused, and forgotten.
    for p in [0x1000u64, 0x2000] {
        answer(&rm, op::LOAN_PAGES, 10, &p.to_le_bytes(), &mut out).unwrap();
    }
    let mut short = encode_caller(&a_caller()).to_vec();
    short.extend_from_slice(&encode_loan(10, &pages, 1));
    short.extend_from_slice(&0x5000u64.to_le_bytes());
    assert_eq!(
        answer(&rm, op::RM_ESCAPE_LENDING, 1, &short, &mut out),
        Err(EINVAL)
    );
    assert!(!AHEAD.lock().contains_key(&10));
    assert_eq!(
        answer(&rm, op::LOAN_PAGES, 11, &[1, 2, 3], &mut out),
        Err(EINVAL)
    );
}

/// A look at the nonstall interrupts goes whole, and a word that is not one
/// is refused; so is an OS event's message that is not one.
#[test]
fn a_nonstall_look_and_an_os_event_go_whole() {
    for poll in [
        NonstallPoll::Serviced(0),
        NonstallPoll::Serviced(u32::MAX),
        NonstallPoll::Busy,
        NonstallPoll::Failed(0x56),
    ] {
        assert_eq!(decode_nonstall(encode_nonstall(poll)), Some(poll));
    }
    assert_eq!(decode_nonstall(1 << 32 | 1), None);
    assert_eq!(decode_nonstall(3 << 32), None);
    let rm = Mirror::default();
    let mut out = Vec::new();
    let msg = encode_os_event(7, 0x1000);
    assert_eq!(answer(&rm, op::ALLOC_OS_EVENT, 9, &msg, &mut out), Ok(0x31));
    assert_eq!(*rm.registered.lock(), Some((7, 0x1000, 9)));
    let mut padded = msg;
    padded[4] = 1;
    assert_eq!(
        answer(&rm, op::ALLOC_OS_EVENT, 9, &padded, &mut out),
        Err(EINVAL)
    );
    assert_eq!(
        answer(&rm, op::FREE_OS_EVENT, 9, &msg[..8], &mut out),
        Err(EINVAL)
    );
    assert_eq!(
        answer(&rm, op::FREE_OS_EVENT, 1 << 40, &msg, &mut out),
        Err(EINVAL)
    );
}

/// What `/dev/nvidia-uvm` asks of a served RM reaches the process's and
/// comes back: its calls, a managed range's pages lent and given back, and
/// a semaphore pool's pages lent to it and held for as long as it has
/// memory of them.
#[test]
fn uvm_reaches_a_served_rm() {
    let _g = crate::test_globals::LOCK.lock();
    set_give_back(give_back_as_server);
    let given = || GIVEN.load(Ordering::SeqCst);
    let direct = Arc::new(Direct(Mirror::default(), AtomicUsize::new(0)));
    let link: Arc<dyn Link> = direct.clone();
    serve(link.clone(), &hello_of(true, &[card(0, Some(0))]), server()).unwrap();
    let c = a_caller();

    assert_eq!(uvm_va_space_device(&c, 0xc1, 0x5c, 0), Ok(0xc1 ^ 0x5c));
    assert_eq!(uvm_va_space_device(&c, 0xc1, 0x5c, 1), Err(0x33));
    let m = ExternalMapping {
        h_client: 1,
        h_device: 2,
        h_va_space: 3,
        h_memory: 4,
        offset: 0x1000,
        base: 0x2_0000_0000,
        length: 0x20_0000,
        read_only: true,
        gpu_caching: GpuCaching::ForceUncached,
        piece: 2 << 20,
    };
    assert_eq!(uvm_map_external(&c, &m), Ok(0x7171));
    assert_eq!(*direct.0.mapped.lock(), Some(m));
    assert_eq!(take_map_failure(), None, "nothing refused");
    // A refused mapping: where it stopped comes back with the refusal.
    let refused = ExternalMapping {
        base: REFUSED_BASE,
        ..m
    };
    assert_eq!(uvm_map_external(&c, &refused), Err(0x1a));
    assert_eq!(take_map_failure(), Some(a_failure(REFUSED_BASE)));
    assert_eq!(take_map_failure(), None, "once");
    let r = SkedRange {
        h_client: 5,
        h_device: 6,
        h_va_space: 7,
        base: 0x3_0000_0000,
        length: 0x1000,
    };
    assert_eq!(uvm_sked_reflected(&c, &r), Ok((6, 7)));
    assert_eq!(
        uvm_p2p_caps(1, 2),
        Ok(P2pCaps {
            read: 1,
            write: 1,
            atomics: 0,
            connectivity: 0x102
        })
    );
    assert_eq!(uvm_p2p_caps(1, 1), Err(0x44));

    // A block of managed memory: its video memory, and every field of its
    // move, with where it ended and the status told apart.
    assert_eq!(uvm_video_memory(&c, 1, 2, 5 << 32), Ok(8));
    assert_eq!(uvm_video_memory(&c, 1, 2, 0), Err(NV_ERR_INVALID_STATE));
    for (raw, moved) in [Moved::Not, Moved::Done, Moved::Busy, Moved::Lost]
        .iter()
        .enumerate()
    {
        let m = BlockMove {
            h_client: 1,
            h_device: 2,
            h_va_space: 3,
            h_virtual: 4,
            virtual_base: 0x7f00_0000_0000,
            base: 0x7f00_0020_0000,
            length: 0x20_0000,
            h_from: 5,
            from_offset: 0x20_0000,
            h_to: raw as u32,
            to_offset: 0x1_0000,
        };
        assert_eq!(uvm_move_block(&c, &m), (*moved, 5));
        assert_eq!(*direct.0.uvm_moved.lock(), Some(m));
    }

    // A managed range's pages: lent, and back when the RM lets them go.
    let before = given();
    let pages = pinned(0x7000_0000, vec![0x5000, 0x9000]);
    assert_eq!(uvm_user_pages(&c, 8, 9, pages, false), Ok(0xa1a1));
    assert_eq!(
        *direct.0.uvm_lent.lock(),
        Some((0x7000_0000, vec![0x5000, 0x9000], 8, false))
    );
    assert_eq!(given(), before + 1, "the Mirror did not keep them");

    // A pool's pages: one block, held by the RM until its memory goes.
    let keep: Arc<dyn core::any::Any + Send + Sync> = Arc::new(7u32);
    let block = Pages {
        phys: 0x10_0000,
        size: 0x3000,
        keep: &keep,
    };
    assert_eq!(uvm_pages(&c, 8, 9, &block, true), Ok(0x9191));
    let held = direct.0.held.lock().as_ref().map(|(p, s, _)| (*p, *s));
    assert_eq!(held, Some((0x10_0000, 0x3000)));
    assert_eq!(given(), before + 1, "held");
    assert_eq!(Arc::strong_count(&keep), 2, "the loan keeps them allocated");
    assert_eq!(uvm_free(&c, 8, 0x9191), NV_OK);
    assert_eq!(*direct.0.uvm_freed.lock(), Some((8, 0x9191)));
    assert_eq!(given(), before + 2, "given back with the memory");
    assert_eq!(Arc::strong_count(&keep), 1);
    let odd = Pages {
        phys: 0x10_0000,
        size: 0x1800,
        keep: &keep,
    };
    assert!(uvm_pages(&c, 8, 9, &odd, true).is_err());
    gone(&link);
}

/// A UVM call's words go whole, and a message that is not one is refused.
#[test]
fn uvm_calls_go_whole() {
    // Lends pages, as `a_loan_goes_whole` does: not while a test serves.
    let _g = crate::test_globals::LOCK.lock();
    for r in [Ok(0), Ok(u32::MAX), Err(0x56)] {
        assert_eq!(decode_result(encode_result(r)), Some(r));
    }
    assert_eq!(decode_result(2 << 32), None);
    let rm = Mirror::default();
    let mut out = Vec::new();
    let mut msg = encode_caller(&a_caller()).to_vec();
    msg.extend_from_slice(&words(&[1, 2, 0, 0]));
    assert_eq!(
        answer(&rm, op::UVM_VA_SPACE_DEVICE, 0, &msg, &mut out),
        Ok(3)
    );
    let n = msg.len();
    msg[n - 1] = 1;
    assert_eq!(
        answer(&rm, op::UVM_VA_SPACE_DEVICE, 0, &msg, &mut out),
        Err(EINVAL)
    );
    let mut bad = encode_caller(&a_caller()).to_vec();
    let mut m = encode_external(&ExternalMapping {
        h_client: 1,
        h_device: 2,
        h_va_space: 3,
        h_memory: 4,
        offset: 0,
        base: 0,
        length: 0,
        read_only: false,
        gpu_caching: GpuCaching::Default,
        piece: 2 << 20,
    });
    let mut no_such_caching = bad.clone();
    m[44] = 3;
    no_such_caching.extend_from_slice(&m);
    assert_eq!(
        answer(&rm, op::UVM_MAP_EXTERNAL, 0, &no_such_caching, &mut out),
        Err(EINVAL),
        "a UvmGpuCachingType past ForceCached"
    );
    m[44] = 0;
    m[40] = 2;
    bad.extend_from_slice(&m);
    assert_eq!(
        answer(&rm, op::UVM_MAP_EXTERNAL, 0, &bad, &mut out),
        Err(EINVAL)
    );
    assert_eq!(
        answer(&rm, op::UVM_FREE, 0, &msg[..CALLER_LEN + 4], &mut out),
        Err(EINVAL)
    );
    // Pool pages that are not one block.
    let pages = pinned(0, vec![0x1000, 0x5000]);
    let mut lent = encode_caller(&a_caller()).to_vec();
    lent.extend_from_slice(&encode_loan(3, &pages, 0));
    for p in &pages.phys {
        lent.extend_from_slice(&p.to_le_bytes());
    }
    lent.extend_from_slice(&words(&[1, 2, 1, 0]));
    assert_eq!(answer(&rm, op::UVM_PAGES, 0, &lent, &mut out), Err(EINVAL));
}

/// A digital stream starting on a served GPU's HDMI function asks the
/// process to enable the audio, and what it says is the kernel's
/// `/proc/gpusnd` line; with nobody serving, nothing is asked.
#[test]
fn the_hdmi_audio_kick_reaches_a_served_rm_and_says_what_it_did() {
    use crate::display::nvidia::{hdmi_audio_status, NvidiaGpu, HDMI_AUDIO_STATUS, NVIDIA_GPUS};
    let _g = crate::test_globals::LOCK.lock();
    let saved = HDMI_AUDIO_STATUS.lock().take();
    assert!(NVIDIA_GPUS.lock().is_empty(), "no GPU of the kernel's own");
    assert_eq!(super::super::kick_served_hdmi_audio(), None);

    let direct = Arc::new(Direct(Mirror::default(), AtomicUsize::new(0)));
    let link: Arc<dyn Link> = direct.clone();
    serve(link.clone(), &hello_of(true, &[card(0, Some(0))]), server()).unwrap();
    NvidiaGpu::kick_hdmi_audio_all();
    assert_eq!(direct.0.kicked.load(Ordering::SeqCst), 1);
    assert_eq!(
        hdmi_audio_status(),
        "[hdmi-audio] served by udrv-nvidia:\n\
         [hdmi-audio] 2d:00.0 [console GPU, drives the monitor]: kick 1\n"
    );
    // The answer is the words, whole.
    let mut out = Vec::new();
    assert_eq!(
        answer(&direct.0, op::KICK_HDMI_AUDIO, 0, &[], &mut out),
        Ok(0)
    );
    assert_eq!(
        out,
        b"[hdmi-audio] 2d:00.0 [console GPU, drives the monitor]: kick 2\n"
    );

    gone(&link);
    assert_eq!(super::super::kick_served_hdmi_audio(), None);
    *HDMI_AUDIO_STATUS.lock() = saved;
}

/// The console GPU the process brings up after it started (`nvidia.console_gpu`)
/// is in the RM's cards from then on: listed with its id and UUID, as
/// `nvidia-smi` needs it. Before, the cards stayed as the first `hello` had
/// them and the console GPU was never seen. The process is asked again only
/// once it may have changed, and a `hello` that names other GPUs is not
/// taken.
#[test]
fn a_gpu_the_process_brings_up_later_is_in_the_cards_from_then_on() {
    let _g = crate::test_globals::LOCK.lock();
    let direct = Arc::new(Direct(Mirror::default(), AtomicUsize::new(0)));
    let link: Arc<dyn Link> = direct.clone();
    let at_start = vec![card(0, None), card(1, Some(0))];
    assert!(serve(link.clone(), &hello_of(true, &at_start), server()).is_ok());
    assert_eq!(cards()[0].gpu_id(), u32::MAX, "the console GPU, cold");

    let up = vec![card(0, Some(1)), card(1, Some(0))];
    *direct.0.hello.lock() = hello_of(true, &up);
    assert_eq!(
        cards()[0].instance,
        None,
        "not asked before it may have changed"
    );
    assert_eq!(direct.0.hellos.load(Ordering::SeqCst), 0);

    cards_may_have_changed();
    let listed = cards();
    assert_eq!(listed[0].instance, Some(1));
    assert_eq!(listed[0].gpu_id(), 0x2d00, "the process's RM's id");
    assert_eq!(listed[0].uuid(), Some([2; GPU_UUID_LEN]));
    assert_eq!(listed[1].gpu_id(), 0x2d01);
    assert_eq!(direct.0.hellos.load(Ordering::SeqCst), 1, "asked once");

    // Other GPUs than the first hello named: kept as they were.
    *direct.0.hello.lock() = hello_of(true, &[card(0, Some(1))]);
    cards_may_have_changed();
    assert_eq!(cards().len(), 2);
    assert_eq!(cards()[0].instance, Some(1));
    gone(&link);
}

/// A word of a message is little-endian, and a 64-bit one is its low half
/// first: both ends read the same bytes, and the kernel's reader is these
/// two functions alone.
#[test]
fn a_word_of_a_message_is_read_little_endian_and_its_low_half_first() {
    let b = [0x78, 0x56, 0x34, 0x12, 0xef, 0xcd, 0xab, 0x89, 0xff];
    assert_eq!(u32_at(&b, 0), 0x1234_5678);
    assert_eq!(u32_at(&b, 4), 0x89ab_cdef);
    assert_eq!(u64_at(&b, 0), 0x89ab_cdef_1234_5678);
    // Any offset, not only a multiple of four.
    assert_eq!(u32_at(&b, 1), 0xef12_3456);
    assert_eq!(u32_at(&b, 5), 0xff89_abcd);
}

/// The fifty-six bytes of an `ExternalMapping` on the link, handle by
/// handle: the process's RM passes them to `nvUvmInterfaceMapExternal`,
/// and a client, a device and a VA space are all `u32` -- two of them
/// swapped would be a mapping the RM refuses for no reason the kernel can
/// see, so the bytes are pinned here and not only the round trip.
#[test]
fn the_bytes_of_an_external_mapping_say_which_handle_is_which() {
    let m = ExternalMapping {
        h_client: 0x1111_2222,
        h_device: 0x3333_4444,
        h_va_space: 0x5555_6666,
        h_memory: 0x7777_8888,
        offset: 0x0102_0304_0506_0708,
        base: 0x1122_3344_5566_7788,
        length: 0xdead_beef,
        read_only: true,
        gpu_caching: GpuCaching::ForceCached,
        piece: 2 << 20,
    };
    let b = encode_external(&m);
    assert_eq!(b.len(), EXTERNAL_LEN);
    assert_eq!(
        b,
        [
            0x22, 0x22, 0x11, 0x11, // h_client
            0x44, 0x44, 0x33, 0x33, // h_device
            0x66, 0x66, 0x55, 0x55, // h_va_space
            0x88, 0x88, 0x77, 0x77, // h_memory
            0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // offset
            0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, // base
            0xef, 0xbe, 0xad, 0xde, 0x00, 0x00, 0x00, 0x00, // length
            0x01, 0x00, 0x00, 0x00, // read_only
            0x02, 0x00, 0x00, 0x00, // gpu_caching
            0x00, 0x00, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, // piece
        ]
    );
    assert_eq!(decode_external(&b), Some(m));
    // A message of any other length is not one.
    assert_eq!(decode_external(&b[..EXTERNAL_LEN - 1]), None);
    let mut longer = b.clone();
    longer.push(0);
    assert_eq!(decode_external(&longer), None);
    // The two fields that are not free: a flag is 0 or 1, and the caching
    // is one of the three `UvmGpuCachingType`s.
    for bad in [2u8, 0xff] {
        let mut odd = b.clone();
        odd[40] = bad;
        assert_eq!(decode_external(&odd), None, "read_only {}", bad);
    }
    for bad in [3u8, 0xff] {
        let mut odd = b.clone();
        odd[44] = bad;
        assert_eq!(decode_external(&odd), None, "caching {}", bad);
    }
    for (raw, caching) in [
        (0u8, GpuCaching::Default),
        (1, GpuCaching::ForceUncached),
        (2, GpuCaching::ForceCached),
    ] {
        let mut one = b.clone();
        one[44] = raw;
        assert_eq!(decode_external(&one).unwrap().gpu_caching, caching);
    }
}

/// A `SkedRange` is three handles, a word that must be zero, and the span:
/// the reserved word keeps the two `u64` aligned on both sides of the
/// link, and a message that fills it is not one.
#[test]
fn a_sked_range_is_three_handles_a_reserved_word_and_a_span() {
    let r = SkedRange {
        h_client: 0xaabb_ccdd,
        h_device: 0x0011_2233,
        h_va_space: 0x4455_6677,
        base: 0x0000_1000_0000_0000,
        length: 0x0010_0000,
    };
    let b = encode_sked(&r);
    assert_eq!(b.len(), SKED_LEN);
    assert_eq!(
        b,
        [
            0xdd, 0xcc, 0xbb, 0xaa, // h_client
            0x33, 0x22, 0x11, 0x00, // h_device
            0x77, 0x66, 0x55, 0x44, // h_va_space
            0x00, 0x00, 0x00, 0x00, // reserved
            0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, // base
            0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, // length
        ]
    );
    assert_eq!(decode_sked(&b), Some(r));
    for at in 12..16usize {
        let mut odd = b.clone();
        odd[at] = 1;
        assert_eq!(decode_sked(&odd), None, "byte {} of the reserved word", at);
    }
    assert_eq!(decode_sked(&b[..SKED_LEN - 1]), None);
    let mut longer = b.clone();
    longer.push(0);
    assert_eq!(decode_sked(&longer), None);
}

/// The peer-to-peer capabilities are three bytes, a byte at zero and the
/// connectivity: read, write and atomics are each one byte, so two of them
/// swapped reads as a GPU pair that can do what it cannot.
#[test]
fn the_p2p_caps_are_three_bytes_a_pad_and_the_connectivity() {
    let c = P2pCaps {
        read: 1,
        write: 2,
        atomics: 3,
        connectivity: 0x0a0b_0c0d,
    };
    let b = encode_caps(&c);
    assert_eq!(b, [0x01, 0x02, 0x03, 0x00, 0x0d, 0x0c, 0x0b, 0x0a]);
    assert_eq!(decode_caps(&b), c);
    // The byte the encoder leaves at zero says nothing either way.
    let mut padded = b;
    padded[3] = 0xff;
    assert_eq!(decode_caps(&padded), c);
}

/// What the RM said of a mapping it refused: its four words, then its nine
/// addresses in the order the struct has them. Two addresses swapped would
/// print a `/proc` line blaming the wrong range.
#[test]
fn a_map_failures_bytes_are_its_four_words_then_its_nine_addresses() {
    let f = MapFailure {
        stage: 0x0000_0007,
        status: 0x0000_0056,
        small_pages: 0x0000_0001,
        ranges: 0x0000_0002,
        base: 0x11,
        length: 0x22,
        offset: 0x33,
        va_start: 0x44,
        va_limit: 0x55,
        internal_start: 0x66,
        internal_limit: 0x77,
        server_start: 0x88,
        server_limit: 0x99,
    };
    let b = encode_failure(&f);
    assert_eq!(b.len(), FAILURE_LEN);
    assert_eq!(
        b[..16],
        [
            0x07, 0x00, 0x00, 0x00, // stage
            0x56, 0x00, 0x00, 0x00, // status
            0x01, 0x00, 0x00, 0x00, // small_pages
            0x02, 0x00, 0x00, 0x00, // ranges
        ]
    );
    // Each address is eight little-endian bytes, in the struct's order.
    for (i, want) in [0x11u64, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99]
        .iter()
        .enumerate()
    {
        let at = 16 + 8 * i;
        assert_eq!(&b[at..at + 8], &want.to_le_bytes(), "address {}", i);
    }
    assert_eq!(decode_failure(&b), Some(f));
    assert_eq!(decode_failure(&b[..FAILURE_LEN - 1]), None);
}

/// An OS event's message is the client, four bytes at zero and the open:
/// the open is the `u64` the kernel matches the queue by, so a message
/// that fills the gap is not one.
#[test]
fn an_os_event_message_is_the_client_four_zero_bytes_and_the_open() {
    let b = encode_os_event(0x1234_5678, 0x7fff_dead_0000);
    assert_eq!(
        b,
        [
            0x78, 0x56, 0x34, 0x12, // client
            0x00, 0x00, 0x00, 0x00, // reserved
            0x00, 0x00, 0xad, 0xde, 0xff, 0x7f, 0x00, 0x00, // os_info
        ]
    );
    assert_eq!(decode_os_event(&b), Some((0x1234_5678, 0x7fff_dead_0000)));
    for at in 4..8usize {
        let mut odd = b;
        odd[at] = 1;
        assert_eq!(decode_os_event(&odd), None, "byte {} of the gap", at);
    }
    assert_eq!(decode_os_event(&b[..OS_EVENT_LEN - 1]), None);
    assert_eq!(decode_os_event(&[0u8; OS_EVENT_LEN + 1]), None);
    assert_eq!(decode_os_event(&[0u8; OS_EVENT_LEN]), Some((0, 0)));
}

/// The tail of a lent-pages message: the client, the device and whether
/// the GPU caches them, with a word at zero after them.
#[test]
fn the_tail_of_a_lent_pages_message_is_the_client_the_device_and_the_caching() {
    let mut b = words(&[0x1111_2222, 0x3333_4444, 1, 0]);
    assert_eq!(
        b,
        [
            0x22, 0x22, 0x11, 0x11, 0x44, 0x44, 0x33, 0x33, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00
        ]
    );
    assert_eq!(
        decode_pages_tail(&b),
        Some((0x1111_2222, 0x3333_4444, true))
    );
    b[8] = 0;
    assert_eq!(
        decode_pages_tail(&b),
        Some((0x1111_2222, 0x3333_4444, false))
    );
    // The caching is a flag, not a number.
    b[8] = 2;
    assert_eq!(decode_pages_tail(&b), None);
    b[8] = 1;
    // The word at the end is not the driver's to fill.
    for at in 12..16usize {
        let mut odd = b.clone();
        odd[at] = 1;
        assert_eq!(decode_pages_tail(&odd), None, "byte {}", at);
    }
    assert_eq!(decode_pages_tail(&b[..15]), None);
    let mut longer = b.clone();
    longer.push(0);
    assert_eq!(decode_pages_tail(&longer), None);
}

/// A loan's head: its id, the user address of its first page, whether it
/// is writable, how many pages it has and how many of them were sent
/// ahead. The count and the flag are `u32` side by side, and the pages
/// that follow are counted off the difference, so the two must not swap.
#[test]
fn a_loans_head_says_its_id_its_address_and_how_many_pages_went_ahead() {
    // The pages this decodes come back to whoever is serving when they are
    // dropped, as `a_loan_goes_whole` does: not while another test serves.
    let _g = crate::test_globals::LOCK.lock();
    let pages = pinned(0x7f00_1000, vec![0x1000, 0x2000, 0x3000]);
    let b = encode_loan(0x0102_0304_0506_0708, &pages, 1);
    assert_eq!(b.len(), LOAN_LEN);
    assert_eq!(
        b,
        [
            0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // id
            0x00, 0x10, 0x00, 0x7f, 0x00, 0x00, 0x00, 0x00, // va
            0x01, 0x00, 0x00, 0x00, // writable
            0x03, 0x00, 0x00, 0x00, // pages
            0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // ahead
        ]
    );
    // Read back with none sent ahead: the three addresses follow the head.
    let whole = encode_loan(7, &pages, 0);
    let mut msg = whole.to_vec();
    for p in &pages.phys {
        msg.extend_from_slice(&p.to_le_bytes());
    }
    msg.extend_from_slice(b"after");
    let (back, rest) = decode_loan(&msg).unwrap();
    assert_eq!((back.va, back.writable), (0x7f00_1000, true));
    assert_eq!(back.phys, [0x1000, 0x2000, 0x3000]);
    assert_eq!(rest, b"after");
    // A head that says more pages than the message carries, and one whose
    // flag is neither 0 nor 1.
    assert!(decode_loan(&msg[..LOAN_LEN + 16]).is_none());
    assert!(decode_loan(&whole[..LOAN_LEN - 1]).is_none());
    let mut odd = msg.clone();
    odd[16] = 2;
    assert!(decode_loan(&odd).is_none(), "a flag that is 2");
    // More sent ahead than the loan has pages at all.
    let mut backwards = encode_loan(9, &pages, 4).to_vec();
    backwards.extend_from_slice(&0u64.to_le_bytes());
    assert!(decode_loan(&backwards).is_none(), "ahead past the count");
}

/// Pages sent ahead of their loan are whole addresses: a message of no
/// pages, or one cut in the middle of an address, is refused before any
/// of it is kept.
#[test]
fn pages_sent_ahead_of_their_loan_are_whole_addresses() {
    assert_eq!(pages_ahead(u64::MAX, &[]), Err(EINVAL));
    assert_eq!(pages_ahead(u64::MAX, &[0; 7]), Err(EINVAL));
    assert_eq!(pages_ahead(u64::MAX, &[0; 9]), Err(EINVAL));
    assert_eq!(pages_ahead(u64::MAX, &[0; 15]), Err(EINVAL));
}
