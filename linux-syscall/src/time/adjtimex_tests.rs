extern crate std;
use super::*;

/// `NTP_STATE` is one global kernel state and cargo runs a crate's tests in
/// threads, so every test that resets it takes this first.
///
/// Without it `frequency_roundtrips` failed about 4% of runs on its own and
/// once in a hundred full-suite runs: it writes a frequency and reads it
/// back, and a neighbour's `*NTP_STATE.lock() = NtpState::default()` landing
/// in between makes the readback 0. That reads as a real regression in
/// `adjtimex` and is not one. CI runs with `--test-threads=1`, so it never
/// sees any of this.
static LOCK: self::std::sync::Mutex<()> = self::std::sync::Mutex::new(());

fn serialised() -> self::std::sync::MutexGuard<'static, ()> {
    // A test that panics while holding this poisons it; the tests that
    // follow are not at fault, so step over the poison.
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[test]
fn timex_matches_linux_x86_64_layout() {
    assert_eq!(core::mem::size_of::<Timex>(), 208);
    assert_eq!(core::mem::align_of::<Timex>(), 8);
    assert_eq!(core::mem::offset_of!(Timex, offset), 8);
    assert_eq!(core::mem::offset_of!(Timex, time), 72);
    assert_eq!(core::mem::offset_of!(Timex, tai), 160);
}

#[test]
fn read_reports_unsync_and_fills_tick() {
    let _serialised = serialised();
    *NTP_STATE.lock() = NtpState::default();
    let mut tx = Timex::default();
    let r = adjtimex_apply(&mut tx).unwrap();
    assert_eq!(r, TIME_ERROR);
    assert_eq!(tx.tick, 10_000);
    assert_eq!(tx.status & STA_UNSYNC, STA_UNSYNC);
    assert!(tx.time.sec >= 0);
}

/// The ends of the ranges `timekeeping_validate_timex` allows, which is
/// where an off-by-one lives and where nothing looked: the only tick any
/// test named was 10000, in the middle. A tick of exactly 9000 or exactly
/// 11000 is Linux's own limit and has to pass; one step outside has to
/// fail. And `ADJ_TAI` refuses a *negative* offset, so zero -- which is
/// what a machine that has never been told about leap seconds reports --
/// has to pass.
#[test]
fn the_ends_of_the_ranges_adjtimex_allows_are_inside_them() {
    let tick = |t: i64| Timex {
        modes: ADJ_TICK,
        tick: t,
        ..Default::default()
    };
    assert_eq!(adjtimex_validate(&tick(9_000)), Ok(()), "el suelo entra");
    assert_eq!(adjtimex_validate(&tick(11_000)), Ok(()), "y el techo");
    assert_eq!(adjtimex_validate(&tick(8_999)), Err(LxError::EINVAL));
    assert_eq!(adjtimex_validate(&tick(11_001)), Err(LxError::EINVAL));

    let tai = |t: i32| Timex {
        modes: ADJ_TAI,
        tai: t,
        ..Default::default()
    };
    assert_eq!(adjtimex_validate(&tai(0)), Ok(()), "cero no es negativo");
    assert_eq!(adjtimex_validate(&tai(37)), Ok(()));
    assert_eq!(adjtimex_validate(&tai(-1)), Err(LxError::EINVAL));
}

/// What comes back in a `timex` the caller did not ask to change. The
/// unit of `time.usec` is the stored `STA_NANO`, and with a clock nobody
/// chooses the two only tell themselves apart once in a thousand reads,
/// so this names the clock instead.
#[test]
fn a_timex_read_back_reports_its_fraction_in_the_unit_sta_nano_names() {
    let now = TimeSpec {
        sec: 1_800_000_000,
        nsec: 123_456_789,
    };
    let st = NtpState::default();
    assert!(!st.nano, "por defecto, microsegundos");

    let mut micro = Timex::default();
    fill_timex_readonly(&mut micro, &st, now);
    assert_eq!(micro.time.sec, 1_800_000_000);
    assert_eq!(micro.time.usec, 123_456, "microsegundos, truncados");
    assert_eq!(micro.precision, 1, "1 us, la precision que Linux reporta");
    assert_eq!(micro.tolerance, MAXFREQ_SCALED);

    let mut nano = Timex::default();
    fill_timex_readonly(
        &mut nano,
        &NtpState {
            nano: true,
            ..NtpState::default()
        },
        now,
    );
    assert_eq!(nano.time.usec, 123_456_789, "con STA_NANO, nanosegundos");
}

#[test]
fn clearing_unsync_returns_time_ok() {
    let _serialised = serialised();
    *NTP_STATE.lock() = NtpState::default();
    let mut tx = Timex {
        modes: ADJ_STATUS,
        status: 0,
        ..Default::default()
    };
    let r = adjtimex_apply(&mut tx).unwrap();
    assert_eq!(r, TIME_OK);
    assert_eq!(tx.status & STA_UNSYNC, 0);
}

/// `ADJ_SETOFFSET`'s fraction is in the unit of this call's `ADJ_NANO`,
/// whatever `STA_NANO` the daemon set earlier.
#[test]
fn setoffset_takes_its_unit_from_this_call_and_not_from_sta_nano() {
    let tv = TimeValI64 {
        sec: 1,
        usec: 500_000,
    };
    assert_eq!(setoffset_ns(&tv, false), Ok(1_500_000_000));
    assert_eq!(setoffset_ns(&tv, true), Ok(1_000_500_000));
    // A whole second or more in the fraction is refused, in that unit.
    let big = TimeValI64 {
        sec: 0,
        usec: 999_999_999,
    };
    assert_eq!(setoffset_ns(&big, true), Ok(999_999_999));
    assert_eq!(setoffset_ns(&big, false), Err(LxError::EINVAL));
    assert_eq!(
        setoffset_ns(
            &TimeValI64 {
                sec: 0,
                usec: 1_000_000_000
            },
            true
        ),
        Err(LxError::EINVAL)
    );
    // And a negative fraction is refused whatever the unit.
    let neg = TimeValI64 { sec: -1, usec: -1 };
    assert_eq!(setoffset_ns(&neg, false), Err(LxError::EINVAL));
    assert_eq!(setoffset_ns(&neg, true), Err(LxError::EINVAL));
    // Through `adjtimex_apply`: with STA_NANO stored, a call without
    // ADJ_NANO is still in microseconds, so a million is refused.
    let _serialised = serialised();
    *NTP_STATE.lock() = NtpState {
        nano: true,
        ..NtpState::default()
    };
    let mut tx = Timex {
        modes: ADJ_SETOFFSET,
        time: TimeValI64 {
            sec: 0,
            usec: 1_000_000,
        },
        ..Default::default()
    };
    assert_eq!(adjtimex_apply(&mut tx), Err(LxError::EINVAL));
    // And with ADJ_NANO on the call, the same million is a millisecond
    // of nanoseconds and is taken (the clock moves by that much here).
    let mut tx = Timex {
        modes: ADJ_SETOFFSET | ADJ_NANO,
        time: TimeValI64 {
            sec: 0,
            usec: 1_000_000,
        },
        ..Default::default()
    };
    assert!(adjtimex_apply(&mut tx).is_ok());
    // ADJ_MICRO is the other bit, and it does not make nanoseconds.
    let mut tx = Timex {
        modes: ADJ_SETOFFSET | ADJ_MICRO,
        time: TimeValI64 {
            sec: 0,
            usec: 1_000_000,
        },
        ..Default::default()
    };
    assert_eq!(adjtimex_apply(&mut tx), Err(LxError::EINVAL));
    *NTP_STATE.lock() = NtpState::default();
}

/// `ADJ_FREQUENCY` is clamped to +-MAXFREQ (500 ppm), the `tolerance`
/// the same call reports, and the clamped value is what reads back.
#[test]
fn frequency_is_clamped_to_the_tolerance_the_kernel_reports() {
    assert_eq!(clamp_freq(0), 0);
    assert_eq!(clamp_freq(MAXFREQ_SCALED), MAXFREQ_SCALED);
    assert_eq!(clamp_freq(MAXFREQ_SCALED + 1), MAXFREQ_SCALED);
    assert_eq!(clamp_freq(-MAXFREQ_SCALED - 1), -MAXFREQ_SCALED);
    assert_eq!(clamp_freq(i64::MAX), MAXFREQ_SCALED);
    assert_eq!(clamp_freq(i64::MIN), -MAXFREQ_SCALED);
    assert_eq!(MAXFREQ_SCALED, 32_768_000, "500 ppm << 16");
    let _serialised = serialised();
    *NTP_STATE.lock() = NtpState::default();
    let mut tx = Timex {
        modes: ADJ_FREQUENCY,
        freq: i64::MAX / 2,
        ..Default::default()
    };
    adjtimex_apply(&mut tx).unwrap();
    assert_eq!(tx.freq, MAXFREQ_SCALED);
    assert_eq!(tx.tolerance, MAXFREQ_SCALED);
    *NTP_STATE.lock() = NtpState::default();
}

#[test]
fn setoffset_rejects_out_of_range_usec() {
    let _serialised = serialised();
    *NTP_STATE.lock() = NtpState::default();
    let mut tx = Timex {
        modes: ADJ_SETOFFSET,
        time: TimeValI64 {
            sec: 0,
            usec: 1_000_000,
        },
        ..Default::default()
    };
    assert_eq!(adjtimex_apply(&mut tx), Err(LxError::EINVAL));
}

// ---- who may move the clock -------------------------------------

#[test]
fn a_pure_read_needs_no_privilege() {
    // `modes == 0` asks for nothing and is how OpenNTPD polls STA_UNSYNC.
    assert!(!adjtimex_changes_the_clock(0));
}

#[test]
fn the_read_only_adjtime_needs_no_privilege_either() {
    // ADJ_OFFSET_SS_READ is ADJ_ADJTIME | ADJ_OFFSET_SINGLESHOT |
    // ADJ_OFFSET_READONLY: read the leftover offset, change nothing.
    assert!(!adjtimex_changes_the_clock(ADJ_OFFSET_SS_READ));
}

#[test]
fn the_writing_adjtime_does() {
    // The same call without the read-only bit sets the offset.
    assert!(adjtimex_changes_the_clock(ADJ_OFFSET_SINGLESHOT));
}

#[test]
fn injecting_an_offset_needs_it_even_alongside_the_read_only_bit() {
    // Linux asks about ADJ_SETOFFSET on its own, outside the ADJ_ADJTIME
    // branch, so the read-only bit does not buy a free time injection.
    assert!(adjtimex_changes_the_clock(ADJ_SETOFFSET));
    assert!(adjtimex_changes_the_clock(
        ADJ_OFFSET_SS_READ | ADJ_SETOFFSET
    ));
}

#[test]
fn every_mode_that_writes_something_needs_the_privilege() {
    // "In order to modify anything, you gotta be super-user!" -- every
    // bit `adjtimex_apply` acts on, one by one, so a bit added to that
    // function without a thought lands here.
    for modes in [
        ADJ_OFFSET,
        ADJ_FREQUENCY,
        ADJ_MAXERROR,
        ADJ_ESTERROR,
        ADJ_STATUS,
        ADJ_TIMECONST,
        ADJ_TAI,
        ADJ_SETOFFSET,
        ADJ_MICRO,
        ADJ_NANO,
        ADJ_TICK,
    ] {
        assert!(
            adjtimex_changes_the_clock(modes),
            "modes {:#x} slipped through",
            modes
        );
    }
}

#[test]
fn the_read_only_bit_only_means_anything_with_adjtime() {
    // It shares a bit with ADJ_NANO, which is a *change* of resolution:
    // outside the ADJ_ADJTIME branch the same 0x2000 must not excuse it.
    assert_eq!(ADJ_OFFSET_READONLY, ADJ_NANO);
    assert!(adjtimex_changes_the_clock(ADJ_NANO));
}

#[test]
fn adjtime_without_its_singleshot_bit_is_rejected() {
    // `timekeeping_validate_timex`: ADJ_ADJTIME means `adjtime(3)`, which
    // is a single-shot offset and nothing else. Accepting the bare bit
    // did nothing at all and said it had worked.
    let _serialised = serialised();
    *NTP_STATE.lock() = NtpState::default();
    let mut tx = Timex {
        modes: ADJ_ADJTIME,
        ..Default::default()
    };
    assert_eq!(adjtimex_apply(&mut tx), Err(LxError::EINVAL));

    let mut tx = Timex {
        modes: ADJ_ADJTIME | ADJ_FREQUENCY,
        freq: 1,
        ..Default::default()
    };
    assert_eq!(adjtimex_apply(&mut tx), Err(LxError::EINVAL));
}

#[test]
fn the_two_singleshot_calls_still_go_through() {
    // The bit is only refused on its own: both real spellings carry
    // ADJ_OFFSET_SINGLESHOT.
    let _serialised = serialised();
    *NTP_STATE.lock() = NtpState::default();
    let mut tx = Timex {
        modes: ADJ_OFFSET_SS_READ,
        ..Default::default()
    };
    assert!(adjtimex_apply(&mut tx).is_ok());
    let mut tx = Timex {
        modes: ADJ_OFFSET_SINGLESHOT,
        ..Default::default()
    };
    assert!(adjtimex_apply(&mut tx).is_ok());
}

#[test]
fn frequency_roundtrips() {
    let _serialised = serialised();
    *NTP_STATE.lock() = NtpState::default();
    let mut tx = Timex {
        modes: ADJ_FREQUENCY,
        freq: 65536,
        ..Default::default()
    };
    adjtimex_apply(&mut tx).unwrap();
    let mut readback = Timex::default();
    adjtimex_apply(&mut readback).unwrap();
    assert_eq!(readback.freq, 65536);
}

/// The order Linux guarantees: validate the whole `timex`, then apply it.
/// `ADJ_STATUS` is applied before the three refusals used to happen, so a
/// rejected call left the synchronisation word replaced.
#[test]
fn a_rejected_adjtimex_changes_nothing_at_all() {
    let _serialised = serialised();
    *NTP_STATE.lock() = NtpState::default();
    let before = {
        let st = NTP_STATE.lock();
        (st.status, st.tick, st.tai, st.nano)
    };
    // Status plus an out-of-range fraction, which is what a daemon
    // injecting a step in one call looks like. The refusal is the LAST
    // thing the applying code reaches and the status the first, which is
    // why this pair is the one that showed the bug.
    let mut tx = Timex {
        modes: ADJ_STATUS | ADJ_SETOFFSET,
        status: 0,
        time: TimeValI64 {
            sec: 0,
            usec: 2_000_000,
        },
        ..Default::default()
    };
    assert_eq!(adjtimex_apply(&mut tx), Err(LxError::EINVAL));
    let after = {
        let st = NTP_STATE.lock();
        (st.status, st.tick, st.tai, st.nano)
    };
    assert_eq!(after, before, "a rejected call left something behind");
}

/// Each of the three refusals on its own, from the validator, with no
/// state to restore afterwards.
#[test]
fn the_three_refusals_are_decided_before_anything_is_stored() {
    let base = Timex::default();
    assert_eq!(
        adjtimex_validate(&Timex {
            modes: ADJ_TICK,
            tick: 12_000,
            ..base
        }),
        Err(LxError::EINVAL)
    );
    assert_eq!(
        adjtimex_validate(&Timex {
            modes: ADJ_TAI,
            tai: -1,
            ..base
        }),
        Err(LxError::EINVAL)
    );
    assert_eq!(
        adjtimex_validate(&Timex {
            modes: ADJ_SETOFFSET,
            time: TimeValI64 {
                sec: 1,
                usec: -500_000,
            },
            ..base
        }),
        Err(LxError::EINVAL)
    );
    // And a `timex` with none of them is accepted by the validator
    // whatever else it asks for.
    assert_eq!(
        adjtimex_validate(&Timex {
            modes: ADJ_STATUS | ADJ_FREQUENCY | ADJ_NANO,
            freq: i64::MAX,
            ..base
        }),
        Ok(())
    );
}

#[test]
fn bad_tick_is_einval() {
    let _serialised = serialised();
    *NTP_STATE.lock() = NtpState::default();
    let mut tx = Timex {
        modes: ADJ_TICK,
        tick: 1,
        ..Default::default()
    };
    assert_eq!(adjtimex_apply(&mut tx), Err(LxError::EINVAL));
}

#[test]
fn setoffset_ns_micro_and_nano() {
    let us = TimeValI64 {
        sec: 1,
        usec: 500_000,
    };
    assert_eq!(setoffset_ns(&us, false).unwrap(), 1_500_000_000);
    let ns = TimeValI64 { sec: 0, usec: 250 };
    assert_eq!(setoffset_ns(&ns, true).unwrap(), 250);
    let neg = TimeValI64 { sec: -1, usec: 0 };
    assert_eq!(setoffset_ns(&neg, false).unwrap(), -1_000_000_000);
}
