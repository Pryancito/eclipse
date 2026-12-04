//! What the checks on user pointers do, proved with Kani.
//!
//! Every syscall argument that names user memory goes through these before
//! the kernel touches anything: a pointer that is wrong for the kernel must
//! be refused HERE, because past them the copy runs with nothing behind it.
//! Each proof states the rule in arithmetic that cannot wrap (`u128`), with
//! no call to the code under test, and shows the code agrees for every
//! input: every address, every length, every budget.
//!
//! - [`range_within_is_exact`]: a range is accepted exactly when it ends at or
//!   below the limit, with no wrap past the top of the address space.
//! - [`bare_metal_bound_is_the_user_half`]: on bare metal, `[addr, addr +
//!   bytes)` passes exactly when every byte of it is below `USER_MAX`, so a
//!   kernel address never does; under `libos` the bound is lifted by design.
//! - `user_bytes::*`: `count` elements of `T` at a pointer give
//!   `count * size_of::<T>()` bytes exactly when the size does not overflow
//!   and the pointer is non-null, aligned and the whole run is in the user
//!   half; an overflowing size is `EINVAL`-shaped (`InvalidLength`), the rest
//!   `EFAULT`-shaped (`InvalidPointer`).
//! - [`arg_budget_take_is_exact`]: the `argv`/`envp` budget takes a string
//!   exactly when it and its pointer fit, takes exactly that, and an `E2BIG`
//!   leaves it as it was.
//! - `iovecs::*`: up to three entries of any lengths: `validate` refuses
//!   exactly the lists whose total overflows; Linux's limits refuse exactly a
//!   length negative as a `ssize_t`, only ever shorten, and leave exactly
//!   `min(total, MAX_RW_COUNT)`, taken from the front.
//!
//! Not here: `KHANDLER.check_user_access`/`check_user_range` (whether the
//! pages are mapped and allow the access), which ask the address space.

use super::*;

/// What the rule says, in arithmetic that cannot wrap.
fn fits(addr: usize, bytes: usize, max: usize) -> bool {
    addr as u128 + bytes as u128 <= max as u128
}

#[kani::proof]
fn range_within_is_exact() {
    let addr: usize = kani::any();
    let bytes: usize = kani::any();
    let max: usize = kani::any();
    assert_eq!(range_within(addr, bytes, max), fits(addr, bytes, max));
}

#[kani::proof]
fn bare_metal_bound_is_the_user_half() {
    let addr: usize = kani::any();
    let bytes: usize = kani::any();
    let ok = in_user_half_with(false, addr, bytes);
    assert_eq!(ok, fits(addr, bytes, USER_MAX));
    // Every byte of an accepted range is a user address.
    if ok && bytes > 0 {
        let i: usize = kani::any();
        kani::assume(i < bytes);
        assert!(addr + i < USER_MAX);
    }
    // No kernel-half byte passes. (An empty range AT `USER_MAX` does: it
    // names no byte, and the unit tests pin that.)
    if addr >= USER_MAX && bytes > 0 {
        assert!(!ok);
    }
    assert!(
        in_user_half_with(true, addr, bytes),
        "libos lifts the bound"
    );
}

/// `user_bytes_with` for `T` at any address, any count and any alignment
/// asked for (a power of two up to 4096), with the bound applied as on bare
/// metal.
fn user_bytes_is_exact<T>() {
    set_strict_user_half(true);
    let addr: usize = kani::any();
    let count: usize = kani::any();
    let shift: u32 = kani::any();
    kani::assume(shift <= 12);
    let align = 1usize << shift;
    let size = core::mem::size_of::<T>();
    let wanted = count as u128 * size as u128;
    let got = UserPtr::<T, In>::from(addr).user_bytes_with(count, align);
    if wanted > usize::MAX as u128 {
        assert_eq!(got, Err(Error::InvalidLength));
    } else if addr != 0 && addr % align == 0 && addr as u128 + wanted <= USER_MAX as u128 {
        assert_eq!(got, Ok(wanted as usize));
    } else {
        assert_eq!(got, Err(Error::InvalidPointer));
    }
}

mod user_bytes {
    use super::*;

    #[kani::proof]
    fn of_bytes() {
        user_bytes_is_exact::<u8>();
    }

    #[kani::proof]
    fn of_words() {
        user_bytes_is_exact::<u32>();
    }

    #[kani::proof]
    fn of_quads() {
        user_bytes_is_exact::<u64>();
    }

    /// An odd size, so the multiplication is not a shift.
    #[kani::proof]
    fn of_24_byte_records() {
        user_bytes_is_exact::<[u64; 3]>();
    }

    /// A size that is not a power of two nor a multiple of 8.
    #[kani::proof]
    fn of_13_byte_records() {
        user_bytes_is_exact::<[u8; 13]>();
    }
}

#[kani::proof]
fn arg_budget_take_is_exact() {
    let mut budget = ArgBudget {
        max_str: kani::any(),
        left: kani::any(),
    };
    let before = budget;
    let len: usize = kani::any();
    let pointer: usize = kani::any();
    let with_nul = len as u128 + 1;
    let cost = with_nul + pointer as u128;
    let fit = with_nul <= before.max_str as u128 && cost <= before.left as u128;
    match budget.take(len, pointer) {
        Ok(()) => {
            assert!(fit);
            assert_eq!(budget.max_str, before.max_str);
            assert_eq!(budget.left as u128, before.left as u128 - cost);
        }
        Err(e) => {
            assert!(!fit);
            assert_eq!(e, Error::TooBig);
            assert_eq!(budget, before, "a refused string took something");
        }
    }
}

mod iovecs {
    use super::*;

    const MOST: usize = 3;

    /// Up to [`MOST`] entries of any lengths, and the lengths as a list.
    fn any_iovecs() -> (Vec<IoVec<In>>, [usize; MOST], usize) {
        let n: usize = kani::any();
        kani::assume(n <= MOST);
        let lens: [usize; MOST] = kani::any();
        let mut vec = Vec::new();
        for &len in lens.iter().take(n) {
            vec.push(IoVec {
                ptr: UserPtr::from(kani::any::<usize>()),
                len,
            });
        }
        (vec, lens, n)
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn validate_refuses_exactly_an_overflowing_total() {
        let (vec, lens, n) = any_iovecs();
        let total: u128 = lens.iter().take(n).map(|&l| l as u128).sum();
        let got = UserPtr::<IoVec<In>, In>::validate(vec);
        match got {
            Ok(v) => {
                assert!(total <= usize::MAX as u128);
                assert_eq!(v.len(), n);
                for (i, io) in v.iter().enumerate() {
                    assert_eq!(io.len, lens[i], "validate changed a length");
                }
            }
            Err(e) => {
                assert!(total > usize::MAX as u128);
                assert_eq!(e, Error::InvalidLength);
            }
        }
    }

    #[kani::proof]
    fn checked_count_is_iov_max() {
        let count: usize = kani::any();
        let got = UserPtr::<IoVec<In>, In>::checked_count(count);
        assert_eq!(got.is_ok(), count <= 1024);
        if let Err(e) = got {
            assert_eq!(e, Error::InvalidLength);
        }
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn linux_limits_shorten_from_the_back_to_max_rw_count() {
        let (vec, lens, n) = any_iovecs();
        let negative = lens.iter().take(n).any(|&l| l > isize::MAX as usize);
        let total: u128 = lens.iter().take(n).map(|&l| l as u128).sum();
        match UserInPtr::<IoVec<In>>::linux_limits(vec) {
            Err(e) => {
                assert!(negative);
                assert_eq!(e, Error::InvalidLength);
            }
            Ok(v) => {
                assert!(!negative);
                assert_eq!(v.len(), n);
                let mut kept: u128 = 0;
                let mut shortened = false;
                for (i, io) in v.iter().enumerate() {
                    assert!(io.len <= lens[i], "a length grew");
                    // Once one entry was cut, every later one is empty.
                    if shortened {
                        assert_eq!(io.len, 0);
                    }
                    shortened |= io.len < lens[i];
                    kept += io.len as u128;
                }
                assert_eq!(kept, total.min(MAX_RW_COUNT as u128));
                assert_eq!(v.total_len() as u128, kept);
            }
        }
    }
}
