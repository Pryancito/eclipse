//! What the CPU's power-management registers mean: the P-state bounds, the
//! word that asks for a new ceiling, the two thermal sensors, and the
//! governor's decision to walk the ceiling down or back up.
//!
//! All of it lived in `bare/arch/x86_64/power.rs`, welded to the MSR and
//! CPUID instructions it reads, so nothing outside a kernel build compiled a
//! line of it -- and that module says in its own first paragraph why the
//! emulator cannot stand in either: QEMU exposes neither HWP/CPPC nor real
//! C-states and does not model the silicon's voltage, frequency or
//! temperature, so **everything here only happens on physical silicon**. It
//! exists because an idle Eclipse ran at about 80 degrees on a real machine.
//!
//! The instructions stay in the architecture; the field layouts and the
//! arithmetic are here, where a test can reach them, the same way
//! `common/deadline.rs` and `common/rtc.rs` came out of their own modules.
//!
//! **The field order is not the same for the two vendors, on purpose.** Intel
//! puts the minimum first and AMD the maximum, and the request word is built
//! in three places -- once per vendor at bring-up and once more by the
//! governor every time it moves a ceiling -- so the three must agree or the
//! first governor tick quietly reprograms the CPU with the fields swapped.
//!
//! References: Intel SDM vol. 4 (IA32_HWP_CAPABILITIES, IA32_HWP_REQUEST,
//! IA32_THERM_STATUS, MSR_TEMPERATURE_TARGET), AMD PPR (MSR_AMD_CPPC_CAP1 /
//! _REQUEST), and Linux's `k10temp` for the Zen sensor.

/// The two bounds and the base point a vendor's capability register names,
/// in the abstract performance units both vendors use (0..255).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PerfCaps {
    /// The turbo/boost ceiling.
    pub highest: u8,
    /// The guaranteed (base/nominal) clock.
    pub base: u8,
    /// The lowest, coolest operating point.
    pub lowest: u8,
}

/// `IA32_HWP_CAPABILITIES`: Highest[7:0], Guaranteed[15:8], Lowest[31:24].
pub fn hwp_caps(caps: u64) -> PerfCaps {
    PerfCaps {
        highest: (caps & 0xff) as u8,
        base: ((caps >> 8) & 0xff) as u8,
        lowest: ((caps >> 24) & 0xff) as u8,
    }
}

/// `MSR_AMD_CPPC_CAP1`: Lowest[7:0], Nominal[23:16], Highest[31:24].
pub fn cppc_caps(cap1: u64) -> PerfCaps {
    PerfCaps {
        highest: ((cap1 >> 24) & 0xff) as u8,
        base: ((cap1 >> 16) & 0xff) as u8,
        lowest: (cap1 & 0xff) as u8,
    }
}

/// The ceiling to ask for, and whether turbo ended up capped.
///
/// `want_base` is the `noturbo` command line. The base point is only believed
/// when it is reported at all and is not below the floor: firmware that leaves
/// it at zero would otherwise pin every core to its coolest, slowest state for
/// the life of the boot.
pub fn ceiling(want_base: bool, caps: PerfCaps) -> (u8, bool) {
    let capped = want_base && caps.base >= caps.lowest && caps.base > 0;
    (if capped { caps.base } else { caps.highest }, capped)
}

/// `IA32_HWP_REQUEST`: Minimum[7:0], Maximum[15:8], Desired[23:16] = 0
/// (hardware chooses), Energy_Performance_Preference[31:24].
pub fn hwp_request(lowest: u8, max: u8, epp: u64) -> u64 {
    (lowest as u64) | ((max as u64) << 8) | (epp << 24)
}

/// `MSR_AMD_CPPC_REQUEST`: **Max**[7:0], **Min**[15:8], Desired[23:16] = 0,
/// Energy_Performance[31:24]. The first two are the other way round from
/// Intel's.
pub fn cppc_request(lowest: u8, max: u8, epp: u64) -> u64 {
    (max as u64) | ((lowest as u64) << 8) | (epp << 24)
}

// ── speed against a cool package ────────────────────────────────────────────

/// What `EPP=N` on the kernel command line asks the hardware to prefer, on
/// the scale both vendors' request words carry: `0` is all speed, `255` all
/// saving, and `128` is the "balance_performance" Linux boots a desktop
/// with. Decimal, or hexadecimal after `0x`.
///
/// `None` when the line does not say, and also when what it says is not a
/// byte: a slip of the hand must not become the slowest setting there is,
/// which is the one that made every program launch crawl on real hardware.
pub fn epp_wanted(cmdline: &str) -> Option<u64> {
    let n = crate::cmdline::value(cmdline, "EPP").and_then(crate::cmdline::parse_number)?;
    if n <= 0xff {
        Some(n)
    } else {
        None
    }
}

/// The four-bit hint of the parts from before the preference byte
/// (`IA32_ENERGY_PERF_BIAS`: 0 = speed ... 15 = saving) that says the same as
/// `epp`.
///
/// The two scales are not proportional. Linux's `intel_pstate` names four
/// preferences and gives each a value on both -- 0x00/0, 0x80/4, 0xc0/8 and
/// 0xff/12 -- and a byte in between gets the hint of the one it is nearest.
pub fn epb_for(epp: u64) -> u64 {
    match epp {
        0..=0x3f => 0,
        0x40..=0x9f => 4,
        0xa0..=0xdf => 8,
        _ => 12,
    }
}

// ── the two thermal sensors ─────────────────────────────────────────────────

/// `MSR_TEMPERATURE_TARGET`[23:16] in whole degrees, falling back to 100 when
/// the register reads back zero -- it is model-specific, and a part that does
/// not implement it must not make the governor believe the CPU is at its
/// throttle point already.
pub fn intel_tjmax_c(temp_target: u64) -> i32 {
    let t = ((temp_target >> 16) & 0xff) as i32;
    if t > 0 {
        t
    } else {
        100
    }
}

/// `IA32_THERM_STATUS` as a temperature in milli-degrees, or `None` while the
/// reading is not valid.
///
/// The digital sensor counts degrees **below** the throttle point, in
/// Reading[22:16], with Valid at bit 31.
pub fn intel_temp_mc(therm_status: u64, tjmax_c: i32) -> Option<i32> {
    if therm_status & (1 << 31) == 0 {
        return None;
    }
    let below_tjmax = ((therm_status >> 16) & 0x7f) as i32;
    Some((tjmax_c - below_tjmax) * 1000)
}

/// The family number `CPUID.01H:EAX` names, with the extended field folded in
/// the way both vendors specify. Zen is family `0x17`, which is base `0xf`
/// plus extended `0x8`.
pub fn cpu_family(cpuid1_eax: u32) -> u32 {
    let base = (cpuid1_eax >> 8) & 0xf;
    if base == 0xf {
        base + ((cpuid1_eax >> 20) & 0xff)
    } else {
        base
    }
}

/// `CurTmp` starts at bit 21 and each step is an eighth of a degree.
const ZEN_CUR_TEMP_SHIFT: u32 = 21;
/// With this bit set `CurTmp` uses the extended range, offset by -49 degrees.
const ZEN_CUR_TEMP_RANGE_SEL: u32 = 1 << 19;
/// `CUR_TEMP_TJ_SEL`, bits 17:16. Both set also means the extended range: the
/// parts whose `CUR_TEMP` register is read-write report the range here and
/// not in bit 19 (Linux `k10temp`, "Check range scale when CUR_TEMP register
/// is read-write").
const ZEN_CUR_TEMP_TJ_SEL_MASK: u32 = 0b11 << 16;

/// AMD's reported-temperature register as `Tctl` in milli-degrees, the way
/// `k10temp` reads it. The per-model `Tdie` offset some parts apply is not
/// subtracted.
///
/// The extended range is taken on either condition `get_raw_temp()` checks:
/// `(regval & CUR_TEMP_RANGE_SEL) || (regval & TJ_SEL) == TJ_SEL`. Only the
/// first was read, so a part reporting through TJ_SEL read 49 degrees too hot
/// -- above [`AMD_HOT_MC`] at idle -- and the governor walked every core down
/// to its lowest ceiling and kept it there.
pub fn amd_tctl_mc(regval: u32) -> i32 {
    let mut temp = ((regval >> ZEN_CUR_TEMP_SHIFT) as i32) * 125;
    if regval & ZEN_CUR_TEMP_RANGE_SEL != 0
        || regval & ZEN_CUR_TEMP_TJ_SEL_MASK == ZEN_CUR_TEMP_TJ_SEL_MASK
    {
        temp -= 49_000;
    }
    temp
}

// ── the governor's decision ─────────────────────────────────────────────────

/// AMD `Tctl` throttle band in milli-degrees: Zen exposes no fixed throttle
/// point to read, so the band is fixed.
pub const AMD_COOL_MC: i32 = 78_000;
/// See [`AMD_COOL_MC`].
pub const AMD_HOT_MC: i32 = 88_000;
/// How far below the throttle point the Intel band sits, in whole degrees.
const INTEL_HOT_BELOW_TJMAX: i32 = 12;
/// See [`INTEL_HOT_BELOW_TJMAX`].
const INTEL_COOL_BELOW_TJMAX: i32 = 22;

/// `(cool, hot)` in milli-degrees for an Intel part with this throttle point.
///
/// The two floors stop a throttle point that reads far too low from putting
/// the band below room temperature, where the governor would hold every core
/// at its slowest for ever; they are ten degrees apart for the same reason the
/// offsets are, so the band can never invert.
pub fn intel_band_mc(tjmax_c: i32) -> (i32, i32) {
    let cool = (tjmax_c - INTEL_COOL_BELOW_TJMAX).max(40) * 1000;
    let hot = (tjmax_c - INTEL_HOT_BELOW_TJMAX).max(50) * 1000;
    (cool, hot)
}

/// One step of the ceiling walk, or `None` to hold where it is.
///
/// A step is an eighth of the range, so a full swing takes about eight
/// samples; at one sample a second that is gentle enough not to oscillate and
/// quick enough to act before the hardware's own throttle. `None` covers both
/// "inside the band" and "already at the end it is walking towards", so the
/// caller writes no MSR in either case.
pub fn next_ceiling(
    temp_mc: i32,
    band: (i32, i32),
    ceiling: u8,
    lowest: u8,
    ceil_max: u8,
) -> Option<u8> {
    let (cool, hot) = band;
    if ceil_max <= lowest {
        return None; // no room to scale
    }
    let step = core::cmp::max(1, (ceil_max - lowest) / 8);
    let next = if temp_mc >= hot {
        ceiling.saturating_sub(step).max(lowest)
    } else if temp_mc <= cool {
        core::cmp::min(ceil_max, ceiling.saturating_add(step))
    } else {
        return None; // inside the hysteresis band: hold
    };
    if next == ceiling {
        None
    } else {
        Some(next)
    }
}

// ── what the core really ran at ─────────────────────────────────────────────

/// One reading of how fast a CPU really ran, taken by that CPU from its own
/// counters over the last few hundred milliseconds it had a timer tick.
///
/// `IA32_APERF` counts the clocks the core really ran and `IA32_MPERF` counts
/// at the fixed TSC rate, both only while the core is awake (C0), so
/// `tsc * dAPERF / dMPERF` is the clock while running -- the number Linux puts
/// in `/proc/cpuinfo` -- whatever HWP, turbo, a power limit or the thermal
/// circuit did to it, and `dMPERF / dTSC` is how much of the window it was
/// awake at all.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FreqSample {
    /// Average clock while running, in kHz.
    pub khz: u32,
    /// Share of the window spent awake, in thousandths.
    pub busy_permille: u16,
    /// `IA32_PERF_STATUS`[15:8] when the window closed: the ratio the core
    /// was at that instant (x 100 MHz on every Intel core since Sandy Bridge).
    pub ratio_now: u8,
    /// The `IA32_HWP_REQUEST` (or AMD CPPC request) as the hardware holds it,
    /// read back, or 0 without OS P-state control.
    pub request: u64,
    /// [`THROTTLE_THERMAL`] / [`THROTTLE_POWER`]: what `IA32_THERM_STATUS`
    /// said was holding the clock down when the window closed.
    pub throttle: u8,
    /// Boot-clock time the window closed, in nanoseconds.
    pub at_ns: u64,
    /// Tick windows since boot whose clock fitted the work ([`judge`]):
    /// hits, too slow, too fast. Idle windows are not counted.
    pub fit_hit: u64,
    pub fit_slow: u64,
    pub fit_fast: u64,
}

/// `IA32_THERM_STATUS`[0]: the thermal circuit is throttling the core now.
pub const THROTTLE_THERMAL: u8 = 1 << 0;
/// `IA32_THERM_STATUS`[10]: a power limit (PL1/PL2, the VR) holds it now.
pub const THROTTLE_POWER: u8 = 1 << 1;

/// The throttle bits of [`FreqSample`] out of `IA32_THERM_STATUS`.
pub fn throttle_bits(therm_status: u64) -> u8 {
    let mut t = 0;
    if therm_status & 1 != 0 {
        t |= THROTTLE_THERMAL;
    }
    if therm_status & (1 << 10) != 0 {
        t |= THROTTLE_POWER;
    }
    t
}

/// The clock while running, in kHz, or `None` when the window saw no awake
/// time at all (a CPU that slept through it has no clock to report).
pub fn running_khz(tsc_khz: u64, d_aperf: u64, d_mperf: u64) -> Option<u32> {
    if d_mperf == 0 {
        return None;
    }
    let khz = (tsc_khz as u128 * d_aperf as u128) / d_mperf as u128;
    Some(khz.min(u32::MAX as u128) as u32)
}

/// How much of the window the core was awake, in thousandths.
pub fn busy_permille(d_mperf: u64, d_tsc: u64) -> u16 {
    if d_tsc == 0 {
        return 0;
    }
    ((d_mperf as u128 * 1000) / d_tsc as u128).min(1000) as u16
}

// ── choosing the clock: the kernel's own prediction ─────────────────────────

/// `IA32_HWP_REQUEST` / `MSR_AMD_CPPC_REQUEST` with the Desired field
/// ([23:16] for both vendors) set. `0` hands the choice back to the hardware;
/// anything else turns autonomous selection off and asks for that point,
/// clamped by the hardware to [minimum, maximum].
pub fn with_desired(request: u64, desired: u8) -> u64 {
    (request & !(0xff << 16)) | ((desired as u64) << 16)
}

/// Which clock policy a boot runs: `CPUFREQ=pred` for the kernel's
/// prediction, anything else (or nothing) leaves the hardware to choose.
pub fn predictor_wanted(cmdline: &str) -> bool {
    crate::cmdline::value(cmdline, "CPUFREQ").is_some_and(|v| v.eq_ignore_ascii_case("pred"))
}

/// What one tick window of a CPU's counters says, in the units the decision
/// needs. `d_tsc`, `d_aperf`, `d_mperf` are the deltas since the last tick.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TickWindow {
    pub d_tsc: u64,
    pub d_aperf: u64,
    pub d_mperf: u64,
}

/// Fixed point for perf units: 1.0 = 256.
const FP: u64 = 256;

impl TickWindow {
    /// Awake share of the window, `FP` = all of it.
    pub fn busy_fp(&self) -> u64 {
        if self.d_tsc == 0 {
            return 0;
        }
        ((self.d_mperf as u128 * FP as u128) / self.d_tsc as u128).min(FP as u128) as u64
    }

    /// The perf point the core ran at while awake, x `FP`. MPERF counts at
    /// the TSC rate, which is the guaranteed (base) point, so
    /// `base * APERF / MPERF` is it.
    pub fn running_perf_fp(&self, base: u8) -> u64 {
        if self.d_mperf == 0 {
            return 0;
        }
        ((base as u128 * FP as u128 * self.d_aperf as u128) / self.d_mperf as u128)
            .min(255 * FP as u128) as u64
    }

    /// The work the window held, in perf units x `FP`: the point it ran at
    /// times the share of the window it ran. A core that ran at 40 half the
    /// time would have done the same at 20 all of it.
    pub fn demand_fp(&self, base: u8) -> u64 {
        self.running_perf_fp(base) * self.busy_fp() / FP
    }
}

/// Share of a window a well-chosen clock keeps the core busy: 80 %, leaving
/// a fifth of headroom for the load to grow before the next tick sees it.
const TARGET_BUSY_PCT: u64 = 80;
/// At or above this awake share the window cannot say how much work there
/// was -- only that the clock was not enough.
const SATURATED_FP: u64 = FP * 95 / 100;
/// Windows awake less than this say nothing about the clock: an idle core
/// runs no instruction whose speed matters.
const IDLE_FP: u64 = FP * 5 / 100;

/// The kernel's clock choice for one CPU: predicts the next window's work
/// from the ones before and asks for the lowest point that does it at
/// [`TARGET_BUSY_PCT`].
///
/// * Up fast: the prediction is the larger of the last window and a moving
///   average, so a burst gets its clock on the very next tick.
/// * Down slowly: the average forgets a quarter per window, so one quiet
///   tick between two busy ones does not drop the clock.
/// * A saturated window (awake >= 95 %) jumps straight to the ceiling: the
///   counters cannot say how much more was wanted, and guessing low there is
///   the miss a person feels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FreqPredictor {
    /// Moving average of demand, perf units x `FP`: all the state there is,
    /// public so a per-CPU atomic can hold it between ticks.
    pub avg_fp: u64,
}

impl FreqPredictor {
    /// Feed one window; the perf point to ask for next, in
    /// `lowest..=ceiling`.
    pub fn next(&mut self, w: &TickWindow, base: u8, lowest: u8, ceiling: u8) -> u8 {
        let lowest = lowest.min(ceiling);
        if w.busy_fp() >= SATURATED_FP {
            self.avg_fp = ceiling as u64 * FP;
            return ceiling;
        }
        let demand = w.demand_fp(base);
        self.avg_fp = (self.avg_fp * 3 + demand) / 4;
        let predicted = demand.max(self.avg_fp);
        let want_fp = predicted * 100 / TARGET_BUSY_PCT;
        let want = want_fp.div_ceil(FP);
        want.clamp(lowest as u64, ceiling as u64) as u8
    }
}

/// How a window's clock fitted its work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FreqFit {
    /// Awake under 5 %: the clock did not matter.
    Idle,
    /// Enough clock, and not much more than enough.
    Hit,
    /// Too slow: the core was saturated below 90 % of its ceiling.
    Slow,
    /// Too fast: it ran over 1.5 x the point the work needed (and above the
    /// floor and one step of slack) -- MHz burnt on nothing.
    Fast,
}

/// Judge one window: the yardstick the hit rate in `/proc/perf/kernel` is
/// counted with, the same for the hardware's own choice and the kernel's.
pub fn judge(w: &TickWindow, base: u8, lowest: u8, ceiling: u8) -> FreqFit {
    let busy = w.busy_fp();
    if busy < IDLE_FP {
        return FreqFit::Idle;
    }
    let ran = w.running_perf_fp(base);
    if busy >= SATURATED_FP {
        return if ran * 10 < ceiling as u64 * FP * 9 {
            FreqFit::Slow
        } else {
            FreqFit::Hit
        };
    }
    let needed = (w.demand_fp(base) * 100 / TARGET_BUSY_PCT).max(lowest as u64 * FP);
    if ran > needed * 3 / 2 + FP {
        FreqFit::Fast
    } else {
        FreqFit::Hit
    }
}

/// Hit rate in tenths of a percent over the windows that were not idle, or
/// `None` before there is one.
pub fn hit_permille(hits: u64, slow: u64, fast: u64) -> Option<u64> {
    (hits * 1000).checked_div(hits + slow + fast)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What an Intel part reports: turbo 42, base 30, floor 8.
    const HWP_CAPS_WORD: u64 = 0x0800_0000 | (30 << 8) | 42;
    /// The same three numbers as an AMD part reports them.
    const CPPC_CAPS_WORD: u64 = (42 << 24) | (30 << 16) | 8;

    fn caps() -> PerfCaps {
        PerfCaps {
            highest: 42,
            base: 30,
            lowest: 8,
        }
    }

    // ── the bounds each vendor publishes ────────────────────────────────────

    #[test]
    fn intel_publishes_its_bounds_turbo_first() {
        assert_eq!(hwp_caps(HWP_CAPS_WORD), caps());
    }

    #[test]
    fn amd_publishes_the_same_three_the_other_way_round() {
        assert_eq!(cppc_caps(CPPC_CAPS_WORD), caps());
    }

    #[test]
    fn neither_reads_a_byte_that_is_not_its_own() {
        // Every byte set: each field must still come back 0xff and not run
        // into its neighbour.
        let all = u64::MAX;
        assert_eq!(
            hwp_caps(all),
            PerfCaps {
                highest: 0xff,
                base: 0xff,
                lowest: 0xff
            }
        );
        assert_eq!(
            cppc_caps(all),
            PerfCaps {
                highest: 0xff,
                base: 0xff,
                lowest: 0xff
            }
        );
    }

    // ── the ceiling to ask for ──────────────────────────────────────────────

    #[test]
    fn without_noturbo_the_ceiling_is_the_turbo_clock() {
        assert_eq!(ceiling(false, caps()), (42, false));
    }

    #[test]
    fn with_noturbo_it_is_the_base_clock() {
        assert_eq!(ceiling(true, caps()), (30, true));
    }

    #[test]
    fn a_base_clock_the_firmware_never_reported_is_not_believed() {
        // Zero would pin every core to its coolest, slowest point for the life
        // of the boot.
        let mut c = caps();
        c.base = 0;
        assert_eq!(ceiling(true, c), (42, false));
    }

    #[test]
    fn nor_one_on_a_part_that_reports_no_bounds_at_all() {
        // With the floor at zero too, "not below the floor" is satisfied by
        // the same zero, and the ceiling would be asked for as performance 0.
        let c = PerfCaps {
            highest: 42,
            base: 0,
            lowest: 0,
        };
        assert_eq!(ceiling(true, c), (42, false));
    }

    #[test]
    fn nor_is_one_below_the_floor() {
        let mut c = caps();
        c.base = 4;
        assert_eq!(ceiling(true, c), (42, false));
        c.base = 8; // equal to the floor is still a point it can run at
        assert_eq!(ceiling(true, c), (8, true));
    }

    // ── the word that asks for a ceiling ────────────────────────────────────

    #[test]
    fn intel_asks_with_the_minimum_first() {
        // Minimum[7:0] = 8, Maximum[15:8] = 30, Desired[23:16] = 0, EPP = 0.
        assert_eq!(hwp_request(8, 30, 0), 0x0000_1e08);
        assert_eq!(hwp_request(8, 30, 0x80), 0x8000_1e08);
    }

    #[test]
    fn amd_asks_with_the_maximum_first() {
        // Max[7:0] = 30, Min[15:8] = 8, Desired[23:16] = 0, EPP = 0.
        assert_eq!(cppc_request(8, 30, 0), 0x0000_081e);
        assert_eq!(cppc_request(8, 30, 0x80), 0x8000_081e);
    }

    #[test]
    fn the_two_vendors_do_not_put_the_fields_in_the_same_place() {
        // If they ever agree, one of them is wrong: asking a CPU for a floor
        // where it reads a ceiling pins it at its slowest or lets it run flat
        // out, and nothing in this kernel would say so.
        assert_ne!(hwp_request(8, 30, 0), cppc_request(8, 30, 0));
    }

    #[test]
    fn what_the_request_asks_for_is_what_the_bounds_said() {
        // Read each field back out of the word by its own position, so the
        // decode and the encode are pinned as a pair: the three call sites
        // build this word from the caps, and a field that moved on one side
        // and not the other reads as correct code.
        let intel = hwp_caps(HWP_CAPS_WORD);
        let (max, capped) = ceiling(true, intel);
        assert!(capped);
        let w = hwp_request(intel.lowest, max, 0);
        assert_eq!(w & 0xff, intel.lowest as u64, "Minimum[7:0]");
        assert_eq!((w >> 8) & 0xff, max as u64, "Maximum[15:8]");
        assert_eq!((w >> 16) & 0xff, 0, "Desired[23:16]: hardware chooses");

        let amd = cppc_caps(CPPC_CAPS_WORD);
        let (amd_max, _) = ceiling(true, amd);
        assert_eq!(max, amd_max, "the two vendors' bounds decode alike");
        let w = cppc_request(amd.lowest, amd_max, 0);
        assert_eq!(w & 0xff, amd_max as u64, "Max[7:0]");
        assert_eq!((w >> 8) & 0xff, amd.lowest as u64, "Min[15:8]");
        assert_eq!((w >> 16) & 0xff, 0, "Desired[23:16]: hardware chooses");
    }

    // ── speed against a cool package ────────────────────────────────────────

    #[test]
    fn a_command_line_that_does_not_say_leaves_the_preference_alone() {
        assert_eq!(epp_wanted(""), None);
        assert_eq!(epp_wanted("LOG=warn:noturbo:HALTPOLL=0"), None);
    }

    #[test]
    fn the_preference_is_read_in_decimal_or_in_hexadecimal() {
        assert_eq!(epp_wanted("EPP=128"), Some(0x80));
        assert_eq!(epp_wanted("EPP=0x80"), Some(0x80));
        assert_eq!(epp_wanted("EPP=0XC0"), Some(0xc0));
        assert_eq!(epp_wanted("LOG=warn:noturbo:EPP=0:HALTPOLL=0"), Some(0));
        assert_eq!(epp_wanted("epp=255"), Some(0xff));
    }

    #[test]
    fn something_that_is_not_a_byte_is_not_a_preference() {
        // None of these may turn into 0xff, the setting that pins a bursty
        // load near its slowest clock.
        for line in [
            "EPP=256",
            "EPP=-1",
            "EPP=",
            "EPP",
            "EPP=balanced",
            "EPP=0x",
            "EPP=0x100",
        ] {
            assert_eq!(epp_wanted(line), None, "{}", line);
        }
    }

    #[test]
    fn another_switch_that_ends_in_the_same_letters_is_not_this_one() {
        assert_eq!(epp_wanted("NOEPP=128:xEPP=3:EPPX=4"), None);
        // Nor one written inside another switch's value.
        assert_eq!(epp_wanted("ROOT=EPP=128"), None);
    }

    #[test]
    fn the_old_hint_says_what_linux_says_for_each_of_its_four_preferences() {
        assert_eq!(epb_for(0x00), 0);
        assert_eq!(epb_for(0x80), 4);
        assert_eq!(epb_for(0xc0), 8);
        assert_eq!(epb_for(0xff), 12);
    }

    #[test]
    fn a_byte_in_between_gets_the_hint_of_the_preference_it_is_nearest() {
        assert_eq!(epb_for(0x3f), 0);
        assert_eq!(epb_for(0x40), 4);
        assert_eq!(epb_for(0x9f), 4);
        assert_eq!(epb_for(0xa0), 8);
        assert_eq!(epb_for(0xdf), 8);
        assert_eq!(epb_for(0xe0), 12);
        // And never a value outside the four bits it is written into, nor
        // one that goes down as the byte goes up.
        let mut last = 0;
        for epp in 0..=0xffu64 {
            let epb = epb_for(epp);
            assert!(epb <= 0xf && epb >= last, "{:#x} gave {}", epp, epb);
            last = epb;
        }
    }

    #[test]
    fn the_preference_goes_into_the_top_byte_of_either_vendors_request() {
        let epp = epp_wanted("EPP=128").unwrap();
        assert_eq!(hwp_request(8, 30, epp) >> 24, 0x80);
        assert_eq!(cppc_request(8, 30, epp) >> 24, 0x80);
    }

    // ── the throttle point and the sensor ───────────────────────────────────

    #[test]
    fn the_throttle_point_comes_out_of_bits_sixteen_to_twenty_three() {
        assert_eq!(intel_tjmax_c(100 << 16), 100);
        assert_eq!(intel_tjmax_c(105 << 16), 105);
        // Neighbouring bits must not leak in.
        assert_eq!(intel_tjmax_c((100 << 16) | 0xffff | (0xff << 24)), 100);
    }

    #[test]
    fn a_part_that_does_not_report_a_throttle_point_gets_a_hundred() {
        // Zero would read as "this core is already at its throttle point",
        // and the governor would walk every ceiling to the floor.
        assert_eq!(intel_tjmax_c(0), 100);
    }

    #[test]
    fn the_sensor_counts_degrees_below_the_throttle_point() {
        let valid = 1u64 << 31;
        assert_eq!(intel_temp_mc(valid | (30 << 16), 100), Some(70_000));
        assert_eq!(intel_temp_mc(valid, 100), Some(100_000));
        assert_eq!(intel_temp_mc(valid | (12 << 16), 105), Some(93_000));
    }

    #[test]
    fn a_reading_that_is_not_valid_is_no_reading() {
        assert_eq!(intel_temp_mc(30 << 16, 100), None);
    }

    #[test]
    fn the_reading_is_seven_bits_and_not_eight() {
        // Bit 23 is the resolution field, not part of the count.
        let valid = 1u64 << 31;
        assert_eq!(
            intel_temp_mc(valid | (1 << 23) | (30 << 16), 100),
            Some(70_000)
        );
    }

    // ── the AMD side ────────────────────────────────────────────────────────

    #[test]
    fn the_family_folds_in_the_extended_field_only_when_it_has_to() {
        assert_eq!(cpu_family(0x0080_0f00), 0x17); // Zen: base f, extended 8
        assert_eq!(cpu_family(0x00a0_0f00), 0x19); // Zen 3/4
        assert_eq!(cpu_family(0x0009_0600), 0x06); // Intel: base 6, extended ignored
                                                   // Both vendors say the extended field is only read when the base one
                                                   // reads 0xf, so a part that sets it anyway must not be added to.
        assert_eq!(cpu_family(0x00b0_0600), 0x06);
    }

    #[test]
    fn the_zen_sensor_counts_in_eighths_of_a_degree() {
        assert_eq!(amd_tctl_mc(500 << 21), 62_500);
        assert_eq!(amd_tctl_mc(0), 0);
    }

    #[test]
    fn and_shifts_down_by_forty_nine_in_the_extended_range() {
        assert_eq!(amd_tctl_mc((500 << 21) | (1 << 19)), 62_500 - 49_000);
    }

    /// Linux `k10temp` `get_raw_temp()` also takes the extended range when
    /// `CUR_TEMP_TJ_SEL` (bits 17:16) reads `0b11`, with the range bit clear:
    /// parts whose `CUR_TEMP` register is read-write report the range there.
    /// Missed, they read 49 degrees too hot and the governor holds every core
    /// at its lowest clock for the whole boot.
    #[test]
    fn tj_sel_of_both_ones_is_the_extended_range_too() {
        assert_eq!(amd_tctl_mc((500 << 21) | (0b11 << 16)), 62_500 - 49_000);
        // One bit of TJ_SEL is not the extended range.
        assert_eq!(amd_tctl_mc((500 << 21) | (0b01 << 16)), 62_500);
        assert_eq!(amd_tctl_mc((500 << 21) | (0b10 << 16)), 62_500);
        // Both conditions at once still subtract only once.
        assert_eq!(
            amd_tctl_mc((500 << 21) | (1 << 19) | (0b11 << 16)),
            62_500 - 49_000
        );
    }

    #[test]
    fn the_bits_under_the_reading_are_not_part_of_it() {
        // Everything below bit 21 set, including the range bit.
        assert_eq!(amd_tctl_mc((500 << 21) | 0x001f_ffff), 62_500 - 49_000);
    }

    // ── the band ────────────────────────────────────────────────────────────

    #[test]
    fn the_intel_band_sits_below_the_throttle_point() {
        assert_eq!(intel_band_mc(100), (78_000, 88_000));
        assert_eq!(intel_band_mc(105), (83_000, 93_000));
    }

    #[test]
    fn a_throttle_point_that_reads_far_too_low_does_not_put_the_band_at_room_temperature() {
        // The governor would otherwise hold every core at its slowest for ever.
        assert_eq!(intel_band_mc(0), (40_000, 50_000));
        assert_eq!(intel_band_mc(55), (40_000, 50_000));
    }

    #[test]
    fn the_band_can_never_invert() {
        // Cool above hot would make both arms fire on the same reading.
        for tjmax in 0..=255 {
            let (cool, hot) = intel_band_mc(tjmax);
            assert!(cool < hot, "tjmax {} gave {}..{}", tjmax, cool, hot);
        }
        assert!(AMD_COOL_MC < AMD_HOT_MC);
    }

    // ── the walk ────────────────────────────────────────────────────────────

    const BAND: (i32, i32) = (78_000, 88_000);

    #[test]
    fn hot_walks_the_ceiling_down_by_one_step() {
        // (42 - 8) / 8 = 4.
        assert_eq!(next_ceiling(90_000, BAND, 42, 8, 42), Some(38));
    }

    #[test]
    fn cool_walks_it_back_up() {
        assert_eq!(next_ceiling(70_000, BAND, 38, 8, 42), Some(42));
        assert_eq!(next_ceiling(70_000, BAND, 20, 8, 42), Some(24));
    }

    #[test]
    fn inside_the_band_it_holds() {
        assert_eq!(next_ceiling(80_000, BAND, 30, 8, 42), None);
        // The edges belong to the arms, not to the band.
        assert_eq!(next_ceiling(88_000, BAND, 30, 8, 42), Some(26));
        assert_eq!(next_ceiling(78_000, BAND, 30, 8, 42), Some(34));
    }

    #[test]
    fn neither_end_is_passed() {
        assert_eq!(next_ceiling(90_000, BAND, 10, 8, 42), Some(8));
        assert_eq!(next_ceiling(90_000, BAND, 8, 8, 42), None);
        assert_eq!(next_ceiling(70_000, BAND, 40, 8, 42), Some(42));
        assert_eq!(next_ceiling(70_000, BAND, 42, 8, 42), None);
    }

    #[test]
    fn a_part_with_nowhere_to_go_is_left_alone() {
        assert_eq!(next_ceiling(90_000, BAND, 8, 8, 8), None);
        assert_eq!(next_ceiling(90_000, BAND, 8, 9, 8), None);
        // ...and with the ceiling somewhere else entirely, which is the only
        // shape that tells "no room" from "a range of one step": a part whose
        // two bounds meet gets no request MSR written at all, whatever it is
        // currently set to.
        assert_eq!(
            next_ceiling(90_000, BAND, 30, 8, 8),
            None,
            "sin margen no se escribe el MSR"
        );
        assert_eq!(next_ceiling(70_000, BAND, 4, 8, 8), None);
    }

    #[test]
    fn a_range_too_narrow_for_eight_steps_still_moves() {
        // (12 - 8) / 8 == 0, and a step of nothing is a governor that never
        // throttles.
        assert_eq!(next_ceiling(90_000, BAND, 12, 8, 12), Some(11));
    }

    #[test]
    fn a_full_swing_takes_about_eight_samples() {
        let (lowest, ceil_max) = (8u8, 42u8);
        let mut ceiling = ceil_max;
        let mut steps = 0;
        while let Some(next) = next_ceiling(90_000, BAND, ceiling, lowest, ceil_max) {
            ceiling = next;
            steps += 1;
            assert!(steps <= 16, "the walk down does not end");
        }
        assert_eq!(ceiling, lowest);
        assert_eq!(steps, 9);

        let mut up = 0;
        while let Some(next) = next_ceiling(70_000, BAND, ceiling, lowest, ceil_max) {
            ceiling = next;
            up += 1;
            assert!(up <= 16, "the walk up does not end");
        }
        assert_eq!(ceiling, ceil_max);
        assert_eq!(up, 9);
    }

    // ── the clock a core really ran at ──────────────────────────────────────

    #[test]
    fn aperf_over_mperf_scales_the_tsc_clock() {
        // A 3 GHz TSC; the core ran 4.5 GHz turbo while awake.
        assert_eq!(running_khz(3_000_000, 450, 300), Some(4_500_000));
        // ...or 800 MHz, the floor of a throttled part.
        assert_eq!(running_khz(3_000_000, 80, 300), Some(800_000));
        // A window it slept through entirely has no clock.
        assert_eq!(running_khz(3_000_000, 0, 0), None);
        // Counters big enough to overflow a u64 product still divide.
        assert_eq!(
            running_khz(3_000_000, u64::MAX / 2, u64::MAX / 2),
            Some(3_000_000)
        );
    }

    #[test]
    fn busy_is_awake_time_over_wall_time() {
        assert_eq!(busy_permille(250, 1000), 250);
        assert_eq!(busy_permille(0, 1000), 0);
        assert_eq!(busy_permille(5, 0), 0);
        // MPERF a hair ahead of the TSC read is still "all of it".
        assert_eq!(busy_permille(1001, 1000), 1000);
    }

    #[test]
    fn throttle_bits_are_the_two_live_status_bits() {
        assert_eq!(throttle_bits(0), 0);
        assert_eq!(throttle_bits(1), THROTTLE_THERMAL);
        assert_eq!(throttle_bits(1 << 10), THROTTLE_POWER);
        // The sticky log bits (1, 11) say "happened since cleared", not "now".
        assert_eq!(throttle_bits((1 << 1) | (1 << 11)), 0);
        assert_eq!(
            throttle_bits(0x8840_0401),
            THROTTLE_THERMAL | THROTTLE_POWER
        );
    }

    // ── the kernel's own clock choice ───────────────────────────────────────

    /// A 3 GHz-TSC part: base 30, floor 8, ceiling 49 (turbo).
    const B: u8 = 30;
    const LO: u8 = 8;
    const HI: u8 = 49;

    /// A 4 ms window at `perf` while awake, awake `busy_pct` of it.
    fn win(perf: u64, busy_pct: u64) -> TickWindow {
        let d_tsc = 12_000_000;
        let d_mperf = d_tsc * busy_pct / 100;
        TickWindow {
            d_tsc,
            d_aperf: d_mperf * perf / B as u64,
            d_mperf,
        }
    }

    #[test]
    fn desired_goes_in_bits_sixteen_to_twenty_three_and_nowhere_else() {
        let req = hwp_request(8, 49, 0x80);
        assert_eq!(with_desired(req, 20), req | (20 << 16));
        assert_eq!(with_desired(with_desired(req, 20), 0), req);
    }

    #[test]
    fn the_predictor_is_chosen_only_by_name() {
        assert!(predictor_wanted("CPUFREQ=pred"));
        assert!(predictor_wanted("LOG=warn:CPUFREQ=PRED"));
        assert!(!predictor_wanted(""));
        assert!(!predictor_wanted("CPUFREQ=hw"));
        assert!(!predictor_wanted("CPUFREQ"));
    }

    #[test]
    fn demand_is_clock_times_awake_share() {
        let w = win(40, 50);
        assert_eq!(w.running_perf_fp(B) / FP, 40);
        assert_eq!(w.busy_fp(), FP / 2);
        assert_eq!(w.demand_fp(B) / FP, 20);
    }

    #[test]
    fn a_steady_load_gets_a_fifth_of_headroom() {
        let mut p = FreqPredictor::default();
        let mut got = 0;
        for _ in 0..40 {
            // 20 perf units of work every window.
            got = p.next(&win(40, 50), B, LO, HI);
        }
        assert_eq!(got, 25, "20 / 0.8");
    }

    #[test]
    fn a_burst_gets_its_clock_on_the_next_tick() {
        let mut p = FreqPredictor::default();
        for _ in 0..40 {
            p.next(&win(10, 10), B, LO, HI);
        }
        assert_eq!(p.next(&win(10, 10), B, LO, HI), LO);
        // Saturated: straight to the ceiling.
        assert_eq!(p.next(&win(LO as u64, 100), B, LO, HI), HI);
        // A big but unsaturated window: enough for it at once.
        let mut q = FreqPredictor::default();
        assert_eq!(q.next(&win(40, 80), B, LO, HI), 40);
    }

    #[test]
    fn it_comes_down_slowly() {
        let mut p = FreqPredictor::default();
        p.next(&win(HI as u64, 100), B, LO, HI);
        let one_quiet = p.next(&win(LO as u64, 10), B, LO, HI);
        assert!(
            one_quiet > 40,
            "one quiet tick keeps most of it: {}",
            one_quiet
        );
        let mut last = one_quiet;
        for _ in 0..30 {
            last = p.next(&win(LO as u64, 10), B, LO, HI);
        }
        assert_eq!(last, LO);
    }

    #[test]
    fn the_answer_stays_inside_the_bounds_and_under_a_lowered_ceiling() {
        let mut p = FreqPredictor::default();
        assert_eq!(p.next(&win(HI as u64, 100), B, LO, 20), 20);
        assert_eq!(p.next(&win(0, 0), B, LO, HI) >= LO, true);
        // A ceiling under the floor (thermal walk to the bottom) wins.
        assert_eq!(p.next(&win(30, 50), B, 30, 20), 20);
    }

    #[test]
    fn judging_a_window() {
        assert_eq!(judge(&win(49, 2), B, LO, HI), FreqFit::Idle);
        assert_eq!(judge(&win(10, 100), B, LO, HI), FreqFit::Slow);
        assert_eq!(judge(&win(48, 100), B, LO, HI), FreqFit::Hit);
        // ~25 units of work at 45: needed ~31, 45 < 1.5 x 31 + 1 = 47.4.
        assert_eq!(judge(&win(45, 55), B, LO, HI), FreqFit::Hit);
        // The same work at 49 is past that line.
        assert_eq!(judge(&win(49, 51), B, LO, HI), FreqFit::Fast);
        // 4.9 units of work at 49: needed 8 (the floor); 49 is burnt.
        assert_eq!(judge(&win(49, 10), B, LO, HI), FreqFit::Fast);
        assert_eq!(judge(&win(25, 80), B, LO, HI), FreqFit::Hit);
    }

    #[test]
    fn a_steady_load_under_the_predictor_is_judged_a_hit() {
        let mut p = FreqPredictor::default();
        let work = 20u64; // perf units per window
        let mut perf = HI as u64;
        let (mut hits, mut misses) = (0, 0);
        for _ in 0..100 {
            let busy = (work * 100).div_ceil(perf).min(100);
            let w = win(perf, busy);
            match judge(&w, B, LO, HI) {
                FreqFit::Hit => hits += 1,
                FreqFit::Idle => {}
                _ => misses += 1,
            }
            perf = p.next(&w, B, LO, HI) as u64;
        }
        assert!(hits >= 95, "hits {} misses {}", hits, misses);
    }

    #[test]
    fn hit_rate_counts_only_judged_windows() {
        assert_eq!(hit_permille(0, 0, 0), None);
        assert_eq!(hit_permille(95, 3, 2), Some(950));
    }
}
