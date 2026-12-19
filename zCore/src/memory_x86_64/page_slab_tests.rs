use super::*;
use alloc::alloc::{alloc, dealloc, Layout};
use alloc::vec::Vec;

fn page_layout() -> Layout {
    Layout::from_size_align(PAGE, PAGE).unwrap()
}

/// Pages handed out and given back, for the class under test.
struct Pages {
    out: Vec<usize>,
    released: Vec<usize>,
}

impl Pages {
    fn new() -> Self {
        Pages {
            out: Vec::new(),
            released: Vec::new(),
        }
    }
    fn take(&mut self) -> Option<usize> {
        let p = unsafe { alloc(page_layout()) } as usize;
        self.out.push(p);
        Some(p)
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        for &p in &self.out {
            unsafe { dealloc(p as *mut u8, page_layout()) };
        }
    }
}

#[test]
fn the_classes_are_the_buddys_rounding_up_to_512() {
    assert_eq!(class_of(1, 1), Some(0));
    assert_eq!(class_of(16, 8), Some(0));
    assert_eq!(class_of(17, 8), Some(1));
    assert_eq!(class_of(336, 8), Some(5)); // a VmMapping
    assert_eq!(class_of(512, 8), Some(5));
    assert_eq!(class_of(513, 8), None);
    assert_eq!(class_of(8, 64), Some(2), "the alignment rounds up too");
    assert_eq!(class_of(8, 1024), None);
    assert_eq!(class_size(5), 512);
    assert_eq!(per_page(0), 252);
    assert_eq!(per_page(5), 7);
}

#[test]
fn objects_are_distinct_aligned_and_inside_their_page() {
    let mut pages = Pages::new();
    let mut c = Class::with_keep(1);
    for i in 0..CLASSES {
        let mut seen = Vec::new();
        for _ in 0..per_page(i) * 3 {
            let o = unsafe { c.alloc(i, || pages.take()) }.unwrap();
            assert_eq!(o % class_size(i), 0);
            let page = o & !(PAGE - 1);
            assert!(
                o + class_size(i) <= page + PAGE - HDR,
                "an object over the header"
            );
            assert!(!seen.contains(&o));
            seen.push(o);
        }
        for o in seen {
            unsafe { c.free(i, o, |p| pages.released.push(p)) }.unwrap();
        }
        c = Class::with_keep(1);
    }
}

#[test]
fn a_full_page_takes_a_new_one_and_an_emptied_page_goes_back() {
    let mut pages = Pages::new();
    let mut c = Class::with_keep(1);
    let i = 5;
    let objs: Vec<usize> = (0..per_page(i) * 2)
        .map(|_| unsafe { c.alloc(i, || pages.take()) }.unwrap())
        .collect();
    assert_eq!((c.pages, pages.out.len()), (2, 2));
    for &o in &objs {
        unsafe { c.free(i, o, |p| pages.released.push(p)) }.unwrap();
    }
    // One empty page kept, the other back to the frame allocator.
    assert_eq!(c.pages, 1);
    assert_eq!(pages.released.len(), 1);
    // The kept page serves the next allocation without a new page.
    unsafe { c.alloc(i, || panic!("took a page with one kept")) }.unwrap();
}

#[test]
fn a_freed_object_is_reused_first() {
    let mut pages = Pages::new();
    let mut c = Class::with_keep(1);
    let a = unsafe { c.alloc(2, || pages.take()) }.unwrap();
    let _b = unsafe { c.alloc(2, || pages.take()) }.unwrap();
    unsafe { c.free(2, a, |_| panic!("released a page in use")) }.unwrap();
    assert_eq!(unsafe { c.alloc(2, || pages.take()) }, Some(a));
}

#[test]
fn bad_frees_are_refused_and_change_nothing() {
    let mut pages = Pages::new();
    let mut c = Class::with_keep(1);
    let a = unsafe { c.alloc(3, || pages.take()) }.unwrap();
    let no = |_| panic!("released");
    assert_eq!(unsafe { c.free(4, a, no) }, Err(Fault::WrongClass));
    assert_eq!(unsafe { c.free(3, a + 8, no) }, Err(Fault::Misaligned));
    assert_eq!(
        unsafe { c.free(3, a + PAGE - HDR, no) },
        Err(Fault::Misaligned)
    );
    unsafe { c.free(3, a, |_| {}) }.unwrap();
    assert_eq!(unsafe { c.free(3, a, no) }, Err(Fault::DoubleFree));
    let plain = pages.take().unwrap();
    unsafe { core::ptr::write_bytes(plain as *mut u8, 0, PAGE) };
    assert_eq!(unsafe { c.free(3, plain, no) }, Err(Fault::NotSlab));
}

#[test]
fn a_page_in_the_middle_of_the_list_unlinks_cleanly() {
    let mut pages = Pages::new();
    let mut c = Class::with_keep(1);
    let i = 5;
    let n = per_page(i);
    // Three full pages.
    let objs: Vec<usize> = (0..n * 3)
        .map(|_| unsafe { c.alloc(i, || pages.take()) }.unwrap())
        .collect();
    // One object back from each: three partial pages, listed 3, 2, 1.
    for p in 0..3 {
        unsafe { c.free(i, objs[p * n], |_| panic!()) }.unwrap();
    }
    // Empty the middle one (page 2): the first emptied page is kept.
    for o in &objs[n + 1..2 * n] {
        unsafe { c.free(i, *o, |_| panic!("the first empty page is kept")) }.unwrap();
    }
    // Empty page 1: it goes back, and the list stays walkable.
    let mut released = Vec::new();
    for o in &objs[1..n] {
        unsafe { c.free(i, *o, |p| released.push(p)) }.unwrap();
    }
    assert_eq!(released, [objs[0] & !(PAGE - 1)]);
    // Every remaining free object is still served, then a new page.
    let mut again = 0;
    let before = pages.out.len();
    while pages.out.len() == before {
        unsafe { c.alloc(i, || pages.take()) }.unwrap();
        again += 1;
    }
    assert_eq!(
        again,
        1 + n + 1,
        "page 3's one free object, the kept page, then a new page"
    );
}

#[test]
fn the_bitmap_sets_tests_and_clears_and_ignores_frames_past_its_end() {
    let b = Owned::new();
    assert!(!b.test(5), "nothing is a slab page before the words are in");
    b.set(5);
    assert!(!b.test(5));
    let words: &'static [AtomicU64] = Vec::leak((0..2).map(|_| AtomicU64::new(0)).collect());
    assert!(b.install(words));
    assert!(!b.install(words), "installed once");
    assert_eq!(b.frames(), 128);
    b.set(5);
    b.set(127);
    b.set(500);
    assert!(b.test(5) && b.test(127) && !b.test(6) && !b.test(500));
    b.clear(5);
    assert!(!b.test(5));
}

#[test]
fn a_nearly_empty_page_goes_to_the_back_and_is_filled_last() {
    let mut pages = Pages::new();
    let mut c = Class::with_keep(1);
    let i = 3; // 128 B, 31 a page
    let n = per_page(i);
    let objs: Vec<usize> = (0..n * 2)
        .map(|_| unsafe { c.alloc(i, || pages.take()) }.unwrap())
        .collect();
    let (first, second) = (objs[0] & !(PAGE - 1), objs[n] & !(PAGE - 1));
    // The first page down to a quarter, the second only one object back.
    for o in &objs[..n - n / 4] {
        unsafe { c.free(i, *o, |_| panic!()) }.unwrap();
    }
    unsafe { c.free(i, objs[n], |_| panic!()) }.unwrap();
    // The next allocation lands on the fuller page, not the draining one.
    let next = unsafe { c.alloc(i, || pages.take()) }.unwrap();
    assert_eq!(next & !(PAGE - 1), second);
    // And the draining page still empties and goes back.
    let mut released = Vec::new();
    for o in &objs[n - n / 4..n] {
        unsafe { c.free(i, *o, |p| released.push(p)) }.unwrap();
    }
    assert!(released.is_empty(), "the first empty page is kept");
    assert_eq!(c.pages, 2);
    let _ = first;
}

#[test]
fn a_class_keeps_up_to_its_empty_pages_for_the_next_burst() {
    let mut pages = Pages::new();
    let mut c = Class::with_keep(3);
    let i = 5;
    let objs: Vec<usize> = (0..per_page(i) * 5)
        .map(|_| unsafe { c.alloc(i, || pages.take()) }.unwrap())
        .collect();
    let mut released = 0;
    for &o in &objs {
        unsafe { c.free(i, o, |_| released += 1) }.unwrap();
    }
    assert_eq!((c.pages, released), (3, 2));
    // The next burst of three pages' worth takes no frame.
    for _ in 0..per_page(i) * 3 {
        unsafe { c.alloc(i, || panic!("took a frame with pages kept")) }.unwrap();
    }
}

#[test]
fn only_an_object_start_of_the_right_class_is_an_object() {
    let mut pages = Pages::new();
    let mut c = Class::with_keep(1);
    let o = unsafe { c.alloc(2, || pages.take()) }.unwrap();
    let page = o & !(PAGE - 1);
    unsafe {
        assert!(is_object(o, 2));
        assert!(!is_object(o, 3), "another class");
        assert!(!is_object(o + 8, 2), "inside an object");
        assert!(!is_object(page + 64, 2), "free in its page, not out");
        assert_eq!(object(page + 64, 2), Object::Free);
        assert!(
            !is_object(page + 64 * per_page(2), 2),
            "the header end of the page"
        );
        assert!(!is_object(o, CLASSES), "no such class");
    }
}

/// The free objects of `page`, by its bitmap, and its count of objects out.
fn state(page: usize) -> (Vec<u64>, u16) {
    let h = header(page);
    unsafe {
        (
            (*h).free
                .iter()
                .map(|w| w.load(Ordering::Relaxed))
                .collect(),
            (*h).inuse,
        )
    }
}

#[test]
fn a_double_free_with_another_object_out_is_refused_and_changes_nothing() {
    // Every class: two objects on one page, the first freed twice.
    for i in 0..CLASSES {
        let mut pages = Pages::new();
        let mut c = Class::with_keep(0);
        let a = unsafe { c.alloc(i, || pages.take()) }.unwrap();
        let b = unsafe { c.alloc(i, || pages.take()) }.unwrap();
        let page = a & !(PAGE - 1);
        assert_eq!(b & !(PAGE - 1), page);
        unsafe { c.free(i, a, |_| panic!("class {i}: page with b out")) }.unwrap();
        let before = state(page);
        assert_eq!(before.1, 1);
        assert_eq!(
            unsafe { c.free(i, a, |_| panic!("class {i}: released on a double free")) },
            Err(Fault::DoubleFree),
            "class {i}"
        );
        assert_eq!(
            state(page),
            before,
            "class {i}: the refusal changed the page"
        );
        assert_eq!(unsafe { object(a, i) }, Object::Free);
        assert_eq!(unsafe { object(b, i) }, Object::Out);
        // a comes back once, then the next object: never a twice.
        let a2 = unsafe { c.alloc(i, || pages.take()) }.unwrap();
        let n2 = unsafe { c.alloc(i, || pages.take()) }.unwrap();
        assert_eq!(a2, a, "class {i}");
        assert!(n2 != a && n2 != b, "class {i}: handed out twice");
        // b is still out: freeing a2 and n2 leaves the page held.
        unsafe { c.free(i, a2, |_| panic!("class {i}")) }.unwrap();
        unsafe { c.free(i, n2, |_| panic!("class {i}")) }.unwrap();
        assert_eq!(state(page).1, 1);
        let mut released = Vec::new();
        unsafe { c.free(i, b, |p| released.push(p)) }.unwrap();
        assert_eq!(released, [page], "class {i}: back only once empty");
    }
}

#[test]
fn a_double_free_among_many_live_objects_leaves_the_rest_intact() {
    let mut pages = Pages::new();
    let mut c = Class::with_keep(1);
    let i = 0; // 16 B: 252 a page, four words of bitmap
    let n = per_page(i);
    let objs: Vec<usize> = (0..n)
        .map(|_| unsafe { c.alloc(i, || pages.take()) }.unwrap())
        .collect();
    let page = objs[0] & !(PAGE - 1);
    assert_eq!(pages.out.len(), 1);
    // Every other object back; each refused a second time.
    for o in objs.iter().step_by(2) {
        unsafe { c.free(i, *o, |_| panic!()) }.unwrap();
    }
    let before = state(page);
    for o in objs.iter().step_by(2) {
        assert_eq!(
            unsafe { c.free(i, *o, |_| panic!()) },
            Err(Fault::DoubleFree)
        );
    }
    assert_eq!(state(page), before);
    assert_eq!(before.1 as usize, n / 2);
    // The freed ones come back, each once, then a new page.
    let mut again: Vec<usize> = (0..n / 2)
        .map(|_| unsafe { c.alloc(i, || panic!("a new page with objects free")) }.unwrap())
        .collect();
    again.sort();
    let mut want: Vec<usize> = objs.iter().step_by(2).copied().collect();
    want.sort();
    assert_eq!(again, want);
    let next = unsafe { c.alloc(i, || pages.take()) }.unwrap();
    assert_ne!(next & !(PAGE - 1), page);
}

#[test]
fn a_free_object_reads_as_free_and_a_cleared_page_as_none() {
    let mut pages = Pages::new();
    let mut c = Class::with_keep(0);
    let a = unsafe { c.alloc(1, || pages.take()) }.unwrap();
    let page = a & !(PAGE - 1);
    unsafe {
        assert_eq!(object(a, 1), Object::Out);
        assert_eq!(object(a + 32, 1), Object::Free, "never handed out");
        assert_eq!(object(a + 8, 1), Object::Not);
    }
    let mut released = Vec::new();
    unsafe { c.free(1, a, |p| released.push(p)) }.unwrap();
    assert_eq!(released, [page]);
    // Its magic is cleared: a stale free of it is no object's.
    unsafe {
        assert_eq!(object(a, 1), Object::Not);
        assert_eq!(c.free(1, a, |_| panic!()), Err(Fault::NotSlab));
    }
}

#[test]
fn nothing_is_written_into_free_objects() {
    // A write through a stale pointer into a free object cannot send the
    // next allocation anywhere: the page keeps nothing there.
    let mut pages = Pages::new();
    let mut c = Class::with_keep(1);
    let i = 2;
    let a = unsafe { c.alloc(i, || pages.take()) }.unwrap();
    let _b = unsafe { c.alloc(i, || pages.take()) }.unwrap();
    unsafe { c.free(i, a, |_| panic!()) }.unwrap();
    unsafe { core::ptr::write_bytes(a as *mut u8, 0xa5, class_size(i)) };
    let got = unsafe { c.alloc(i, || pages.take()) }.unwrap();
    assert_eq!(got, a);
    let next = unsafe { c.alloc(i, || pages.take()) }.unwrap();
    assert_eq!(next, a + 2 * class_size(i));
}

#[test]
fn thousands_of_allocations_and_frees_never_hand_out_an_object_twice() {
    // A small xorshift, so the run is the same every time.
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut rnd = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for i in 0..CLASSES {
        let mut pages = Pages::new();
        let mut c = Class::with_keep(2);
        let mut live: Vec<usize> = Vec::new();
        let mut set = std::collections::BTreeSet::new();
        for _ in 0..20_000 {
            if live.is_empty() || rnd() % 3 != 0 {
                let o = unsafe { c.alloc(i, || pages.take()) }.unwrap();
                assert!(set.insert(o), "class {i}: {o:#x} handed out twice");
                live.push(o);
            } else {
                let k = (rnd() as usize) % live.len();
                let o = live.swap_remove(k);
                set.remove(&o);
                unsafe { c.free(i, o, |p| pages.released.push(p)) }.unwrap();
                if rnd() % 8 == 0 {
                    // A double free now and then: refused, no harm. Only
                    // when its page is still held (a page given back is
                    // the caller's memory again).
                    let page = o & !(PAGE - 1);
                    if !pages.released.contains(&page) {
                        assert_eq!(
                            unsafe { c.free(i, o, |_| panic!()) },
                            Err(Fault::DoubleFree)
                        );
                    }
                }
            }
        }
        // Every live object still reads as out; each page's count adds up.
        let mut by_page = std::collections::BTreeMap::new();
        for &o in &live {
            assert_eq!(unsafe { object(o, i) }, Object::Out);
            *by_page.entry(o & !(PAGE - 1)).or_insert(0u16) += 1;
        }
        for (&page, &n) in &by_page {
            assert_eq!(state(page).1, n, "class {i}");
        }
        for o in live {
            unsafe { c.free(i, o, |p| pages.released.push(p)) }.unwrap();
        }
        assert!(c.pages <= 2, "class {i}: {} pages held empty", c.pages);
    }
}

#[test]
fn parked_pages_wait_counted_until_taken_and_each_comes_back_once() {
    let mut pages = Pages::new();
    let parked = Parked::new();
    assert!(!parked.any());
    let ps: Vec<usize> = (0..5).map(|_| pages.take().unwrap()).collect();
    for &p in &ps {
        unsafe { parked.push(p) };
    }
    assert!(parked.any());
    assert_eq!(parked.count(), 5);
    let mut back = Vec::new();
    parked.take_all(|p| back.push(p));
    back.sort();
    let mut want = ps.clone();
    want.sort();
    assert_eq!(back, want);
    assert_eq!(parked.count(), 0);
    assert!(!parked.any());
    parked.take_all(|_| panic!("nothing left"));
}

#[test]
fn parked_pages_pushed_from_many_threads_all_come_back() {
    use std::sync::Arc;
    let parked: Arc<Parked> = Arc::new(Parked::new());
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let parked = parked.clone();
            std::thread::spawn(move || {
                let mut mine = Vec::new();
                for _ in 0..200 {
                    let p = unsafe { alloc(page_layout()) } as usize;
                    unsafe { parked.push(p) };
                    mine.push(p);
                }
                mine
            })
        })
        .collect();
    let mut want: Vec<usize> = threads
        .into_iter()
        .flat_map(|t| t.join().unwrap())
        .collect();
    let mut back = Vec::new();
    parked.take_all(|p| back.push(p));
    back.sort();
    want.sort();
    assert_eq!(back, want);
    assert_eq!(parked.count(), 0);
    for p in back {
        unsafe { dealloc(p as *mut u8, page_layout()) };
    }
}
