use super::*;
use core::sync::atomic::AtomicBool;

/// A keeper of one object, which brings a page back by writing its number
/// in it, and counts what it is asked.
#[derive(Default)]
struct Fake {
    pages: Mutex<Option<Arc<VmObject>>>,
    away: Mutex<Vec<usize>>,
    pins: AtomicUsize,
    /// What cannot be brought back.
    stuck: AtomicBool,
}

impl Keeper for Fake {
    fn any_away(&self) -> bool {
        !self.away.lock().is_empty()
    }

    fn at_home(&self, first: usize, end: usize, then: &mut dyn FnMut() -> ZxResult) -> ZxResult {
        let mut away = self.away.lock();
        let pages = self.pages.lock().clone().unwrap();
        for page in away.iter().filter(|&&p| (first..end).contains(&p)) {
            if self.stuck.load(Ordering::SeqCst) {
                return Err(ZxError::IO);
            }
            pages.write(page * PAGE_SIZE, &[*page as u8 + 1; 4])?;
        }
        away.retain(|p| !(first..end).contains(p));
        then()
    }

    fn pinned(&self) {
        self.pins.fetch_add(1, Ordering::SeqCst);
    }

    fn unpinned(&self) {
        self.pins.fetch_sub(1, Ordering::SeqCst);
    }
}

const PAGES: usize = 4;

/// Four committed pages, the object to map and its keeper.
fn watched() -> (Arc<VmObject>, Arc<Watched>, Arc<Fake>) {
    let pages = VmObject::new_paged(PAGES);
    pages.commit(0, PAGES * PAGE_SIZE).unwrap();
    let keeper = Arc::new(Fake::default());
    *keeper.pages.lock() = Some(pages.clone());
    let (object, watched) = VmObject::new_watched(pages, keeper.clone());
    (object, watched, keeper)
}

fn first_byte(object: &VmObject, page: usize) -> ZxResult<u8> {
    let mut byte = [0u8];
    object.read(page * PAGE_SIZE, &mut byte)?;
    Ok(byte[0])
}

/// A page away is in no page table, and the touch that faults on it finds
/// its bytes back; a page that stayed keeps its mapping.
#[test]
fn a_touch_brings_a_hidden_page_back() {
    let (object, watched, keeper) = watched();
    let vmar = VmAddressRegion::new_root_zircon();
    let rw = MMUFlags::READ | MMUFlags::WRITE;
    let base = vmar
        .map(None, object.clone(), 0, PAGES * PAGE_SIZE, rw)
        .unwrap();
    for page in 0..PAGES {
        vmar.handle_page_fault(base + page * PAGE_SIZE, rw).unwrap();
    }
    let mapping = vmar.find_mapping(base).unwrap();
    let mapped = |page: usize| mapping.query_vaddr(base + page * PAGE_SIZE).is_ok();
    assert!((0..PAGES).all(mapped));

    keeper.away.lock().push(1);
    watched.hide(1, 1);
    assert_eq!([0, 1, 2, 3].map(mapped), [true, false, true, true]);
    // What a fork maps of it is nothing: it cannot tell which are away.
    assert_eq!(object.committed_paddr(1), None);

    vmar.handle_page_fault(base + PAGE_SIZE, MMUFlags::WRITE)
        .unwrap();
    assert!(mapped(1));
    assert!(!keeper.any_away());
    assert_eq!(first_byte(&object, 1), Ok(2));
    assert_eq!(first_byte(&object, 0), Ok(0));
}

/// The kernel's own reads and writes bring the bytes too, and only those
/// they touch.
#[test]
fn a_read_or_a_write_by_the_kernel_brings_what_it_touches() {
    let (object, _watched, keeper) = watched();
    keeper.away.lock().extend([0, 1, 2]);
    assert_eq!(first_byte(&object, 0), Ok(1));
    assert_eq!(*keeper.away.lock(), [1, 2]);
    // Across a page boundary, and it lands on what came back.
    object.write(2 * PAGE_SIZE - 1, &[7, 8]).unwrap();
    assert!(!keeper.any_away());
    let mut bytes = [0u8; 2];
    object.read(2 * PAGE_SIZE, &mut bytes).unwrap();
    assert_eq!(bytes, [8, 3]);
}

/// Bytes that do not come back are an error, never the old ones.
#[test]
fn bytes_that_do_not_come_back_are_an_error() {
    let (object, _watched, keeper) = watched();
    keeper.away.lock().push(3);
    keeper.stuck.store(true, Ordering::SeqCst);
    assert_eq!(first_byte(&object, 3), Err(ZxError::IO));
    assert_eq!(object.commit_page(3, MMUFlags::READ), Err(ZxError::IO));
    assert_eq!(object.pin(3 * PAGE_SIZE, PAGE_SIZE), Err(ZxError::IO));
    assert_eq!(first_byte(&object, 2), Ok(0));
}

/// A fault that took the page before it was hidden does not map it after:
/// hiding moves the generation the fault checks.
#[test]
fn hiding_moves_the_generation_a_fault_checks() {
    let (object, watched, _keeper) = watched();
    let before = object.decommit_snapshot();
    assert!(object.decommit_seq_intact(before));
    watched.hide(0, PAGES);
    assert!(!object.decommit_seq_intact(before));
    assert!(object.decommit_seq_intact(object.decommit_snapshot()));
}

/// Whoever pins the pages for a device has them home, and the keeper told
/// until they are let go. Mapping them all at once does not wait for the
/// keeper with the mapping's lock held.
#[test]
fn pins_are_told_and_an_eager_map_does_not_wait() {
    let (object, _watched, keeper) = watched();
    keeper.away.lock().push(0);
    let eager = object.commit_pages_with(&mut |commit| commit(0, MMUFlags::READ).map(|_| ()));
    assert_eq!(eager, Err(ZxError::BAD_STATE));
    object.pin(0, PAGE_SIZE).unwrap();
    assert!(!keeper.any_away());
    assert_eq!(keeper.pins.load(Ordering::SeqCst), 1);
    object.unpin(0, PAGE_SIZE).unwrap();
    assert_eq!(keeper.pins.load(Ordering::SeqCst), 0);
    let eager = object.commit_pages_with(&mut |commit| commit(0, MMUFlags::READ).map(|_| ()));
    assert_eq!(eager, Ok(()));
}
