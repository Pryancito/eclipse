//! `prctl(PR_SET_KEEPCAPS)`'s argument.

use super::*;

/// 0 and 1 and nothing else, unlike the "nonzero" boolean options.
#[test]
fn keepcaps_takes_zero_or_one_and_nothing_else() {
    assert_eq!(keepcaps_arg(0), Ok(false));
    assert_eq!(keepcaps_arg(1), Ok(true));
    assert_eq!(keepcaps_arg(2), Err(LxError::EINVAL));
    assert_eq!(keepcaps_arg(usize::MAX), Err(LxError::EINVAL));
}
