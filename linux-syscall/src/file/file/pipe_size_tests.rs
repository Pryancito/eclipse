use super::*;

const MIB: usize = 1024 * 1024;

#[test]
fn rounds_up_to_powers_of_two_with_page_floor() {
    assert_eq!(pipe_size_round(1, 4096, false), Ok(4096));
    assert_eq!(pipe_size_round(4096, 4096, false), Ok(4096));
    assert_eq!(pipe_size_round(4097, 4096, false), Ok(8192));
    assert_eq!(pipe_size_round(65536, 4096, false), Ok(65536));
    assert_eq!(pipe_size_round(MIB, 4096, false), Ok(MIB));
}

/// Linux `round_pipe_size` (fs/pipe.c): `if (size > (1U << 31)) return 0;
/// if (size < PAGE_SIZE) return PAGE_SIZE;`, and `pipe_set_size` answers
/// EINVAL only for the zero slots that first test gives. fcntl(2): "Attempts
/// to set the pipe capacity below the page size are silently rounded up to
/// the page size." So 0 is a page, not EINVAL. The argument is the `unsigned
/// int` of `pipe_fcntl`, so `usize::MAX` arrives as 0xffff_ffff: EINVAL.
#[test]
fn zero_is_a_page_and_past_two_gib_is_einval() {
    assert_eq!(pipe_size_round(0, 65536, false), Ok(4096));
    assert_eq!(pipe_size_round(1 << 31, 4096, true), Ok(1 << 31));
    assert_eq!(
        pipe_size_round((1 << 31) + 1, 4096, true),
        Err(LxError::EINVAL)
    );
    assert_eq!(
        pipe_size_round(usize::MAX, 4096, true),
        Err(LxError::EINVAL)
    );
    assert_eq!(
        pipe_size_round(usize::MAX, 4096, false),
        Err(LxError::EINVAL)
    );
    // Only the low 32 bits are the request: 4 GiB + 1 is a request for 1.
    assert_eq!(pipe_size_round((1 << 32) + 1, 4096, false), Ok(4096));
}

/// `pipe_set_size`: EPERM only for growing past `pipe_max_size` without
/// CAP_SYS_RESOURCE (`nr_slots > pipe->max_usage && size > pipe_max_size &&
/// !capable(CAP_SYS_RESOURCE)`). A privileged caller may go past it, and
/// nobody is refused a size the pipe already has or less.
#[test]
fn past_pipe_max_size_is_eperm_only_for_the_unprivileged_growing() {
    assert_eq!(pipe_size_round(MIB + 1, 4096, false), Err(LxError::EPERM));
    assert_eq!(pipe_size_round(MIB + 1, 4096, true), Ok(2 * MIB));
    assert_eq!(pipe_size_round(2 * MIB, 4 * MIB, false), Ok(2 * MIB));
}
