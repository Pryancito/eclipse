//! Criteria: which notifications a section of the config is about, and how a
//! style is built out of the sections that match.
//!
//! A criteria is the `[field=value field2=value2]` header of a section. A
//! notification is compared to the fields of each one in turn; when every
//! field matches, the section's options are laid over the style built so
//! far. Fields a criteria does not name are not looked at, a notification can
//! match any number of criteria, and the **last** section to set an option is
//! the one that wins.
//!
//! Two passes, as in mako
//! ---------------------
//! Some fields are about the notification itself (`app-name`, `urgency`,
//! `body~`...) and can be matched as soon as it arrives. Others — `grouped`,
//! `group-index`, `hidden`, `output`, `anchor` — are about *where it ended
//! up*, which is only known once the first pass has decided the grouping and
//! the anchor. So the first pass applies the sections with none of those
//! fields, placement happens ([`super::place`]), and the second pass applies
//! all of them again, this time with the placement in hand. A second-pass
//! criteria may not move the notification (see [`Criteria::touches_grouping`]):
//! there are two passes, not a loop.

use super::config::{Config, Section};
use super::{Anchor, Notification, Style, Urgency};
use regex_lite::Regex;

/// A compiled `summary~` or `body~`, with the text it came from so two
/// criteria can still be compared and printed.
#[derive(Clone, Debug)]
pub struct Pattern {
    pub src: String,
    re: Regex,
}

impl Pattern {
    pub fn is_match(&self, text: &str) -> bool {
        self.re.is_match(text)
    }
}

impl PartialEq for Pattern {
    fn eq(&self, other: &Pattern) -> bool {
        self.src == other.src
    }
}

impl Eq for Pattern {}

/// Compiles a criteria's regular expression.
///
/// mako takes a POSIX extended regular expression; this takes `regex-lite`'s
/// syntax, which is the same thing for everything a notification criteria
/// does (classes, anchors, alternation, repetition) and refuses the two
/// things POSIX has and it does not, back-references and look-around.
pub fn regex(src: &str) -> Result<Pattern, String> {
    match Regex::new(src) {
        Ok(re) => Ok(Pattern {
            src: src.to_string(),
            re,
        }),
        Err(e) => Err(format!("«{src}» no es una expresión regular: {e}")),
    }
}

/// One field of a criteria.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Field {
    AppName(String),
    AppIcon(String),
    Summary(String),
    SummaryRe(Pattern),
    Body(String),
    BodyRe(Pattern),
    Category(String),
    DesktopEntry(String),
    Urgency(Urgency),
    Actionable(bool),
    Expiring(bool),
    /// Only applies while this mode is on; see `avisosctl mode`.
    Mode(String),
    // Second pass, once the placement is known:
    Grouped(bool),
    GroupIndex(i32),
    /// The placeholder card that stands for everything past `max-visible`.
    Hidden(bool),
    Output(String),
    Anchor(Anchor),
}

impl Field {
    /// Whether this field is only known once the notification has been
    /// placed.
    pub fn second_pass(&self) -> bool {
        matches!(
            self,
            Field::Grouped(_)
                | Field::GroupIndex(_)
                | Field::Hidden(_)
                | Field::Output(_)
                | Field::Anchor(_)
        )
    }
}

/// Where a notification ended up, which the second pass matches against.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pass2 {
    pub grouped: bool,
    /// Its place inside its group, `-1` when it is not grouped.
    pub group_index: i32,
    pub output: String,
    pub anchor: Anchor,
}

/// The fields a section is about. An empty one matches everything, which is
/// what the global options are.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Criteria {
    pub fields: Vec<Field>,
    /// A header that did not parse: it matches nothing at all, so its
    /// options never reach a notification.
    pub broken: bool,
}

impl Criteria {
    pub fn always() -> Criteria {
        Criteria::default()
    }

    pub fn never() -> Criteria {
        Criteria {
            fields: Vec::new(),
            broken: true,
        }
    }

    pub fn of(fields: Vec<Field>) -> Criteria {
        Criteria {
            fields,
            broken: false,
        }
    }

    /// Whether any of its fields is only known after the placement.
    pub fn is_second_pass(&self) -> bool {
        self.fields.iter().any(Field::second_pass)
    }

    /// Whether it matches on the grouping, which is what forbids it from
    /// changing `anchor`, `output` or `group-by`.
    pub fn touches_grouping(&self) -> bool {
        self.fields
            .iter()
            .any(|f| matches!(f, Field::Grouped(_) | Field::GroupIndex(_)))
    }

    /// Whether it is about the placeholder card rather than a notification.
    pub fn is_hidden(&self) -> bool {
        self.fields.iter().any(|f| matches!(f, Field::Hidden(true)))
    }

    /// Does this criteria match `n`?
    ///
    /// `pass2` is `None` during the first pass, and a criteria with any
    /// second-pass field does not match then: it is waiting for the
    /// placement. `modes` are the modes that are on right now.
    pub fn matches(&self, n: &Notification, modes: &[String], pass2: Option<&Pass2>) -> bool {
        if self.broken {
            return false;
        }
        // The placeholder's criteria are never about a notification.
        if self.is_hidden() {
            return false;
        }
        self.fields.iter().all(|f| match f {
            Field::AppName(v) => &n.app_name == v,
            Field::AppIcon(v) => &n.app_icon == v,
            Field::Summary(v) => &n.summary == v,
            Field::SummaryRe(re) => re.is_match(&n.summary),
            Field::Body(v) => &n.body == v,
            Field::BodyRe(re) => re.is_match(&n.body),
            Field::Category(v) => &n.category == v,
            Field::DesktopEntry(v) => &n.desktop_entry == v,
            Field::Urgency(u) => n.urgency == *u,
            Field::Actionable(yes) => n.actionable() == *yes,
            Field::Expiring(yes) => expiring(n) == *yes,
            Field::Mode(m) => modes.iter().any(|on| on == m),
            Field::Grouped(yes) => pass2.is_some_and(|p| p.grouped == *yes),
            Field::GroupIndex(i) => pass2.is_some_and(|p| p.group_index == *i),
            Field::Output(v) => pass2.is_some_and(|p| &p.output == v),
            Field::Anchor(a) => pass2.is_some_and(|p| p.anchor == *a),
            Field::Hidden(_) => false,
        })
    }

    /// Does this criteria match the placeholder that stands for the
    /// notifications past `max-visible`? Only `hidden`, `mode`, `output` and
    /// `anchor` can be said about it: it is not a notification and has no
    /// app, summary or urgency of its own.
    pub fn matches_hidden(&self, modes: &[String], output: &str, anchor: Anchor) -> bool {
        if self.broken || !self.is_hidden() {
            return false;
        }
        self.fields.iter().all(|f| match f {
            Field::Hidden(yes) => *yes,
            Field::Mode(m) => modes.iter().any(|on| on == m),
            Field::Output(v) => v == output,
            Field::Anchor(a) => *a == anchor,
            _ => false,
        })
    }
}

/// Whether a notification goes away on its own, which is mako's `expiring`.
///
/// Read off the notification alone — the client's timeout, and the urgency's
/// when it gave none — because a criteria is what decides `default-timeout`
/// and a field that depended on it could not be matched before it was known.
pub fn expiring(n: &Notification) -> bool {
    match n.timeout_ms {
        Some(0) => false,
        Some(_) => true,
        None => n.urgency.default_timeout_ms().is_some(),
    }
}

/// The style of `n`: every section whose criteria match, in order.
pub fn resolve(cfg: &Config, n: &Notification, modes: &[String], pass2: Option<&Pass2>) -> Style {
    let mut style = Style::default();
    for s in &cfg.sections {
        if s.criteria.matches(n, modes, pass2) {
            s.patch.apply(&mut style);
        }
    }
    style
}

/// The style of the placeholder card.
pub fn resolve_hidden(cfg: &Config, modes: &[String], output: &str, anchor: Anchor) -> Style {
    let mut style = Style::default();
    for s in &cfg.sections {
        let global = s.criteria.fields.is_empty() && !s.criteria.broken;
        if global || s.criteria.matches_hidden(modes, output, anchor) {
            s.patch.apply(&mut style);
        }
    }
    // The placeholder is one line that says how many are behind it; a
    // notification's format would print an app and a body it does not have.
    // The word beside the number is the bar's, in the session's language.
    if !cfg
        .sections
        .iter()
        .any(|s: &Section| s.criteria.is_hidden() && s.patch.format.is_some())
    {
        style.format = "+%h".to_string();
    }
    style.invisible = false;
    style
}

#[cfg(test)]
#[path = "criteria_tests.rs"]
mod tests;
