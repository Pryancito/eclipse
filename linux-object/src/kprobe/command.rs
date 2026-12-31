//! The language of `kprobe_events` (`Documentation/trace/kprobetrace.rst`,
//! `trace_kprobe_create`): what one line of it asks for.
//!
//! ```text
//! p[:[GRP/][EVENT]] [MOD:]SYM[+offs] [FETCHARGS]   a probe on SYM's entry
//! r[MAXACTIVE][:[GRP/][EVENT]] [MOD:]SYM[+0]       a probe on its return
//! -:[GRP/][EVENT]                                  take a probe away
//! ```
//!
//! Pure text in, a [`Command`] or an errno out, so the host tests read every
//! rule. What a line names is looked up afterwards ([`super::site_named`]).

use crate::error::LxError;
use alloc::string::{String, ToString};

/// `MAX_EVENT_NAME_LEN`.
pub const MAX_EVENT_NAME_LEN: usize = 64;
/// `KPROBE_EVENT_SYSTEM`: the group of a probe that names none.
pub const DEFAULT_GROUP: &str = "kprobes";

/// One line of `kprobe_events`.
#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    /// `p:...`: a probe on the entry of `symbol`.
    Add {
        group: String,
        event: String,
        symbol: String,
    },
    /// `-:...`: take the probe away. No group matches the event in any.
    Remove {
        group: Option<String>,
        event: String,
    },
}

/// `is_good_name`: a C identifier.
pub fn is_good_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `traceprobe_parse_event_name`: `[GRP/][EVENT]` after the `:`, either part
/// possibly missing.
fn group_and_event(spec: &str) -> Result<(Option<&str>, Option<&str>), LxError> {
    let (group, event) = match spec.split_once('/') {
        Some((g, e)) => {
            if g.is_empty() || !is_good_name(g) || g.len() >= MAX_EVENT_NAME_LEN {
                return Err(LxError::EINVAL);
            }
            (Some(g), e)
        }
        None => (None, spec),
    };
    if event.is_empty() {
        // `p:grp/` names a group and no event: Linux refuses it.
        return if group.is_some() {
            Err(LxError::EINVAL)
        } else {
            Ok((None, None))
        };
    }
    if !is_good_name(event) || event.len() >= MAX_EVENT_NAME_LEN {
        return Err(LxError::EINVAL);
    }
    Ok((group, Some(event)))
}

/// One line, comments and blank space already taken off ([`lines`]).
pub fn parse(line: &str) -> Result<Command, LxError> {
    let mut words = line.split_ascii_whitespace();
    let head = words.next().ok_or(LxError::EINVAL)?;
    let (kind, spec) = match head.split_once(':') {
        Some((k, s)) => (k, Some(s)),
        None => (head, None),
    };
    match kind {
        "-" => {
            // `-:EVENT` and nothing else on the line.
            let spec = spec.ok_or(LxError::EINVAL)?;
            if words.next().is_some() {
                return Err(LxError::EINVAL);
            }
            let (group, event) = group_and_event(spec)?;
            Ok(Command::Remove {
                group: group.map(ToString::to_string),
                event: event.ok_or(LxError::EINVAL)?.to_string(),
            })
        }
        "p" => {
            let (group, event) = match spec {
                Some(s) => group_and_event(s)?,
                None => (None, None),
            };
            let place = words.next().ok_or(LxError::EINVAL)?;
            // Fetch arguments read registers and memory of the probed
            // function: none is offered (see the module's docs).
            if words.next().is_some() {
                return Err(LxError::EINVAL);
            }
            let symbol = symbol_of(place)?;
            let event = match event {
                Some(e) => e.to_string(),
                // `p_<sym>_<offs>`, as `trace_kprobe_create` names one.
                None => format!("p_{}_0", symbol),
            };
            if event.len() >= MAX_EVENT_NAME_LEN {
                return Err(LxError::EINVAL);
            }
            Ok(Command::Add {
                group: group.unwrap_or(DEFAULT_GROUP).to_string(),
                event,
                symbol: symbol.to_string(),
            })
        }
        // Return probes (`r`, `r16`) and everything else.
        _ => Err(LxError::EINVAL),
    }
}

/// The function a probe's place names: `SYM` or `SYM+0`. An offset into a
/// function is a place inside it, which no probe point here has; a module
/// is one this kernel has none of; a bare address names no function by
/// name.
fn symbol_of(place: &str) -> Result<&str, LxError> {
    if place.contains(':') {
        return Err(LxError::ENOENT);
    }
    let symbol = match place.split_once('+') {
        Some((sym, off)) => {
            let zero = match off.strip_prefix("0x").or_else(|| off.strip_prefix("0X")) {
                Some(hex) => u64::from_str_radix(hex, 16),
                None => off.parse::<u64>(),
            }
            .map_err(|_| LxError::EINVAL)?;
            if zero != 0 {
                return Err(LxError::EINVAL);
            }
            sym
        }
        None => place,
    };
    if !is_good_name(symbol) {
        return Err(LxError::EINVAL);
    }
    Ok(symbol)
}

/// The commands of one `write(2)`: one per line, a `#` to the end of its
/// line is a comment, and blank lines are nothing.
pub fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.split('\n')
        .map(|l| l.split_once('#').map_or(l, |(code, _)| code).trim())
        .filter(|l| !l.is_empty())
}
