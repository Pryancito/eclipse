//! Placement: which cards are on screen, in which order, grouped with which,
//! and what stands for the ones that did not fit.
//!
//! This is the step between the two passes of [`super::criteria`]. It takes
//! the notifications and the first-pass styles (which is where `group-by`,
//! `output`, `anchor` and `sort` come from), and answers with the stack the
//! bar draws:
//!
//! 1. **Group.** Two notifications are in the same group when they are on the
//!    same output and anchor and every field of `group-by` is exactly equal.
//!    With no `group-by` nothing groups, which is the default.
//! 2. **Sort.** `sort=-time` (the default) is newest first; `+time` oldest
//!    first; `±priority` puts the critical ones at one end and orders by time
//!    inside each urgency. A group travels together, at the place of its
//!    best member.
//! 3. **The second pass**, now that `grouped` and `group-index` are known.
//!    The implicit `[grouped]` criteria makes every member of a group
//!    invisible and `[group-index=0]` brings the first one back, which is why
//!    a group shows as one card with `(%g)` in front.
//! 4. **Cut to `max-visible`.** What is left over is counted and a
//!    placeholder card says how many: `%h` of `%t`.
//!
//! Grouping happens once and not again: a second-pass criteria cannot move a
//! notification (see `Criteria::touches_grouping`), so there is no second
//! round to run.

use super::config::Config;
use super::criteria::{resolve, resolve_hidden, Pass2};
use super::{Notification, Style, Urgency};

/// One notification, placed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    /// Which notification this is, as an index into what was handed in.
    pub index: usize,
    /// Its group; a notification that groups with nobody has one of its own.
    pub group: usize,
    /// Its place inside its group, `-1` when it is not grouped at all.
    pub group_index: i32,
    /// How many notifications are in its group, `1` when it is alone.
    pub group_len: usize,
    /// Whether it is drawn. A group's members past the first are not, and
    /// neither is anything past `max-visible` or anything a `mode` hides.
    pub visible: bool,
    pub style: Style,
}

/// The whole stack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Laid {
    /// Every notification, in the order the stack draws them.
    pub items: Vec<Item>,
    /// How many would have been drawn but did not fit under `max-visible`.
    pub hidden: usize,
    /// How many notifications there are in all, which is `%t`.
    pub total: usize,
    /// The style of the placeholder card, when there is one to draw.
    pub placeholder: Option<Style>,
}

impl Laid {
    /// The items that are actually drawn, in order.
    pub fn visible(&self) -> impl Iterator<Item = &Item> {
        self.items.iter().filter(|i| i.visible)
    }
}

/// What a notification is sorted by: its urgency (when `sort` says
/// priority) and when it arrived.
fn key(n: &Notification, by_priority: bool) -> (u8, u64) {
    (if by_priority { n.urgency.as_byte() } else { 0 }, n.when_ms)
}

/// Places `notes` under `cfg`. `modes` are the modes that are on.
pub fn lay_out(cfg: &Config, notes: &[Notification], modes: &[String]) -> Laid {
    // ── first pass: the look, and with it where each one goes ──
    let first: Vec<Style> = notes.iter().map(|n| resolve(cfg, n, modes, None)).collect();

    // ── grouping ──
    // The key is the output, the anchor and every `group-by` field; a
    // notification whose style groups by nothing is its own group.
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut keys: Vec<Option<(String, &'static str, Vec<String>)>> = Vec::new();
    for (i, n) in notes.iter().enumerate() {
        let style = &first[i];
        let gkey = (!style.group_by.is_empty()).then(|| {
            (
                style.output.clone(),
                style.anchor.as_str(),
                style.group_by.iter().map(|f| f.of(n)).collect::<Vec<_>>(),
            )
        });
        match gkey
            .as_ref()
            .and_then(|k| keys.iter().position(|other| other.as_ref() == Some(k)))
        {
            Some(g) => groups[g].push(i),
            None => {
                groups.push(vec![i]);
                keys.push(gkey);
            }
        }
    }

    // ── sorting ──
    let sort = cfg.sort;
    let mut order: Vec<usize> = (0..groups.len()).collect();
    // Inside a group the members keep the same order as the stack itself, so
    // a group's first card is the one the stack would have shown first.
    for g in groups.iter_mut() {
        g.sort_by_key(|&i| key(&notes[i], sort.by_priority));
        if sort.descending {
            g.reverse();
        }
    }
    order.sort_by_key(|&g| key(&notes[groups[g][0]], sort.by_priority));
    if sort.descending {
        order.reverse();
    }

    // ── second pass, and the cut to max-visible ──
    let mut items: Vec<Item> = Vec::new();
    for (place, &g) in order.iter().enumerate() {
        let members = &groups[g];
        let grouped = members.len() > 1;
        for (gi, &i) in members.iter().enumerate() {
            let pass2 = Pass2 {
                grouped,
                group_index: if grouped { gi as i32 } else { -1 },
                output: first[i].output.clone(),
                anchor: first[i].anchor,
            };
            let style = resolve(cfg, &notes[i], modes, Some(&pass2));
            items.push(Item {
                index: i,
                group: place,
                group_index: pass2.group_index,
                group_len: members.len(),
                visible: !style.invisible,
                style,
            });
        }
    }

    // `max-visible` counts the cards that would be drawn; the members of a
    // group that the `[grouped]` criteria already took off the screen are
    // not cards and do not count against it.
    //
    // It is read off the global section and not off each card's style: it is
    // a property of the stack, and one notification cannot be the one that
    // decides how many of its neighbours fit. mako reads it the same way.
    let max = cfg.base_style().max_visible;
    let mut shown = 0usize;
    let mut hidden = 0usize;
    for item in items.iter_mut() {
        if !item.visible {
            continue;
        }
        if max >= 0 && shown >= max as usize {
            item.visible = false;
            hidden += 1;
            continue;
        }
        shown += 1;
    }

    let placeholder = (hidden > 0).then(|| {
        let (output, anchor) = items
            .first()
            .map(|i| (i.style.output.clone(), i.style.anchor))
            .unwrap_or_default();
        resolve_hidden(cfg, modes, &output, anchor)
    });

    Laid {
        items,
        hidden,
        total: notes.len(),
        placeholder,
    }
}

/// Whether anything at all would be drawn: a mode that hides everything (a
/// «no molestar») answers false, and that is what the bar's chip shows
/// instead of a card.
pub fn silent(laid: &Laid) -> bool {
    laid.items.iter().all(|i| !i.visible) && laid.placeholder.is_none()
}

/// The most urgent notification on screen, which is what the chip colours
/// itself with.
pub fn loudest(laid: &Laid, notes: &[Notification]) -> Option<Urgency> {
    laid.visible()
        .filter_map(|i| notes.get(i.index))
        .map(|n| n.urgency)
        .max()
}

#[cfg(test)]
#[path = "place_tests.rs"]
mod tests;
