//! How the control files read what is written to them: Linux's
//! `strstrip`, `kstrto*` and `memparse`, as the cgroup files call them.

use super::Controllers;
use crate::error::{LxError, LxResult};
use core::convert::TryFrom;

/// `strstrip`: without the white space at either end.
pub fn strstrip(s: &str) -> &str {
    s.trim_matches(|c: char| matches!(c, ' ' | '\t' | '\n' | '\x0b' | '\x0c' | '\r'))
}

/// `simple_strtoull(s, &end, 0)`: the number at the start of `s` and the
/// rest after it, or `None` with no digit, or on overflow.
fn strtoull(s: &str) -> (Option<u64>, &str) {
    let b = s.as_bytes();
    let (radix, mut i) = if b.len() >= 2
        && b[0] == b'0'
        && (b[1] | 0x20) == b'x'
        && b.get(2).is_some_and(|c| c.is_ascii_hexdigit())
    {
        (16, 2)
    } else if b.first() == Some(&b'0') {
        (8, 0)
    } else {
        (10, 0)
    };
    let start = i;
    let mut v: u64 = 0;
    let mut overflow = false;
    while i < b.len() {
        let d = match (b[i] as char).to_digit(radix) {
            Some(d) => d as u64,
            None => break,
        };
        match v.checked_mul(radix as u64).and_then(|x| x.checked_add(d)) {
            Some(x) => v = x,
            None => overflow = true,
        }
        i += 1;
    }
    if i == start || overflow {
        return (None, &s[i..]);
    }
    (Some(v), &s[i..])
}

/// `kstrtoull(s, 0)`: all of `s` a number, a `+` before it and one `\n`
/// after it allowed. `ERANGE` past `u64`.
pub fn kstrtoull(s: &str) -> LxResult<u64> {
    let s = s.strip_prefix('+').unwrap_or(s);
    let s = s.strip_suffix('\n').unwrap_or(s);
    if s.is_empty() {
        return Err(LxError::EINVAL);
    }
    let (v, rest) = strtoull(s);
    if !rest.is_empty() {
        return Err(LxError::EINVAL);
    }
    match v {
        Some(v) => Ok(v),
        // Digits all the way, but too many of them.
        None if s
            .bytes()
            .all(|c| c.is_ascii_hexdigit() || (c | 0x20) == b'x') =>
        {
            Err(LxError::ERANGE)
        }
        None => Err(LxError::EINVAL),
    }
}

/// `kstrtoll(s, 0)`.
pub fn kstrtoll(s: &str) -> LxResult<i64> {
    if let Some(neg) = s.strip_prefix('-') {
        if neg.starts_with('+') {
            return Err(LxError::EINVAL);
        }
        let v = kstrtoull(neg)?;
        if v > i64::MAX as u64 + 1 {
            return Err(LxError::ERANGE);
        }
        return Ok((v as i64).wrapping_neg());
    }
    let v = kstrtoull(s)?;
    i64::try_from(v).map_err(|_| LxError::ERANGE)
}

/// `kstrtoint(s, 0)`.
pub fn kstrtoint(s: &str) -> LxResult<i32> {
    i32::try_from(kstrtoll(s)?).map_err(|_| LxError::ERANGE)
}

/// `memparse` as `page_counter_memparse` takes it, after `strstrip`: `max`,
/// or a size with an optional `K`/`M`/`G`/`T`/`P`/`E`, rounded down to
/// whole pages.
pub fn memparse_max(s: &str) -> LxResult<Option<u64>> {
    let s = strstrip(s);
    if s == "max" {
        return Ok(None);
    }
    let (v, rest) = strtoull(s);
    let v = v.unwrap_or(0);
    if v == 0 && rest.len() == s.len() && !s.starts_with('0') {
        // `memparse` stops at once: nothing it took is a number.
        if !matches!(
            rest.as_bytes().first(),
            Some(b'k' | b'K' | b'm' | b'M' | b'g' | b'G' | b't' | b'T' | b'p' | b'P' | b'e' | b'E')
        ) {
            return Err(LxError::EINVAL);
        }
    }
    let (shift, rest) = match rest.as_bytes().first() {
        Some(b'k' | b'K') => (10, &rest[1..]),
        Some(b'm' | b'M') => (20, &rest[1..]),
        Some(b'g' | b'G') => (30, &rest[1..]),
        Some(b't' | b'T') => (40, &rest[1..]),
        Some(b'p' | b'P') => (50, &rest[1..]),
        Some(b'e' | b'E') => (60, &rest[1..]),
        _ => (0, rest),
    };
    if !rest.is_empty() {
        return Err(LxError::EINVAL);
    }
    let bytes = v
        .checked_shl(shift)
        .filter(|b| b >> shift == v)
        .unwrap_or(u64::MAX);
    let page = crate::cgroup::PAGE as u64;
    Ok(Some(bytes / page * page))
}

/// The number `max` stands for in `cgroup.max.*`, or its value.
pub fn max_or_int(s: &str) -> LxResult<Option<u64>> {
    let s = strstrip(s);
    if s == "max" {
        return Ok(None);
    }
    let v = kstrtoint(s)?;
    if v < 0 {
        return Err(LxError::ERANGE);
    }
    Ok(Some(v as u64))
}

/// `max` or the number, as files show limits.
pub fn show_max(v: Option<u64>) -> alloc::string::String {
    match v {
        None => alloc::string::String::from("max\n"),
        Some(v) => alloc::format!("{}\n", v),
    }
}

/// `cgroup.subtree_control`: the controllers to give and to take away.
pub fn parse_subtree_control(text: &str) -> LxResult<(Controllers, Controllers)> {
    let mut enable = Controllers::empty();
    let mut disable = Controllers::empty();
    for tok in text.split([' ', '\t', '\n']) {
        if tok.is_empty() {
            continue;
        }
        let (on, name) = if let Some(n) = tok.strip_prefix('+') {
            (true, n)
        } else if let Some(n) = tok.strip_prefix('-') {
            (false, n)
        } else {
            return Err(LxError::EINVAL);
        };
        let c = Controllers::by_name(name).ok_or(LxError::EINVAL)?;
        if on {
            enable |= c;
            disable -= c;
        } else {
            disable |= c;
            enable -= c;
        }
    }
    Ok((enable, disable))
}

/// `cpu.max`: `$MAX $PERIOD` or `$MAX`, against the current period
/// (`cpu_period_quota_parse` and `tg_set_cfs_bandwidth`'s bounds).
pub fn parse_cpu_max(text: &str, period: u64) -> LxResult<(Option<u64>, u64)> {
    let mut it = text.split_ascii_whitespace();
    let tok = it.next().ok_or(LxError::EINVAL)?;
    let period = match it.next() {
        Some(p) => {
            let (v, rest) = strtoull(p);
            if !rest.is_empty() {
                return Err(LxError::EINVAL);
            }
            v.ok_or(LxError::EINVAL)?
        }
        None => period,
    };
    let quota = if tok == "max" {
        None
    } else {
        Some(kstrtoull(tok)?)
    };
    if !(1000..=1_000_000).contains(&period) {
        return Err(LxError::EINVAL);
    }
    if quota.is_some_and(|q| !(1000..=(1u64 << 44)).contains(&q)) {
        return Err(LxError::EINVAL);
    }
    Ok((quota, period))
}

/// A CPU or memory-node list (`cpulist_parse`), each within `0..count`.
pub fn check_cpulist(text: &str, count: usize) -> LxResult<()> {
    let text = strstrip(text);
    if text.is_empty() {
        return Ok(());
    }
    for part in text.split(',') {
        let (a, b) = match part.split_once('-') {
            Some((a, b)) => (a, b),
            None => (part, part),
        };
        let a: usize = a.parse().map_err(|_| LxError::EINVAL)?;
        let b: usize = b.parse().map_err(|_| LxError::EINVAL)?;
        if a > b {
            return Err(LxError::EINVAL);
        }
        if b >= count {
            return Err(LxError::EINVAL);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kstrto_reads_as_linux_does() {
        assert_eq!(kstrtoint("1"), Ok(1));
        assert_eq!(kstrtoint("+1"), Ok(1));
        assert_eq!(kstrtoint("1\n"), Ok(1));
        assert_eq!(kstrtoint("0x10"), Ok(16));
        assert_eq!(kstrtoint("010"), Ok(8));
        assert_eq!(kstrtoint("-3"), Ok(-3));
        assert_eq!(kstrtoint("-+1"), Err(LxError::EINVAL));
        assert_eq!(kstrtoint("1abc"), Err(LxError::EINVAL));
        assert_eq!(kstrtoint("1 1"), Err(LxError::EINVAL));
        assert_eq!(kstrtoint("\n"), Err(LxError::EINVAL));
        assert_eq!(kstrtoint("abc"), Err(LxError::EINVAL));
        assert_eq!(kstrtoint("99999999999"), Err(LxError::ERANGE));
        assert_eq!(strstrip(" \t0\n"), "0");
    }

    #[test]
    fn memparse_takes_suffixes_and_rounds_to_pages() {
        assert_eq!(memparse_max("max"), Ok(None));
        assert_eq!(memparse_max("100M"), Ok(Some(104857600)));
        assert_eq!(memparse_max("256k"), Ok(Some(262144)));
        assert_eq!(memparse_max("5096"), Ok(Some(4096)));
        assert_eq!(memparse_max("-1"), Err(LxError::EINVAL));
        assert_eq!(memparse_max("abc"), Err(LxError::EINVAL));
        assert_eq!(memparse_max("100xyz"), Err(LxError::EINVAL));
        assert_eq!(memparse_max("abc100"), Err(LxError::EINVAL));
    }

    #[test]
    fn subtree_control_and_cpu_max() {
        let (e, d) = parse_subtree_control("+pids -memory").unwrap();
        assert_eq!(e, Controllers::PIDS);
        assert_eq!(d, Controllers::MEMORY);
        assert_eq!(parse_subtree_control("pids"), Err(LxError::EINVAL));
        assert_eq!(parse_subtree_control("+bogus"), Err(LxError::EINVAL));
        assert_eq!(parse_cpu_max("20000 100000", 1), Ok((Some(20000), 100000)));
        assert_eq!(parse_cpu_max("20000", 500000), Ok((Some(20000), 500000)));
        assert_eq!(parse_cpu_max("max 500000", 1), Ok((None, 500000)));
        assert_eq!(parse_cpu_max("abc 100000", 1), Err(LxError::EINVAL));
        assert_eq!(check_cpulist("0-1", 2), Ok(()));
        assert_eq!(check_cpulist("2", 2), Err(LxError::EINVAL));
    }
}
