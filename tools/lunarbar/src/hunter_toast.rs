//! hunter's notifications on the desktop: cards that pop up in the corner
//! above the bar, one per alert, with its buttons.
//!
//! What an alert is, where they come from and what their buttons run is
//! `lunarbar::hunter_notify`'s; this is the panel side — a layer surface of
//! its own on the overlay layer, the cards drawn on it, the clicks, and the
//! clock that takes them down. Its own file because `main.rs` is at its size
//! ceiling (see `xtask/src/tamano.rs`), and a child module of the binary
//! because the palette, the canvas and `State` are the binary's.
//!
//! One surface for the whole stack, not one per card: the cards come and go
//! together often (a burst of events, a click), and one surface is one
//! configure to wait for instead of one per card.
//!
//! What this file decides and what it does not
//! -------------------------------------------
//! Since AVISOS became a notifier of mako's shape, none of this file's
//! constants decide how a card looks any more: `lunarbar::avisos` reads the
//! user's configuration and answers, for every card, a [`Style`] — its width,
//! its colours, its padding, its text, how long it stays, what each click
//! means — and which cards are on screen at all (grouping, `sort`,
//! `max-visible`, the modes). This file is what is left once that is taken
//! out: the surface, the pixels, the pointer and the clock.
//!
//! The constants below are what a style does not say: the shadow gutter, the
//! glyph grid and the two buttons the bar draws itself.

use super::*;
use lunarbar::avisos::{self, alerta, ctl, format as avfmt, place, Act, IconLocation, Style};
use lunarbar::hunter_notify::{self as notify, Alert, Severity};
use std::cell::RefCell;
use std::collections::HashSet;
use std::path::Path;
use std::rc::Rc;
use tiny_skia::Pixmap;

/// Udata marker for the notification surface and its buffers.
#[derive(Clone, Copy)]
pub(super) struct ToastId;

/// Body lines a card shows before cutting, when the style's `height` does
/// not say otherwise.
const BODY_LINES: usize = 3;
/// Kernel events ignored for the session, at most (a flood of distinct
/// events must not grow the set without end).
const MAX_MUTED: usize = 64;

/// The shadow gutter around the whole stack, inside the surface.
const M: i32 = POPUP_SHADOW;
const LINE: i32 = GLYPH_H + 4;
const BTN_H: i32 = 24;
const MORE_H: i32 = 24;
const CLOSE: i32 = 20;
/// The gap between a card's icon and its text.
const ICON_GAP: i32 = 8;

/// Where a card came from, which is what its buttons have to answer.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Source {
    /// The kernel's event ring. `key` is the event's text: ignoring mutes it.
    Kernel { key: String },
    /// A file in the spool, answered there when the card goes.
    Spool { id: String },
}

#[derive(Clone, Debug)]
pub(super) struct Toast {
    /// Its number for the whole session, which is what `avisosctl` names and
    /// what `%i` prints. Never reused, so an order that names one cannot
    /// land on the card that took its place.
    id: u32,
    alert: Alert,
    source: Source,
    /// The same kernel event again while its card was up: one card, counted.
    count: u32,
    /// Set when the card first shows, so a card waiting behind others does
    /// not time out unseen.
    deadline: Option<Instant>,
    /// When it arrived, in milliseconds since the epoch: what `sort` orders
    /// by, and what a group keeps its members in order by.
    when_ms: u64,
}

impl Default for Toast {
    fn default() -> Toast {
        Toast {
            id: 0,
            alert: Alert::default(),
            source: Source::Kernel { key: String::new() },
            count: 1,
            deadline: None,
            when_ms: now_ms(),
        }
    }
}

/// Milliseconds since the epoch, which is the stamp the engine sorts by.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// What a click on the surface lands on. Cards are indexed into `list`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Hit {
    Action(usize, usize),
    Close(usize),
    /// The card itself, away from its buttons: what `on-button-left` and the
    /// other bindings answer.
    Card(usize),
    More,
}

/// The ARGB surface the stack draws into; same double buffering as the
/// tooltip's.
struct Surf {
    surface: wl_surface::WlSurface,
    layer: ZwlrLayerSurfaceV1,
    /// The size asked for; the configure answers it.
    want: (u32, u32),
    width: u32,
    height: u32,
    scale: u32,
    map: *mut u8,
    map_len: usize,
    buffers: [Option<wl_buffer::WlBuffer>; BUFFERS],
    busy: [bool; BUFFERS],
    next: usize,
    generation: u64,
}

impl Drop for Surf {
    fn drop(&mut self) {
        for b in self.buffers.iter().flatten() {
            b.destroy();
        }
        if !self.map.is_null() {
            unsafe { libc::munmap(self.map as *mut libc::c_void, self.map_len) };
        }
        self.layer.destroy();
        self.surface.destroy();
    }
}

#[derive(Default)]
pub(super) struct Toasts {
    /// The user's configuration, read once at startup.
    pub(super) cfg: avisos::Config,
    /// The modes that are on, which `[mode=…]` criteria match.
    pub(super) modes: Vec<String>,
    /// False until the configuration has been read off the disk.
    loaded: bool,
    /// The last number handed out to a card.
    last_id: u32,
    /// The state file as it was last written, so a tick that changed
    /// nothing writes nothing.
    state: String,
    /// Oldest first; the newest [`VISIBLE`] are on screen, newest at the
    /// bottom, nearest the bar.
    list: Vec<Toast>,
    /// The newest ring event already turned into a card (or seen at startup,
    /// which shows nothing: the backlog is what the menu and the window are
    /// for), `None` before the first read.
    last_seq: Option<u64>,
    primed: bool,
    muted: HashSet<String>,
    surf: Option<Surf>,
    hits: Vec<(i32, i32, i32, i32, Hit)>,
    hover: Option<Hit>,
    pub(super) pointer_in: bool,
    /// The list changed since the surface last drew it.
    dirty: bool,
    /// History entries the user has not looked at yet, for the bar's chip.
    pub(super) unseen: usize,
    /// The icons the cards draw, decoded and scaled once. Its own cache and
    /// not the taskbar's: the bar's belongs to the event loop's own
    /// `IconCache` in `main.rs`, this file only has `&self` at the point the
    /// plan is made, and a stack of cards asks for a handful of names where
    /// the taskbar asks for one per window.
    icons: RefCell<IconCache>,
}

/// The color of a severity: the stripe, the shield and the first button.
fn sev_color(s: Severity) -> Rgb {
    match s {
        Severity::Crit => pal().warn,
        // KDE's and Windows' warning amber; the palettes have no amber of
        // their own, and red would make every warning read as critical.
        Severity::Warn => (0xf6, 0x74, 0x00),
        Severity::Info => pal().accent,
    }
}

/// Cut `s` into at most `lines` lines of `w` pixels, at spaces when it can,
/// marking a cut at the end.
fn wrap(s: &str, w: i32, lines: usize) -> Vec<String> {
    let max = (w / GLYPH_W).max(2) as usize;
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    for word in s.split_whitespace() {
        let mut word = word.to_string();
        loop {
            let need = cur.chars().count() + usize::from(!cur.is_empty()) + word.chars().count();
            if need <= max {
                if !cur.is_empty() {
                    cur.push(' ');
                }
                cur += &word;
                break;
            }
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
                continue;
            }
            // A word longer than a line (a path): break it.
            let head: String = word.chars().take(max).collect();
            word = word.chars().skip(max).collect();
            out.push(head);
            if word.is_empty() {
                break;
            }
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    if out.len() > lines {
        out.truncate(lines);
        let last = out.last_mut().unwrap();
        let keep: String = last.chars().take(max - 1).collect();
        *last = keep + ".";
    }
    out
}

/// One card the stack is about to draw, as the engine decided it: which
/// toast it is, how it looks, what it says and how long it may stay.
pub(super) struct Card {
    /// Which toast it draws, as an index into `Toasts::list`, which is what
    /// a [`Hit`] names.
    idx: usize,
    style: Style,
    severity: Severity,
    /// The program that sent it; empty for hunter's own.
    app: String,
    title: String,
    body: String,
    /// The buttons, as `(index into the alert's actions, label)`.
    actions: Vec<(usize, String)>,
    /// How many notifications its group holds, 1 when it is alone.
    group: usize,
    life: Option<Duration>,
    /// The sender's icon, already scaled to `max-icon-size`; `None` when the
    /// style says `icons=0` or no PNG was found for any of its names.
    icon: Option<Rc<Pixmap>>,
    /// A transfer's progress, 0..=100, drawn as a bar across the card.
    progress: Option<u8>,
}

/// The whole stack for one repaint.
pub(super) struct Plan {
    cards: Vec<Card>,
    /// Cards that did not fit under `max-visible`.
    hidden: usize,
    total: usize,
    /// The style of the "+N" card, when there is one to draw.
    placeholder: Option<Style>,
    /// The global style: the one that places the surface itself.
    base: Style,
}

impl Plan {
    /// Top to bottom. The first card of the list is always the one nearest
    /// the anchor, so at a bottom anchor the list is drawn from the bottom
    /// up — which is how the newest card ends up beside the bar.
    fn in_draw_order(&self) -> Vec<&Card> {
        let mut cards: Vec<&Card> = self.cards.iter().collect();
        if self.base.anchor.from_bottom() {
            cards.reverse();
        }
        cards
    }
}

/// Body lines a card has room for. The style's `height` is a ceiling on the
/// card without its program line; `0`, which is the default, is the three
/// lines the bar has always drawn.
fn body_lines(style: &Style, buttons: bool) -> usize {
    if style.height <= 0 {
        return BODY_LINES;
    }
    let fixed = style.padding.vertical() + LINE + if buttons { 8 + BTN_H } else { 0 } - 4;
    (((style.height - fixed) / LINE).max(1)) as usize
}

/// What the icon takes out of the card: its width plus the gap when it sits
/// beside the text, its height plus the gap when it sits over or under it.
/// `(0, 0)` when there is no icon.
fn icon_box(c: &Card) -> (i32, i32) {
    let Some(pm) = c.icon.as_ref() else {
        return (0, 0);
    };
    match c.style.icon_location {
        IconLocation::Left | IconLocation::Right => (pm.width() as i32 + ICON_GAP, 0),
        IconLocation::Top | IconLocation::Bottom => (0, pm.height() as i32 + ICON_GAP),
    }
}

/// The width the card's text has: its own, less its padding and less
/// whatever an icon beside it took.
fn inner_w(c: &Card) -> i32 {
    (c.style.width - c.style.padding.horizontal() - icon_box(c).0).max(1)
}

/// The lines of a card's body, cut to what fits.
fn body_of(c: &Card) -> Vec<String> {
    wrap(
        &c.body,
        inner_w(c),
        body_lines(&c.style, !c.actions.is_empty()),
    )
}

fn card_h(c: &Card) -> i32 {
    let st = &c.style;
    let body = body_of(c).len() as i32;
    // A program's notification says whose it is on a line of its own.
    let app = i32::from(!c.app.is_empty()) * LINE;
    let btns = if c.actions.is_empty() { 0 } else { 8 + BTN_H };
    let text = st.padding.top + app + LINE + body * LINE + btns + st.padding.bottom - 4;
    // An icon over or under the text adds its own band; one beside it only
    // makes the card taller when the text is shorter than the icon.
    let beside = matches!(st.icon_location, IconLocation::Left | IconLocation::Right);
    let icon = match (beside, c.icon.as_ref()) {
        (true, Some(pm)) => st.padding.vertical() + pm.height() as i32,
        _ => 0,
    };
    (text + icon_box(c).1).max(icon)
}

/// The gap between two cards: the bottom margin of one and the top margin of
/// the next, which is how mako's per-notification margin adds up.
fn gap(style: &Style) -> i32 {
    style.margin.top + style.margin.bottom
}

/// The surface size this plan needs.
fn size(plan: &Plan) -> (i32, i32) {
    let width = plan
        .cards
        .iter()
        .map(|c| c.style.width)
        .max()
        .unwrap_or(plan.base.width);
    let cards: i32 = plan.cards.iter().map(card_h).sum();
    let gaps = (plan.cards.len() as i32 - 1).max(0) * gap(&plan.base);
    let more = if plan.hidden > 0 {
        MORE_H + gap(&plan.base)
    } else {
        0
    };
    (width + 2 * M, cards + gaps + more + 2 * M)
}

/// The card's background and its text, which are the look's unless the
/// configuration named a colour.
fn card_colors(style: &Style) -> ((Rgb, f32), (Rgb, f32), Rgb, Rgb) {
    let bg = match style.background {
        Some(c) => (c.as_rgb(), c.alpha()),
        None => (pal().menu_panel, 1.0),
    };
    let border = match style.border {
        Some(c) => (c.as_rgb(), c.alpha()),
        None => (pal().rule, 0.35),
    };
    let (title, body) = match style.text {
        Some(c) => (c.as_rgb(), c.as_rgb()),
        None => (pal().text, pal().muted),
    };
    (bg, border, title, body)
}

/// Paint the stack and return its hitboxes.
fn draw(
    cv: &mut Canvas,
    origin: (i32, i32),
    plan: &Plan,
    hover: Option<Hit>,
) -> Vec<(i32, i32, i32, i32, Hit)> {
    let t = notify::text(i18n::Lang::current());
    let mut hits = Vec::new();
    let x0 = origin.0 + M;
    let mut y = origin.1 + M;
    let width = plan
        .cards
        .iter()
        .map(|c| c.style.width)
        .max()
        .unwrap_or(plan.base.width);
    if let Some(style) = plan.placeholder.as_ref().filter(|_| plan.hidden > 0) {
        let fields = avfmt::Fields::placeholder(plan.hidden, plan.total);
        let mut label = avfmt::card_text(style, &fields);
        // The word beside the number is the bar's, in the session's
        // language — unless the user wrote a format of their own.
        if style.format == "+%h" {
            label = format!("{label} {}", t.more);
        }
        let w = Canvas::text_width(&label) + 24;
        let x = x0 + width - w;
        let bg = if hover == Some(Hit::More) {
            pal().pill_hover
        } else {
            pal().menu_panel
        };
        plate_a(cv, x, y, w, MORE_H, 8, bg, 0.95);
        cv.text(&label, x + 12, y + (MORE_H - GLYPH_H) / 2, pal().muted);
        hits.push((x, y, x + w, y + MORE_H, Hit::More));
        y += MORE_H + gap(&plan.base);
    }
    for card in plan.in_draw_order() {
        let st = &card.style;
        let i = card.idx;
        let h = card_h(card);
        let w = st.width;
        let pad = st.padding;
        let radius = st.border_radius.top;
        let col = sev_color(card.severity);
        let ((bg, bga), (bc, bca), title_col, body_col) = card_colors(st);
        draw_panel(cv, x0, y, w, h, radius);
        let b = st.border_size.clamp(0, 8);
        if b > 0 {
            plate_a(cv, x0, y, w, h, radius, bc, bca);
        }
        plate_a(
            cv,
            x0 + b,
            y + b,
            w - 2 * b,
            h - 2 * b,
            (radius - b).max(0),
            bg,
            bga,
        );
        // A transfer's progress, filled from the left edge across the card.
        // `progress-color` without a colour is the severity's, faint enough
        // to read the text through; `source` paints it opaque, which is what
        // mako's two operators come to here.
        if let Some(v) = card.progress {
            let (pc, pa) = match st.progress {
                Some(c) => (c.as_rgb(), c.alpha()),
                None => (col, 0.25),
            };
            let pa = match st.progress_mode {
                avisos::ProgressMode::Source => 1.0,
                avisos::ProgressMode::Over => pa,
            };
            let full = w - 2 * b;
            let pw = (i64::from(full) * i64::from(v) / 100) as i32;
            if pw > 0 {
                plate_a(
                    cv,
                    x0 + b,
                    y + b,
                    pw,
                    h - 2 * b,
                    (radius - b).max(0),
                    pc,
                    pa,
                );
            }
        }
        // The severity as a stripe down the left edge.
        cv.round_rect(x0 + b, y + 8, 3, h - 16, 1, col);
        // The sender's icon, where `icon-location` puts it. Beside the text
        // it is centred on the card; on the right that is under the close
        // cross, so it starts below it.
        let (slot_w, slot_h) = icon_box(card);
        if let Some(pm) = card.icon.as_ref() {
            let (pw, ph) = (pm.width() as i32, pm.height() as i32);
            let ix = match st.icon_location {
                IconLocation::Left => x0 + pad.left,
                IconLocation::Right => x0 + w - pad.right - pw,
                IconLocation::Top | IconLocation::Bottom => x0 + (w - pw) / 2,
            };
            let iy = match st.icon_location {
                IconLocation::Top => y + pad.top,
                IconLocation::Bottom => y + h - pad.bottom - ph,
                loc => {
                    let top = y + pad.top + i32::from(loc == IconLocation::Right) * CLOSE;
                    let room = (y + h - pad.bottom - ph - top).max(0);
                    top + room / 2
                }
            };
            cv.pixmap(ix, iy, pm);
        }

        // The text block: pushed right by an icon on the left, down by one
        // over it.
        let tx = x0 + pad.left + i32::from(st.icon_location == IconLocation::Left) * slot_w;
        let text_w = inner_w(card);
        let ty = y + pad.top + slot_h * i32::from(st.icon_location == IconLocation::Top);
        let title = card.title.clone();
        let room = text_w - 22 - CLOSE - 6;
        // A program's card: who sent it on the first line, beside a mark in
        // the severity's colour, and the title under it at full width. The
        // shield is hunter's, and a download is not a security event.
        let title_y = if card.app.is_empty() {
            cv.shield_icon(tx, ty, 14, col, true);
            let title = wrap(&title, room, 1).pop().unwrap_or_default();
            cv.text_bold(&title, tx + 22, ty, title_col);
            ty
        } else {
            cv.round_rect(tx + 3, ty + (GLYPH_H - 8) / 2, 8, 8, 1, col);
            let who = wrap(&card.app.to_uppercase(), room, 1)
                .pop()
                .unwrap_or_default();
            cv.text(&who, tx + 22, ty, pal().muted);
            let title = wrap(&title, text_w, 1).pop().unwrap_or_default();
            cv.text_bold(&title, tx, ty + LINE, title_col);
            ty + LINE
        };
        // The close cross.
        let (cx, cy) = (x0 + w - pad.right - CLOSE + 4, ty - 2);
        if hover == Some(Hit::Close(i)) {
            plate(cv, cx, cy, CLOSE, CLOSE, 4, pal().pill_hover);
        }
        cv.text(
            "x",
            cx + (CLOSE - GLYPH_W) / 2,
            cy + (CLOSE - GLYPH_H) / 2,
            pal().dim,
        );
        hits.push((cx, cy, cx + CLOSE, cy + CLOSE, Hit::Close(i)));

        let mut ly = title_y + LINE;
        for line in body_of(card) {
            cv.text(&line, tx, ly, body_col);
            ly += LINE;
        }

        // The buttons, right-aligned, the first one (the producer's main
        // answer) filled in the severity's color.
        if !card.actions.is_empty() {
            let by = ly + 8 - 4;
            let mut bx =
                x0 + w - pad.right - i32::from(st.icon_location == IconLocation::Right) * slot_w;
            for (j, label) in card.actions.iter().rev() {
                let label = wrap(label, 120, 1).pop().unwrap_or_default();
                let bw = Canvas::text_width(&label) + 20;
                bx -= bw;
                let hot = hover == Some(Hit::Action(i, *j));
                let (bgc, fg) = match (*j, hot) {
                    // The primary action is filled with the severity colour.
                    (0, _) => (col, pal().on_accent),
                    (_, true) => (pal().pill_hover, pal().text),
                    _ => (pal().pill, pal().text),
                };
                plate(cv, bx, by, bw, BTN_H, 6, bgc);
                if *j == 0 && hot {
                    plate_a(cv, bx, by, bw, BTN_H, 6, pal().white, 0.15);
                }
                cv.text(&label, bx + 10, by + (BTN_H - GLYPH_H) / 2, fg);
                hits.push((bx, by, bx + bw, by + BTN_H, Hit::Action(i, *j)));
                bx -= 6;
            }
        }
        // The card itself, under everything already named: what the pointer
        // bindings (`on-button-left` and its neighbours) answer. It goes
        // last so the close cross and the buttons win the hit test.
        hits.push((x0, y, x0 + w, y + h, Hit::Card(i)));
        y += h + gap(&plan.base);
    }
    hits
}

/// The bar's notification chip: what came in while you were not looking.
/// Returns its x-range, `(0, 0)` when there was no room.
///
/// It is there whether or not anything is waiting, so the history is always
/// one click away; with something waiting it carries the count, in the
/// accent colour, which is the one thing that should catch the eye.
pub(super) fn draw_notes_badge(
    cv: &mut Canvas,
    rx: &mut i32,
    left_min: i32,
    btn_y: i32,
    btn_h: i32,
    hovered: bool,
    unseen: usize,
) -> (i32, i32) {
    let label = if tecno() { "AVISOS" } else { "avisos" };
    let count = match unseen {
        0 => String::new(),
        n if n > 99 => "99+".to_string(),
        n => n.to_string(),
    };
    let cw = if count.is_empty() {
        0
    } else {
        Canvas::text_width(&count) + 6
    };
    let w = Canvas::text_width(label) + 16 + cw;
    if *rx - w < left_min {
        return (0, 0);
    }
    *rx -= w;
    let pill = if hovered {
        pal().pill_hover
    } else {
        pal().pill
    };
    plate(cv, *rx, btn_y, w, btn_h, 6, pill);
    let ty = btn_y + (btn_h - GLYPH_H) / 2;
    let col = if unseen > 0 { pal().text } else { pal().dim };
    let adv = cv.text(label, *rx + 8, ty, col);
    if !count.is_empty() {
        let gold = if tecno() { TECNO_GOLD } else { pal().accent };
        cv.text_bold(&count, *rx + 8 + adv + 6, ty, gold);
    }
    let hit = (*rx, *rx + w);
    *rx -= 10;
    hit
}

/// What an alert looks like in the history file.
fn entry_of(a: &Alert) -> lunarbar::notes::Entry {
    lunarbar::notes::Entry {
        when: lunarbar::notes::now(),
        severity: a.severity.as_str().to_string(),
        app: if a.app.is_empty() {
            "hunter".to_string()
        } else {
            a.app.clone()
        },
        title: a.title.clone(),
        body: a.body.clone(),
    }
}

impl Toasts {
    /// Read the user's configuration, once.
    ///
    /// A configuration with problems in it is still applied: the lines that
    /// did parse are what the user wanted, and the ones that did not come
    /// back as a card of their own, which is the only place they would ever
    /// be read.
    fn load_config(&mut self) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        self.cfg = avisos::config::load();
        let problems = self.cfg.problems.clone();
        if problems.is_empty() {
            return;
        }
        let t = notify::text(i18n::Lang::current());
        let body = problems
            .iter()
            .take(3)
            .map(|p| p.to_string())
            .collect::<Vec<_>>()
            .join(" · ");
        self.push(Toast {
            alert: Alert {
                severity: Severity::Warn,
                title: t.config_problem.into(),
                body,
                ..Alert::default()
            },
            source: Source::Kernel {
                key: "avisos: config".into(),
            },
            ..Toast::default()
        });
    }

    /// What the engine makes of the stack as it stands: one notification per
    /// card, grouped, sorted and cut to `max-visible`, with the style of
    /// every card that is drawn.
    pub(super) fn plan(&self) -> Plan {
        let notes: Vec<avisos::Notification> = self
            .list
            .iter()
            .map(|t| alerta::notification(t.id, &t.alert, t.when_ms))
            .collect();
        let laid = place::lay_out(&self.cfg, &notes, &self.modes);
        let mut cards = Vec::new();
        for item in laid.items.iter().filter(|i| i.visible) {
            let Some(toast) = self.list.get(item.index) else {
                continue;
            };
            let n = &notes[item.index];
            let text = avfmt::card_text(&item.style, &avfmt::Fields::of(n, item.group_len));
            let (mut title, body) = avfmt::title_and_body(&text);
            // The same kernel event again is one card with a count, not a
            // card each.
            if toast.count > 1 {
                title += &format!("  x{}", toast.count);
            }
            let actions = if item.style.actions {
                toast
                    .alert
                    .actions
                    .iter()
                    .enumerate()
                    .map(|(j, a)| (j, a.label.clone()))
                    .collect()
            } else {
                // `actions=0`: the client asked for buttons and the user
                // said no.
                Vec::new()
            };
            cards.push(Card {
                idx: item.index,
                group: item.group_len,
                icon: self.icon_of(&toast.alert, &item.style),
                progress: toast.alert.progress,
                severity: toast.alert.severity,
                app: toast.alert.app.clone(),
                title,
                body,
                actions,
                life: n
                    .lifetime_ms(&item.style)
                    .map(|ms| Duration::from_millis(ms as u64)),
                style: item.style.clone(),
            });
        }
        Plan {
            cards,
            hidden: laid.hidden,
            total: laid.total,
            placeholder: laid.placeholder,
            base: self.cfg.base_style(),
        }
    }

    /// The icon a card draws, scaled to `max-icon-size`, or `None` when the
    /// style says `icons=0` or nothing on disk answers to any of its names.
    ///
    /// Three names are tried, nearest first: the one the sender gave (the
    /// `app_icon` argument or the `image-path` hint), the basename of its
    /// `.desktop` file (`desktop-entry`), and the program's own name — which
    /// is the same ladder a taskbar button climbs, and the reason a client
    /// that sends no icon at all still gets one.
    ///
    /// `icon-path` is looked in before the icon theme, as mako does: a
    /// directory there holds `NAME.png`.
    fn icon_of(&self, a: &Alert, style: &Style) -> Option<Rc<Pixmap>> {
        if !style.icons {
            return None;
        }
        let size = style.max_icon_size.clamp(1, 256) as u32;
        let mut cache = self.icons.borrow_mut();
        let names = [a.icon.as_str(), a.desktop_entry.as_str(), a.app.as_str()];
        for name in names.into_iter().filter(|n| !n.is_empty()) {
            // A program's name is a title (`Firefox`) and a file's is not,
            // so both spellings are tried; the theme lookup lowercases on
            // its own.
            let lower = name.to_lowercase();
            for dir in style.icon_path.split(':').filter(|d| !d.is_empty()) {
                let dir = dir.trim_end_matches('/');
                for spelling in [name, lower.as_str()] {
                    let path = format!("{dir}/{spelling}.png");
                    if let Some(pm) = cache.get(&path, size) {
                        return Some(pm);
                    }
                }
            }
            if let Some(pm) = cache.get(name, size) {
                return Some(pm);
            }
        }
        None
    }

    /// Write `a` into the notification history, for `lunarnotes` and the
    /// chip, unless the style that matches it says `history=0`. Best
    /// effort: a history that cannot be written must not stop the card.
    fn remember(&self, a: &Alert) {
        let (path, _) = lunarbar::notes::session_paths();
        self.remember_in(&path, a);
    }

    /// The same, against a named history file, which is what the tests use.
    fn remember_in(&self, path: &Path, a: &Alert) {
        let n = alerta::notification(0, a, 0);
        let style = avisos::criteria::resolve(&self.cfg, &n, &self.modes, None);
        if !style.history {
            return;
        }
        let _ = lunarbar::notes::record_max(path, &entry_of(a), self.cfg.max_history);
    }

    /// The orders `avisosctl` left, oldest first, taken out of the
    /// directory as they are read.
    ///
    /// A file that is not an order is skipped and left alone: the directory
    /// is the user's own, and what we did not write is not ours to remove.
    fn take_commands(&self) -> Vec<ctl::Cmd> {
        let (dir, _) = ctl::session_dirs();
        take_commands_in(&dir)
    }

    /// Leave the picture of the stack where `avisosctl list` reads it.
    /// Written only when it changed: this runs on every tick.
    fn write_state(&mut self) {
        let (_, path) = ctl::session_dirs();
        self.write_state_to(&path);
    }

    /// The position in the list of the card `avisosctl` named, or of the
    /// first one on screen when it named none — which is what mako's "the
    /// first notification" means.
    fn find(&self, id: Option<u32>) -> Option<usize> {
        match id {
            Some(id) => self.list.iter().position(|t| t.id == id),
            None => self.plan().in_draw_order().last().map(|c| c.idx),
        }
    }

    /// The next card number.
    fn mint(&mut self) -> u32 {
        self.last_id += 1;
        self.last_id
    }
}

/// The orders waiting in `dir`, oldest first, taken out of it as they are
/// read. A file that is not an order is skipped and left alone: the
/// directory is the user's own, and what we did not write is not ours to
/// remove.
fn take_commands_in(dir: &Path) -> Vec<ctl::Cmd> {
    {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut files: Vec<std::path::PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file())
            .collect();
        files.sort();
        let mut out = Vec::new();
        for path in files {
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Some(cmd) = ctl::decode(&text) else {
                continue;
            };
            let _ = std::fs::remove_file(&path);
            out.push(cmd);
        }
        out
    }
}

impl Toasts {
    /// The picture of the stack, written to `path` only when it changed.
    fn write_state_to(&mut self, path: &Path) {
        let plan = self.plan();
        let visible: std::collections::HashSet<usize> = plan.cards.iter().map(|c| c.idx).collect();
        let snapshot = ctl::Snapshot {
            modes: self.modes.clone(),
            notes: self
                .list
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    let n = alerta::notification(t.id, &t.alert, t.when_ms);
                    let group = plan
                        .cards
                        .iter()
                        .find(|c| c.idx == i)
                        .map(|c| c.group)
                        .unwrap_or(1);
                    ctl::Shown::of(&n, visible.contains(&i), group)
                })
                .collect(),
        };
        let text = ctl::encode_state(&snapshot);
        if text == self.state {
            return;
        }
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        if std::fs::write(&tmp, &text).is_ok() && std::fs::rename(&tmp, path).is_ok() {
            self.state = text;
        }
    }

    /// Add a card, or count it on the one already showing the same event.
    fn push(&mut self, mut t: Toast) {
        if let Some(pos) = self.list.iter().position(|x| x.source == t.source) {
            let mut old = self.list.remove(pos);
            old.count += 1;
            old.deadline = None;
            self.list.push(old);
        } else {
            t.id = self.mint();
            // Once per card, not per repeat: the card counts its repeats.
            self.remember(&t.alert);
            self.list.push(t);
        }
        self.dirty = true;
    }

    /// Take card `i` down, answering its producer.
    fn close(&mut self, i: usize, answer: &str) -> Option<Toast> {
        if i >= self.list.len() {
            return None;
        }
        let t = self.list.remove(i);
        if let Source::Spool { id } = &t.source {
            notify::answer(Path::new(notify::SPOOL), id, t.alert.reply, answer);
        }
        self.dirty = true;
        Some(t)
    }

    /// The ring's new warnings and criticals since the last read become
    /// cards. The status keeps only the newest few, so a burst bigger than
    /// that shows its tail — the shield and the window have the rest.
    fn ingest(&mut self, st: &hunter::Status) {
        let newest = st.recent.first().map(|e| e.seq);
        if !self.primed {
            self.primed = true;
            self.last_seq = newest;
            return;
        }
        let lang = i18n::Lang::current();
        for e in st.recent.iter().rev() {
            if self.last_seq.is_some_and(|last| e.seq <= last) {
                continue;
            }
            self.last_seq = Some(e.seq);
            if self.muted.contains(&e.text) {
                continue;
            }
            self.push(Toast {
                alert: notify::from_event(e, st.sealed, lang),
                source: Source::Kernel {
                    key: e.text.clone(),
                },
                ..Toast::default()
            });
        }
    }

    /// The spool's alerts: new ones become cards, and the cards of the ones
    /// whose file is gone (the producer stopped waiting) go.
    fn ingest_spool(&mut self, pending: Vec<(String, Alert)>) {
        let ids: HashSet<&str> = pending.iter().map(|(id, _)| id.as_str()).collect();
        let before = self.list.len();
        self.list
            .retain(|t| !matches!(&t.source, Source::Spool { id } if !ids.contains(id.as_str())));
        if self.list.len() != before {
            self.dirty = true;
        }
        for (id, alert) in pending {
            let source = Source::Spool { id };
            if self.list.iter().any(|t| t.source == source) {
                continue;
            }
            self.remember(&alert);
            let id = self.mint();
            self.list.push(Toast {
                id,
                alert,
                source,
                ..Toast::default()
            });
            self.dirty = true;
        }
    }

    /// Start the clocks of the cards that just came into view, and take down
    /// the ones whose time is up — not while the pointer is on them.
    ///
    /// Only a card that is actually on screen has a clock: one waiting
    /// behind `max-visible`, or hidden inside a group or by a mode, must not
    /// time out unseen.
    fn expire(&mut self, now: Instant) {
        let plan = self.plan();
        let on_screen: Vec<(usize, Option<Duration>)> =
            plan.cards.iter().map(|c| (c.idx, c.life)).collect();
        if !self.pointer_in {
            let mut done: Vec<usize> = on_screen
                .iter()
                .filter(|(i, _)| {
                    self.list
                        .get(*i)
                        .is_some_and(|t| t.deadline.is_some_and(|d| d <= now))
                })
                .map(|(i, _)| *i)
                .collect();
            // Highest index first, so removing one does not move the next.
            done.sort_unstable_by(|a, b| b.cmp(a));
            for i in done {
                self.close(i, notify::TIMEOUT);
            }
        }
        for (i, life) in self.plan().cards.iter().map(|c| (c.idx, c.life)) {
            let Some(t) = self.list.get_mut(i) else {
                continue;
            };
            if t.deadline.is_none() {
                if let Some(d) = life {
                    t.deadline = Some(now + d);
                }
            }
        }
    }
}

impl State {
    /// After a read of `/proc/hunter` (`refresh_hunter`): its new events.
    pub(super) fn toast_kernel(&mut self) {
        if let Some(st) = self.hunter.as_ref() {
            self.toasts.ingest(st);
        }
    }

    /// An order from `avisosctl`.
    fn toast_command(&mut self, cmd: ctl::Cmd) {
        match cmd {
            ctl::Cmd::Dismiss {
                all,
                group,
                no_history,
                id,
            } => {
                let act = if all {
                    Act::DismissAll
                } else if group {
                    Act::DismissGroup
                } else {
                    Act::Dismiss { no_history }
                };
                // `--no-history` takes back what the card wrote when it
                // appeared; the rest of the history is untouched.
                if no_history {
                    let (path, _) = lunarbar::notes::session_paths();
                    let targets: Vec<Alert> = match (all, self.toasts.find(id)) {
                        (true, _) => self.toasts.list.iter().map(|t| t.alert.clone()).collect(),
                        (false, Some(i)) => self
                            .toasts
                            .list
                            .get(i)
                            .map(|t| t.alert.clone())
                            .into_iter()
                            .collect(),
                        (false, None) => Vec::new(),
                    };
                    for a in targets {
                        let _ = lunarbar::notes::forget(&path, &entry_of(&a));
                    }
                }
                match (all, self.toasts.find(id)) {
                    (true, _) => self.toast_binding(0, &act),
                    (false, Some(i)) => self.toast_binding(i, &act),
                    (false, None) => {}
                }
            }
            ctl::Cmd::Invoke { id, action } => {
                let Some(i) = self.toasts.find(id) else {
                    return;
                };
                let act = match action {
                    Some(key) => Act::InvokeAction(key),
                    None => Act::InvokeDefaultAction,
                };
                self.toast_binding(i, &act);
            }
            ctl::Cmd::Restore => {
                let (path, _) = lunarbar::notes::session_paths();
                let Some(e) = lunarbar::notes::take_newest(&path) else {
                    return;
                };
                let alert = Alert {
                    severity: Severity::parse(&e.severity).unwrap_or_default(),
                    app: if e.app == "hunter" {
                        String::new()
                    } else {
                        e.app
                    },
                    title: e.title,
                    body: e.body,
                    ..Alert::default()
                };
                // It goes back on screen as a card of its own, and not into
                // the history again: it is the entry that just came out of
                // it.
                let id = self.toasts.mint();
                self.toasts.list.push(Toast {
                    id,
                    alert,
                    source: Source::Kernel {
                        key: format!("restore {id}"),
                    },
                    ..Toast::default()
                });
                self.toasts.dirty = true;
            }
            ctl::Cmd::Mode(op) => {
                let mut modes = self.toasts.modes.clone();
                op.apply(&mut modes);
                if modes != self.toasts.modes {
                    self.toasts.modes = modes;
                    self.toasts.dirty = true;
                }
            }
            ctl::Cmd::Reload => {
                self.toasts.loaded = false;
                self.toasts.load_config();
                self.toasts.dirty = true;
            }
        }
    }

    /// Once a tick: the spool, the clocks, and a repaint when anything moved.
    pub(super) fn toast_tick(&mut self, qh: &QueueHandle<State>) {
        // The first tick is where the configuration is read: by then the
        // session's environment is the one the user logged in with.
        self.toasts.load_config();
        for cmd in self.toasts.take_commands() {
            self.toast_command(cmd);
        }
        self.toasts
            .ingest_spool(notify::pending(Path::new(notify::SPOOL)));
        self.toasts.expire(Instant::now());
        let (path, stamp) = lunarbar::notes::session_paths();
        let unseen =
            lunarbar::notes::unseen(&lunarbar::notes::load(&path), lunarbar::notes::seen(&stamp));
        // The bar's chip reads this when it next draws, within the tick.
        self.toasts.unseen = unseen;
        self.toasts.write_state();
        if self.toasts.dirty {
            self.toasts.dirty = false;
            self.toast_sync(qh);
        }
    }

    /// Make the surface match the list: gone when it is empty, created or
    /// resized when its size changed (the configure that answers paints it),
    /// repainted in place otherwise.
    fn toast_sync(&mut self, qh: &QueueHandle<State>) {
        let plan = self.toasts.plan();
        if plan.cards.is_empty() {
            self.toasts.surf = None;
            self.toasts.hits.clear();
            self.toasts.hover = None;
            self.toasts.pointer_in = false;
            return;
        }
        let (w, h) = size(&plan);
        let want = (w as u32, h as u32);
        if let Some(s) = self.toasts.surf.as_mut() {
            if s.want != want {
                s.want = want;
                // Until the configure repaints, the old boxes name cards
                // that may have moved.
                self.toasts.hits.clear();
                s.layer.set_size(want.0, want.1);
                s.surface.commit();
            } else {
                self.toast_render();
            }
            return;
        }
        let (Some(comp), Some(ls)) = (&self.compositor, &self.layer_shell) else {
            return;
        };
        // The bottom bar's output, where the shield is.
        let Some(bar) = self
            .bars
            .iter()
            .find(|b| b.role == Role::Task)
            .or(self.bars.first())
        else {
            return;
        };
        let surface = comp.create_surface(qh, ());
        let base = &plan.base;
        let layer = ls.get_layer_surface(
            &surface,
            Some(&bar.output),
            match base.layer {
                avisos::Layer::Background => zwlr_layer_shell_v1::Layer::Background,
                avisos::Layer::Bottom => zwlr_layer_shell_v1::Layer::Bottom,
                avisos::Layer::Top => zwlr_layer_shell_v1::Layer::Top,
                avisos::Layer::Overlay => zwlr_layer_shell_v1::Layer::Overlay,
            },
            "hunter-notify".into(),
            qh,
            ToastId,
        );
        // The configuration's `anchor`, as the two edges the surface is
        // pinned to. Pinned to neither on an axis is centred on it, which is
        // what naming no edge means to the layer shell.
        let (left, right) = base.anchor.sides();
        let (top, bottom) = base.anchor.ends();
        let mut anchor = Anchor::empty();
        anchor.set(Anchor::Left, left);
        anchor.set(Anchor::Right, right);
        anchor.set(Anchor::Top, top);
        anchor.set(Anchor::Bottom, bottom);
        layer.set_anchor(anchor);
        layer.set_size(want.0, want.1);
        // `outer-margin`, and only on the edges it is anchored to: a margin
        // on a free edge would push a centred stack off centre. Relative to
        // the work area, which already leaves the bar out.
        let om = base.outer_margin;
        layer.set_margin(
            if top { om.top } else { 0 },
            if right { om.right } else { 0 },
            if bottom { om.bottom } else { 0 },
            if left { om.left } else { 0 },
        );
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        surface.commit();
        self.toasts.surf = Some(Surf {
            surface,
            layer,
            want,
            width: 0,
            height: 0,
            scale: bar.scale.clamp(1, 8),
            map: std::ptr::null_mut(),
            map_len: 0,
            buffers: [None, None],
            busy: [false, false],
            next: 0,
            generation: 0,
        });
    }

    /// (Re)allocate the pool after a configure and paint. The same sizing
    /// rules as `configure_tip`.
    fn toast_configure(&mut self, qh: &QueueHandle<State>, w: u32, h: u32) {
        let Some(shm) = self.shm.clone() else {
            return;
        };
        let (w, h) = (w.max(1), h.max(1));
        if matches!(self.toasts.surf.as_ref(), Some(s) if s.width == w && s.height == h && !s.map.is_null())
        {
            self.toast_render();
            return;
        }
        let scale = self.toasts.surf.as_ref().map(|s| s.scale).unwrap_or(1);
        let (bw, bh) = (w.saturating_mul(scale), h.saturating_mul(scale));
        if bw > fill_guard::MAX_BUFFER_DIM
            || bh > fill_guard::MAX_BUFFER_DIM
            || (bw as usize).saturating_mul(bh as usize) > fill_guard::MAX_BUFFER_PIXELS
        {
            eprintln!("lunarbar: notifications {bw}x{bh} too large; skipping");
            return;
        }
        let Some(geom) = lunarbar::proc::pool_geometry(bw, bh) else {
            return;
        };
        let Some((map, fd)) = Self::map_shm_pool(geom.total) else {
            return;
        };
        let generation = self.next_generation();
        let pool = shm.create_pool(fd.as_fd(), geom.total as i32, qh, ());
        let mk = |i: usize| {
            pool.create_buffer(
                (i * geom.frame_size) as i32,
                bw as i32,
                bh as i32,
                geom.stride as i32,
                wl_shm::Format::Argb8888,
                qh,
                (ToastId, i, generation),
            )
        };
        let buffers = [Some(mk(0)), Some(mk(1))];
        pool.destroy();
        let Some(s) = self.toasts.surf.as_mut() else {
            unsafe { libc::munmap(map as *mut libc::c_void, geom.total) };
            return;
        };
        for b in s.buffers.iter_mut() {
            if let Some(b) = b.take() {
                b.destroy();
            }
        }
        if !s.map.is_null() {
            unsafe { libc::munmap(s.map as *mut libc::c_void, s.map_len) };
        }
        s.width = w;
        s.height = h;
        s.map = map;
        s.map_len = geom.total;
        s.buffers = buffers;
        s.busy = [false, false];
        s.next = 0;
        s.generation = generation;
        if s.surface.version() >= 3 {
            s.surface.set_buffer_scale(scale as i32);
        }
        self.toast_render();
    }

    fn toast_render(&mut self) {
        // The plan first: it reads the whole stack, and the surface below is
        // borrowed out of the same place.
        let plan = self.toasts.plan();
        let tt = &mut self.toasts;
        let Some(s) = tt.surf.as_mut() else {
            return;
        };
        if s.map.is_null() {
            return;
        }
        let scale = s.scale.max(1) as usize;
        let (w, h) = (s.width as usize, s.height as usize);
        let frame_size = w * scale * h * scale * 4;
        let i = if !s.busy[s.next] {
            s.next
        } else if !s.busy[1 - s.next] {
            1 - s.next
        } else {
            return;
        };
        let Some(mut cv) = Canvas::try_new(w, h) else {
            return;
        };
        tt.hits = draw(&mut cv, (0, 0), &plan, tt.hover);
        let data: &mut [u8] =
            unsafe { std::slice::from_raw_parts_mut(s.map.add(i * frame_size), frame_size) };
        if !cv.blit_argb_scaled(data, scale as u32) {
            return;
        }
        s.next = 1 - i;
        s.busy[i] = true;
        if let Some(buf) = s.buffers[i].as_ref() {
            s.surface.attach(Some(buf), 0, 0);
            damage(
                &s.surface,
                scale as u32,
                0,
                0,
                (w * scale) as i32,
                (h * scale) as i32,
            );
            s.surface.commit();
        }
    }

    /// Pointer entered `surface`: is it the notifications'?
    pub(super) fn toast_enter(&mut self, surface: &wl_surface::WlSurface, x: f64, y: f64) -> bool {
        self.toasts.pointer_in = self
            .toasts
            .surf
            .as_ref()
            .is_some_and(|s| s.surface.id() == surface.id());
        if self.toasts.pointer_in {
            self.toast_motion(x as i32, y as i32);
        }
        self.toasts.pointer_in
    }

    pub(super) fn toast_leave(&mut self) {
        self.toasts.pointer_in = false;
        if self.toasts.hover.take().is_some() {
            self.toast_render();
        }
    }

    fn toast_hit(&self, x: i32, y: i32) -> Option<Hit> {
        self.toasts
            .hits
            .iter()
            .find(|h| x >= h.0 && x < h.2 && y >= h.1 && y < h.3)
            .map(|h| h.4)
    }

    pub(super) fn toast_motion(&mut self, x: i32, y: i32) {
        let hit = self.toast_hit(x, y);
        self.set_cursor(if hit.is_some() {
            Shape::Pointer
        } else {
            Shape::Default
        });
        if hit != self.toasts.hover {
            self.toasts.hover = hit;
            self.toast_render();
        }
    }

    /// The event log: `lunarhunter` on its events tab when it is installed,
    /// a terminal running `hunterctl events` when it is not.
    fn toast_open_log(&self) {
        let cmd = if apps::executable_exists(hunter::APP) {
            hunter::app_events_command()
        } else {
            format!(
                "{} sh -c \"{}\"",
                self.terminal,
                hunter::log_command().replace('"', "\\\"")
            )
        };
        self.spawn(&cmd);
    }

    /// lunarhunter's firewall tab; the event log when it is not installed.
    fn toast_open_firewall(&self) {
        if apps::executable_exists(hunter::APP) {
            self.spawn(&format!("{} --tab cortafuegos", hunter::APP));
        } else {
            self.toast_open_log();
        }
    }

    /// Answer a firewall question on the spot, and say how it went on a card
    /// of its own: the click is the only feedback the user has.
    fn toast_answer_net(&mut self, key: &str, allow: bool) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let when = lunarbar::hunter_export::civil_time(now);
        let t = notify::text(i18n::Lang::current());
        let (severity, title) = match notify::answer_net(key, allow, &when) {
            notify::NetAnswer::Saved if allow => (Severity::Info, t.net_allowed),
            notify::NetAnswer::Saved => (Severity::Info, t.net_denied),
            notify::NetAnswer::Unsaved => (Severity::Warn, t.net_unsaved),
            notify::NetAnswer::Sealed => (Severity::Warn, t.net_sealed),
            notify::NetAnswer::Failed => (Severity::Warn, t.net_failed),
        };
        let body = key
            .split_once("firewall: ")
            .and_then(|(_, d)| d.rsplit_once(" wants to "))
            .map_or("", |(p, _)| p);
        self.toasts.push(Toast {
            alert: Alert {
                severity,
                title: title.into(),
                body: body.into(),
                ..Alert::default()
            },
            // Its own key, so it never folds into the question's card.
            source: Source::Kernel {
                key: format!("answer {key}"),
            },
            ..Toast::default()
        });
    }

    /// What a card's own buttons do, which is where the alert's producer
    /// (or hunter itself) is answered.
    fn toast_action(&mut self, i: usize, j: usize) {
        let Some(act) = self.toasts.list.get(i).and_then(|t| t.alert.actions.get(j)) else {
            return;
        };
        let act = act.clone();
        let Some(t) = self.toasts.close(i, &act.id) else {
            return;
        };
        if let Some(run) = &act.run {
            self.spawn(run);
        }
        if let Source::Kernel { key } = t.source {
            match act.id.as_str() {
                notify::VIEW => self.toast_open_log(),
                notify::NET_VIEW => self.toast_open_firewall(),
                id @ (notify::NET_ALLOW | notify::NET_DENY) => {
                    self.toast_answer_net(&key, id == notify::NET_ALLOW)
                }
                notify::IGNORE if self.toasts.muted.len() < MAX_MUTED => {
                    self.toasts.muted.insert(key);
                }
                _ => {}
            }
        }
    }

    /// Run the binding `act` against card `i`.
    ///
    /// This is where mako's `on-button-left`, `on-button-middle`,
    /// `on-button-right` and `on-touch` end up: the configuration says what
    /// a click on the body of a card means, and the card's own buttons are
    /// not touched by it.
    fn toast_binding(&mut self, i: usize, act: &Act) {
        match act {
            Act::None => {}
            Act::Dismiss { .. } => {
                self.toasts.close(i, notify::DISMISS);
            }
            Act::DismissAll => {
                for i in (0..self.toasts.list.len()).rev() {
                    self.toasts.close(i, notify::DISMISS);
                }
            }
            Act::DismissGroup => {
                // The group this card belongs to, as the engine placed it.
                let plan = self.toasts.plan();
                let group = plan
                    .cards
                    .iter()
                    .find(|c| c.idx == i)
                    .map(|c| c.style.clone());
                let mut members: Vec<usize> = match group {
                    Some(_) => {
                        let notes: Vec<avisos::Notification> = self
                            .toasts
                            .list
                            .iter()
                            .map(|t| alerta::notification(t.id, &t.alert, t.when_ms))
                            .collect();
                        let laid = place::lay_out(&self.toasts.cfg, &notes, &self.toasts.modes);
                        let mine = laid
                            .items
                            .iter()
                            .find(|it| it.index == i)
                            .map(|it| it.group);
                        laid.items
                            .iter()
                            .filter(|it| Some(it.group) == mine)
                            .map(|it| it.index)
                            .collect()
                    }
                    None => vec![i],
                };
                members.sort_unstable_by(|a, b| b.cmp(a));
                for k in members {
                    self.toasts.close(k, notify::DISMISS);
                }
            }
            Act::InvokeDefaultAction => {
                // The default action is the first button the producer gave,
                // which is the one the card already fills with its colour.
                if self
                    .toasts
                    .list
                    .get(i)
                    .is_some_and(|t| !t.alert.actions.is_empty())
                {
                    self.toast_action(i, 0);
                }
            }
            Act::InvokeAction(key) => {
                let j = self
                    .toasts
                    .list
                    .get(i)
                    .and_then(|t| t.alert.actions.iter().position(|a| &a.id == key));
                if let Some(j) = j {
                    self.toast_action(i, j);
                }
            }
            Act::Exec(cmd) => {
                let id = self.toasts.list.get(i).map(|t| t.when_ms).unwrap_or(0);
                // `id` in the environment, as mako's `exec` documents it.
                self.spawn(&format!("id={id}; export id; {cmd}"));
            }
        }
    }

    pub(super) fn toast_click(&mut self, qh: &QueueHandle<State>, x: i32, y: i32, button: u32) {
        match self.toast_hit(x, y) {
            Some(Hit::Close(i)) if button == BTN_LEFT => {
                self.toasts.close(i, notify::DISMISS);
            }
            Some(Hit::Action(i, j)) if button == BTN_LEFT => self.toast_action(i, j),
            Some(Hit::Card(i)) | Some(Hit::Close(i)) | Some(Hit::Action(i, _)) => {
                let act =
                    self.toasts
                        .plan()
                        .cards
                        .iter()
                        .find(|c| c.idx == i)
                        .map(|c| match button {
                            BTN_MIDDLE => c.style.on_button_middle.clone(),
                            BTN_RIGHT => c.style.on_button_right.clone(),
                            _ => c.style.on_button_left.clone(),
                        });
                match act {
                    Some(act) => self.toast_binding(i, &act),
                    None => return,
                }
            }
            Some(Hit::More) if button == BTN_LEFT => {
                // Everything the kernel said is in the log about to open; the
                // spool's cards stay, since their producers wait for answers.
                let before = self.toasts.list.len();
                self.toasts
                    .list
                    .retain(|t| matches!(t.source, Source::Spool { .. }));
                self.toasts.dirty |= self.toasts.list.len() != before;
                self.toast_open_log();
            }
            _ => return,
        }
        self.toasts.hover = None;
        self.toasts.dirty = false;
        self.toast_sync(qh);
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ToastId> for State {
    fn event(
        state: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &ToastId,
        _: &Connection,
        qh: &QueueHandle<State>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                layer.ack_configure(serial);
                if !matches!(state.toasts.surf.as_ref(), Some(s) if s.layer.id() == layer.id()) {
                    return;
                }
                state.toast_configure(qh, width, height);
            }
            // The output went away. The cards stay in the list and the next
            // change maps them again, on whichever bar is left.
            zwlr_layer_surface_v1::Event::Closed => {
                state.toasts.surf = None;
                state.toasts.pointer_in = false;
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, (ToastId, usize, u64)> for State {
    fn event(
        state: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        (_, i, generation): &(ToastId, usize, u64),
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
        if let wl_buffer::Event::Release = event {
            if let Some(s) = state.toasts.surf.as_mut() {
                if s.generation == *generation {
                    s.busy[*i] = false;
                }
            }
        }
    }
}

/// The stack `LUNARBAR_DUMP_TOAST` previews in the bottom-right corner of a
/// `w` x `h` canvas: one of each kind, and some waiting.
pub(super) fn draw_preview(cv: &mut Canvas, w: i32, h: i32) {
    let lang = i18n::Lang::current();
    let ev = |critical, text: &str| hunter::Event {
        seq: 0,
        critical,
        text: text.into(),
    };
    let toast = |alert, when_ms| Toast {
        alert,
        source: Source::Kernel { key: String::new() },
        when_ms,
        ..Toast::default()
    };
    let mut toasts = Toasts {
        // The preview is the look of the card, not of anyone's
        // configuration: the defaults, and five waiting behind the three.
        cfg: avisos::Config::default(),
        loaded: true,
        ..Toasts::default()
    };
    // The two that wait behind the three shown are the oldest, so the
    // preview shows the newest three and a "+2" card over them.
    toasts.list = vec![
        toast(
            Alert {
                title: "x".into(),
                ..Alert::default()
            },
            1,
        ),
        toast(
            Alert {
                title: "x".into(),
                ..Alert::default()
            },
            2,
        ),
        toast(
            notify::from_event(
                &ev(false, "EXEC WARNING: exec policy violation (not on trusted-program allowlist): /opt/tool/bin/run"),
                false,
                lang,
            ),
            3,
        ),
        // A program's notification, as `eclipse-notifyd` hands it over.
        toast(
            Alert {
                app: "Firefox".into(),
                title: "Descarga completada".into(),
                body: "informe-trimestral.pdf · 2,1 MiB".into(),
                actions: vec![
                    notify::Action { id: "a0".into(), label: "Abrir".into(), run: None },
                    notify::Action { id: "a1".into(), label: "Abrir carpeta".into(), run: None },
                ],
                reply: true,
                ..Alert::default()
            },
            4,
        ),
        toast(
            notify::from_event(
                &ev(true, "AV BLOCKED: malware Eicar-Test-Signature in /root/Descargas/eicar.com"),
                false,
                lang,
            ),
            5,
        ),
    ];
    let plan = toasts.plan();
    let (sw, sh) = size(&plan);
    // The hover on the first button of the card nearest the bar, which is
    // the last one drawn.
    let hot = plan.in_draw_order().last().map(|c| Hit::Action(c.idx, 0));
    draw(cv, (w - sw - 4, h - sh - 4), &plan, hot);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alert(sev: Severity, body: &str, actions: usize) -> Alert {
        Alert {
            severity: sev,
            title: "t".into(),
            body: body.into(),
            actions: (0..actions)
                .map(|i| notify::Action {
                    id: format!("a{i}"),
                    label: "cuarentena".into(),
                    run: None,
                })
                .collect(),
            ..Alert::default()
        }
    }

    fn kernel(text: &str) -> Toast {
        Toast {
            alert: alert(Severity::Warn, text, 2),
            source: Source::Kernel { key: text.into() },
            ..Toast::default()
        }
    }

    fn spool(id: &str, a: Alert) -> Toast {
        Toast {
            alert: a,
            source: Source::Spool { id: id.into() },
            ..Toast::default()
        }
    }

    /// A stack of these toasts, with the configuration `cfg` and the clock
    /// stamps in the order they are given (oldest first).
    fn stack(list: &[Toast], cfg: &str) -> Toasts {
        let mut t = Toasts {
            cfg: avisos::config::parse(cfg),
            loaded: true,
            ..Toasts::default()
        };
        assert_eq!(
            t.cfg.problems,
            vec![],
            "la configuración del test no se lee"
        );
        t.list = list.to_vec();
        for (i, toast) in t.list.iter_mut().enumerate() {
            toast.when_ms = 1_000 + i as u64;
            toast.id = 1 + i as u32;
        }
        t.last_id = t.list.len() as u32;
        t
    }

    #[test]
    fn wrapping_breaks_at_spaces_and_cuts_long_words() {
        let w = 10 * GLYPH_W;
        assert_eq!(wrap("malware X in /tmp", w, 3), ["malware X", "in /tmp"]);
        assert_eq!(
            wrap("/a/very/long/path/name", w, 3),
            ["/a/very/lo", "ng/path/na", "me"]
        );
        let cut = wrap("one two three four five six seven", w, 2);
        assert_eq!(cut.len(), 2);
        assert!(cut[1].ends_with('.'));
        assert!(cut.iter().all(|l| l.chars().count() <= 10));
    }

    #[test]
    fn every_control_lands_inside_its_card_and_the_surface() {
        let mut t = stack(
            &[
                spool("1", alert(Severity::Crit, &"long body ".repeat(40), 3)),
                spool("2", alert(Severity::Info, "", 0)),
                kernel("EXEC x"),
            ],
            "max-visible=3",
        );
        // Four more behind them, so the "+N" card is drawn too.
        for i in 0..4 {
            t.list
                .push(spool(&format!("x{i}"), alert(Severity::Info, "b", 0)));
        }
        let plan = t.plan();
        assert_eq!(plan.hidden, 4);
        let (w, h) = size(&plan);
        let mut cv = Canvas::new(w as usize, h as usize);
        let hits = draw(&mut cv, (0, 0), &plan, None);
        assert!(hits.iter().any(|h| h.4 == Hit::More));
        assert_eq!(
            hits.iter().filter(|h| matches!(h.4, Hit::Close(_))).count(),
            3
        );
        for (x0, y0, x1, y1, hit) in &hits {
            assert!(
                *x0 >= M && *y0 >= M && *x1 <= w - M && *y1 <= h - M,
                "{hit:?}"
            );
        }
        // No two controls overlap. The card's own box is left out: it is
        // the catch-all under all of them, which is what a binding answers.
        let controls: Vec<_> = hits
            .iter()
            .filter(|h| !matches!(h.4, Hit::Card(_)))
            .collect();
        for (a, ha) in controls.iter().enumerate() {
            for hb in &controls[a + 1..] {
                let apart = ha.2 <= hb.0 || hb.2 <= ha.0 || ha.3 <= hb.1 || hb.3 <= ha.1;
                assert!(apart, "{:?} {:?}", ha.4, hb.4);
            }
        }
        // And a click lands on the control, not on the card under it: the
        // first box that contains the point is what the bar answers, and
        // the card's goes in last for exactly that reason.
        let at = |x: i32, y: i32| {
            hits.iter()
                .find(|h| x >= h.0 && x < h.2 && y >= h.1 && y < h.3)
                .map(|h| h.4)
        };
        for (x0, y0, x1, y1, hit) in &hits {
            if matches!(hit, Hit::Card(_)) {
                continue;
            }
            let (cx, cy) = ((x0 + x1) / 2, (y0 + y1) / 2);
            assert_eq!(at(cx, cy), Some(*hit), "{hit:?}");
        }
        // A point on a card away from its controls is the card itself.
        let card = hits.iter().find(|h| matches!(h.4, Hit::Card(_))).unwrap();
        assert!(matches!(at(card.0 + 4, card.3 - 2), Some(Hit::Card(_))));
    }

    #[test]
    fn three_buttons_fit_beside_each_other_in_either_language() {
        for l in [i18n::Lang::Es, i18n::Lang::En] {
            let t = notify::text(l);
            // A card has quarantine or allow, never both, then view and ignore.
            let first = Canvas::text_width(t.quarantine).max(Canvas::text_width(t.allow));
            let w: i32 = [
                first,
                Canvas::text_width(t.view),
                Canvas::text_width(t.ignore),
            ]
            .iter()
            .map(|w| w + 20 + 6)
            .sum();
            let style = Style::default();
            assert!(w <= style.width - style.padding.horizontal(), "{l:?} {w}");
        }
    }

    #[test]
    fn the_same_event_again_is_counted_not_stacked() {
        let mut t = Toasts::default();
        t.push(kernel("ANOMALY fork flood"));
        t.push(kernel("WX x"));
        t.push(kernel("ANOMALY fork flood"));
        assert_eq!(t.list.len(), 2);
        // Moved to the newest place, with its count.
        assert_eq!(t.list[1].count, 2);
    }

    #[test]
    fn only_events_after_the_first_read_pop_up() {
        let ev = |seq, text: &str| hunter::Event {
            seq,
            critical: true,
            text: text.into(),
        };
        let st = |recent: Vec<hunter::Event>| hunter::Status {
            recent,
            ..hunter::Status::default()
        };
        let mut t = Toasts::default();
        t.ingest(&st(vec![ev(5, "AV old")]));
        assert!(t.list.is_empty(), "the backlog is not news");
        t.ingest(&st(vec![ev(7, "WX b"), ev(6, "EXEC a"), ev(5, "AV old")]));
        let keys: Vec<_> = t.list.iter().map(|x| x.source.clone()).collect();
        assert_eq!(
            keys,
            [
                Source::Kernel {
                    key: "EXEC a".into()
                },
                Source::Kernel { key: "WX b".into() }
            ]
        );
        // Read again: nothing new.
        t.ingest(&st(vec![ev(7, "WX b"), ev(6, "EXEC a")]));
        assert_eq!(t.list.len(), 2);
        // A muted event stays down.
        t.muted.insert("WX b".into());
        t.ingest(&st(vec![ev(8, "WX b")]));
        assert_eq!(t.list.len(), 2);
        assert_eq!(t.last_seq, Some(8));
    }

    #[test]
    fn an_empty_ring_at_startup_still_shows_its_first_event() {
        let mut t = Toasts::default();
        t.ingest(&hunter::Status::default());
        t.ingest(&hunter::Status {
            recent: vec![hunter::Event {
                seq: 0,
                critical: false,
                text: "EXEC x".into(),
            }],
            ..hunter::Status::default()
        });
        assert_eq!(t.list.len(), 1);
    }

    #[test]
    fn a_spool_card_goes_when_its_file_does() {
        let mut t = Toasts::default();
        let a = alert(Severity::Info, "b", 1);
        t.ingest_spool(vec![("1".into(), a.clone()), ("2".into(), a.clone())]);
        assert_eq!(t.list.len(), 2);
        t.ingest_spool(vec![("2".into(), a.clone())]);
        assert_eq!(t.list.len(), 1);
        assert_eq!(t.list[0].source, Source::Spool { id: "2".into() });
    }

    #[test]
    fn cards_time_out_only_once_shown_and_not_under_the_pointer() {
        let now = Instant::now();
        let mut t = Toasts::default();
        for i in 0..5 {
            t.list.push(kernel(&format!("EXEC {i}")));
        }
        t.list.push(spool("crit", alert(Severity::Crit, "", 1)));
        t.expire(now);
        // The three shown have clocks (the critical has none); the two
        // waiting do not.
        assert!(t.list[..3].iter().all(|x| x.deadline.is_none()));
        assert!(t.list[3].deadline.is_some() && t.list[5].deadline.is_none());
        let later = now + Duration::from_secs(60);
        t.pointer_in = true;
        t.expire(later);
        assert_eq!(t.list.len(), 6);
        t.pointer_in = false;
        t.expire(later);
        // The two shown warnings went; the critical stays, and the ones
        // behind it come into view with fresh clocks.
        assert_eq!(t.list.len(), 4);
        assert!(matches!(t.list[3].source, Source::Spool { .. }));
        assert!(t.list[1].deadline.unwrap() > later);
    }

    // ── what the configuration decides ───────────────────────────────────

    #[test]
    fn with_no_configuration_the_stack_is_the_one_the_bar_always_drew() {
        let list: Vec<Toast> = (0..5).map(|i| kernel(&format!("EXEC {i}"))).collect();
        let t = stack(&list, "");
        let plan = t.plan();
        // Three cards, the newest of the five, and two waiting behind them.
        assert_eq!(plan.cards.len(), 3);
        assert_eq!(plan.hidden, 2);
        assert_eq!(plan.total, 5);
        // Drawn oldest at the top, newest beside the bar, which is where the
        // bottom anchor puts the first of the sorted list.
        let order: Vec<usize> = plan.in_draw_order().iter().map(|c| c.idx).collect();
        assert_eq!(order, [2, 3, 4]);
        let card = &plan.cards[0];
        assert_eq!(card.style.width, 360);
        assert_eq!(card.style.anchor, avisos::Anchor::BottomRight);
    }

    #[test]
    fn max_visible_is_the_users_and_so_is_the_width() {
        let list: Vec<Toast> = (0..5).map(|i| kernel(&format!("EXEC {i}"))).collect();
        let plan = stack(&list, "max-visible=5\nwidth=420").plan();
        assert_eq!(plan.cards.len(), 5);
        assert_eq!(plan.hidden, 0);
        assert!(plan.cards.iter().all(|c| c.style.width == 420));
        let (w, _) = size(&plan);
        assert_eq!(w, 420 + 2 * M);
    }

    #[test]
    fn a_criteria_restyles_only_the_cards_it_names() {
        let list = [
            spool("1", alert(Severity::Crit, "b", 0)),
            spool("2", alert(Severity::Info, "b", 0)),
        ];
        let plan = stack(&list, "[urgency=critical]\nborder-size=4\nwidth=500").plan();
        let crit = plan.cards.iter().find(|c| c.idx == 0).unwrap();
        let info = plan.cards.iter().find(|c| c.idx == 1).unwrap();
        assert_eq!((crit.style.border_size, crit.style.width), (4, 500));
        assert_eq!((info.style.border_size, info.style.width), (1, 360));
    }

    #[test]
    fn a_format_of_the_users_is_what_the_card_says() {
        let mut a = alert(Severity::Info, "cuerpo", 0);
        a.app = "firefox".into();
        a.title = "titular".into();
        let plan = stack(&[spool("1", a)], "format=%a: %s\\n%b · %i").plan();
        let card = &plan.cards[0];
        assert_eq!(card.title, "firefox: titular");
        assert_eq!(card.body, "cuerpo · 1", "%i es el número de la tarjeta");
    }

    #[test]
    fn grouping_leaves_one_card_per_program_and_says_how_many() {
        let mut uno = alert(Severity::Info, "a", 0);
        uno.app = "firefox".into();
        let mut dos = alert(Severity::Info, "b", 0);
        dos.app = "firefox".into();
        let mut otro = alert(Severity::Info, "c", 0);
        otro.app = "foot".into();
        let list = [spool("1", uno), spool("2", dos), spool("3", otro)];
        let plan = stack(&list, "group-by=app-name").plan();
        assert_eq!(plan.cards.len(), 2, "firefox va en una sola tarjeta");
        assert_eq!(plan.hidden, 0, "un miembro de grupo no es un aviso oculto");
        let grouped = plan.cards.iter().find(|c| c.app == "firefox").unwrap();
        assert!(grouped.title.starts_with("(2) "), "{}", grouped.title);
    }

    #[test]
    fn a_mode_takes_every_card_off_the_screen() {
        let list = [kernel("EXEC a"), spool("1", alert(Severity::Crit, "b", 1))];
        let mut t = stack(&list, "[mode=no-molestar]\ninvisible=1");
        assert_eq!(t.plan().cards.len(), 2);
        t.modes.push("no-molestar".into());
        let plan = t.plan();
        assert!(plan.cards.is_empty(), "no molestar es no molestar");
        assert_eq!(plan.hidden, 0, "no es que no quepan: es que no se enseñan");
        // And the alerts are still there, waiting in the list.
        assert_eq!(t.list.len(), 2);
    }

    #[test]
    fn the_configuration_decides_how_long_a_card_lasts() {
        let list = [spool("1", alert(Severity::Info, "b", 0))];
        // Six seconds of its urgency with nothing said...
        let plan = stack(&list, "").plan();
        assert_eq!(plan.cards[0].life, Some(Duration::from_secs(6)));
        // ... the configuration's when it says ...
        let plan = stack(&list, "default-timeout=2500").plan();
        assert_eq!(plan.cards[0].life, Some(Duration::from_millis(2500)));
        // ... and none at all with a zero, which is mako's "no timeout".
        let plan = stack(&list, "default-timeout=0").plan();
        assert_eq!(plan.cards[0].life, None);
        // A producer's own timeout wins unless the user ignores it.
        let mut a = alert(Severity::Info, "b", 0);
        a.timeout = Some(30);
        let plan = stack(&[spool("1", a.clone())], "default-timeout=2000").plan();
        assert_eq!(plan.cards[0].life, Some(Duration::from_secs(30)));
        let plan = stack(&[spool("1", a)], "default-timeout=2000\nignore-timeout=1").plan();
        assert_eq!(plan.cards[0].life, Some(Duration::from_secs(2)));
    }

    #[test]
    fn a_card_hidden_by_max_visible_has_no_clock_yet() {
        let now = Instant::now();
        let list: Vec<Toast> = (0..5).map(|i| kernel(&format!("EXEC {i}"))).collect();
        let mut t = stack(&list, "max-visible=2");
        t.expire(now);
        let with_clock: Vec<usize> = t
            .list
            .iter()
            .enumerate()
            .filter(|(_, x)| x.deadline.is_some())
            .map(|(i, _)| i)
            .collect();
        assert_eq!(with_clock, [3, 4], "solo las dos en pantalla");
    }

    #[test]
    fn actions_zero_takes_the_buttons_off_the_card() {
        let list = [spool("1", alert(Severity::Info, "b", 3))];
        assert_eq!(stack(&list, "").plan().cards[0].actions.len(), 3);
        let plan = stack(&list, "actions=0").plan();
        assert!(plan.cards[0].actions.is_empty());
        // And the card is shorter without them.
        assert!(card_h(&plan.cards[0]) < card_h(&stack(&list, "").plan().cards[0]));
    }

    #[test]
    fn the_height_of_a_card_is_what_its_padding_and_its_lines_add_up_to() {
        let list = [spool("1", alert(Severity::Info, &"palabra ".repeat(40), 0))];
        let plan = stack(&list, "").plan();
        let tall = card_h(&plan.cards[0]);
        // Three lines of body by default; a height that only fits one cuts
        // the card down.
        let plan = stack(&list, "height=70").plan();
        assert!(card_h(&plan.cards[0]) < tall);
        assert_eq!(body_of(&plan.cards[0]).len(), 1);
        // And more padding makes it taller again.
        let plan = stack(&list, "padding=24").plan();
        assert!(card_h(&plan.cards[0]) > tall);
    }

    #[test]
    fn the_bindings_are_the_users_card_by_card() {
        let list = [spool("1", alert(Severity::Crit, "b", 1))];
        let plan = stack(
            &list,
            "[urgency=critical]\non-button-left=none\non-button-right=dismiss-all",
        )
        .plan();
        assert_eq!(plan.cards[0].style.on_button_left, Act::None);
        assert_eq!(plan.cards[0].style.on_button_right, Act::DismissAll);
        // The defaults are mako's where nobody said otherwise.
        let plan = stack(&list, "").plan();
        assert_eq!(plan.cards[0].style.on_button_left, Act::InvokeDefaultAction);
    }

    #[test]
    fn an_anchor_at_the_top_draws_the_newest_first() {
        let list: Vec<Toast> = (0..3).map(|i| kernel(&format!("EXEC {i}"))).collect();
        let plan = stack(&list, "anchor=top-right").plan();
        let order: Vec<usize> = plan.in_draw_order().iter().map(|c| c.idx).collect();
        assert_eq!(order, [2, 1, 0], "arriba la primera de la lista va arriba");
        let plan = stack(&list, "sort=+time").plan();
        let order: Vec<usize> = plan.in_draw_order().iter().map(|c| c.idx).collect();
        assert_eq!(order, [2, 1, 0], "y abajo, la más vieja pegada a la barra");
    }

    // ── las órdenes de avisosctl ─────────────────────────────────────────

    fn scratch(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("avisos-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn an_order_is_read_once_and_a_file_that_is_not_one_is_left_alone() {
        let dir = scratch("cmd");
        std::fs::write(dir.join("002"), "restore\n").unwrap();
        std::fs::write(dir.join("001"), ctl::encode(&ctl::Cmd::Reload)).unwrap();
        std::fs::write(dir.join("003"), "cualquier cosa\n").unwrap();
        let cmds = take_commands_in(&dir);
        assert_eq!(
            cmds,
            [ctl::Cmd::Reload, ctl::Cmd::Restore],
            "en orden de nombre"
        );
        // Las nuestras se consumen; la ajena sigue ahí.
        assert!(take_commands_in(&dir).is_empty());
        assert!(dir.join("003").exists(), "lo que no escribimos no se borra");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_state_file_says_what_is_on_screen_and_what_is_waiting() {
        let dir = scratch("state");
        let path = dir.join("avisos.state");
        let list: Vec<Toast> = (0..4).map(|i| kernel(&format!("EXEC {i}"))).collect();
        let mut t = stack(&list, "max-visible=2");
        t.modes.push("no-molestar".into());
        t.write_state_to(&path);
        let s = ctl::decode_state(&std::fs::read_to_string(&path).unwrap());
        assert_eq!(s.modes, ["no-molestar"]);
        assert_eq!(s.notes.len(), 4, "las cuatro, no solo las visibles");
        let visibles: Vec<u32> = s.notes.iter().filter(|n| n.visible).map(|n| n.id).collect();
        assert_eq!(
            visibles,
            [3, 4],
            "las dos que caben, por su número de tarjeta"
        );
        assert!(s.notes[0].actions.iter().any(|(k, _)| k == "a0"));
        // Un tick que no cambia nada no reescribe el fichero.
        let before = std::fs::metadata(&path).unwrap().len();
        t.write_state_to(&path);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_card_is_named_by_a_number_that_no_other_card_reuses() {
        let mut t = Toasts {
            loaded: true,
            ..Toasts::default()
        };
        t.push(kernel("EXEC a"));
        t.push(kernel("EXEC b"));
        let ids: Vec<u32> = t.list.iter().map(|x| x.id).collect();
        assert_eq!(ids, [1, 2]);
        // Se va la primera y entra otra: el número NO se reutiliza, o una
        // orden que nombre el 1 caería sobre la tarjeta que ocupó su sitio.
        t.close(0, notify::DISMISS);
        t.push(kernel("EXEC c"));
        let ids: Vec<u32> = t.list.iter().map(|x| x.id).collect();
        assert_eq!(ids, [2, 3]);
        // Y «la primera», sin número, es la que está pegada a la barra.
        assert_eq!(t.find(None), Some(1));
        assert_eq!(t.find(Some(2)), Some(0));
        assert_eq!(
            t.find(Some(99)),
            None,
            "un número que no existe no es nadie"
        );
    }

    #[test]
    fn a_mode_is_what_the_criteria_see() {
        let list = [kernel("EXEC a")];
        let mut t = stack(&list, "[mode=no-molestar]\ninvisible=1");
        ctl::ModeOp {
            add: vec!["no-molestar".into()],
            ..ctl::ModeOp::default()
        }
        .apply(&mut t.modes);
        assert!(t.plan().cards.is_empty());
        ctl::ModeOp {
            toggle: vec!["no-molestar".into()],
            ..ctl::ModeOp::default()
        }
        .apply(&mut t.modes);
        assert_eq!(t.plan().cards.len(), 1);
    }

    /// A square PNG of `size` pixels in `dir`, named `name.png`: what the
    /// icon lookup finds through `icon-path`.
    fn icon_file(dir: &Path, name: &str, size: u32) -> () {
        let mut pm = Pixmap::new(size, size).unwrap();
        pm.fill(tiny_skia::Color::from_rgba8(0x40, 0x80, 0xc0, 0xff));
        std::fs::write(dir.join(format!("{name}.png")), pm.encode_png().unwrap()).unwrap();
    }

    #[test]
    fn the_senders_icon_is_found_by_any_of_its_three_names() {
        let dir = scratch("iconos");
        icon_file(&dir, "firefox", 32);
        let cfg = format!("icon-path={}\nmax-icon-size=32\n", dir.display());
        // The name the sender gave, its .desktop file's, and its own: the
        // three rungs of the ladder, one card each.
        let names = [
            ("firefox", "", ""),
            ("", "firefox", ""),
            ("", "", "Firefox"),
        ];
        for (icon, entry, app) in names {
            let a = Alert {
                icon: icon.into(),
                desktop_entry: entry.into(),
                app: app.into(),
                ..alert(Severity::Info, "b", 0)
            };
            let plan = stack(&[spool("1", a)], &cfg).plan();
            let card = &plan.cards[0];
            assert!(card.icon.is_some(), "{icon}/{entry}/{app}");
            assert_eq!(icon_box(card), (32 + ICON_GAP, 0));
            // The text gives the icon its room and keeps the rest.
            assert_eq!(
                inner_w(card),
                card.style.width - card.style.padding.horizontal() - 32 - ICON_GAP
            );
        }
        // A name nothing on disk answers to leaves the card as it was, and
        // so does `icons=0` with an icon that is right there.
        let a = Alert {
            icon: "no-such-icon".into(),
            ..alert(Severity::Info, "b", 0)
        };
        assert!(stack(&[spool("1", a)], &cfg).plan().cards[0].icon.is_none());
        let a = Alert {
            icon: "firefox".into(),
            ..alert(Severity::Info, "b", 0)
        };
        let off = format!("{cfg}icons=0\n");
        assert!(stack(&[spool("1", a)], &off).plan().cards[0].icon.is_none());
    }

    #[test]
    fn an_icon_over_the_text_makes_the_card_taller_and_one_beside_it_does_not() {
        let dir = scratch("iconos-sitio");
        icon_file(&dir, "firefox", 24);
        let at = |loc: &str| {
            let cfg = format!(
                "icon-path={}\nmax-icon-size=24\nicon-location={loc}\n",
                dir.display()
            );
            let a = Alert {
                icon: "firefox".into(),
                ..alert(Severity::Info, "b", 0)
            };
            let plan = stack(&[spool("1", a)], &cfg).plan();
            let card = &plan.cards[0];
            (card_h(card), inner_w(card))
        };
        let bare = {
            let plan = stack(&[spool("1", alert(Severity::Info, "b", 0))], "").plan();
            let card = &plan.cards[0];
            (card_h(card), inner_w(card))
        };
        // Beside the text: the same height, less width.
        assert_eq!(at("left").0, bare.0);
        assert_eq!(at("left").1, bare.1 - 24 - ICON_GAP);
        assert_eq!(at("right"), at("left"));
        // Over or under it: the full width, and a band of its own.
        assert_eq!(at("top").1, bare.1);
        assert_eq!(at("top").0, bare.0 + 24 + ICON_GAP);
        assert_eq!(at("bottom"), at("top"));
    }

    #[test]
    fn a_progress_reaches_the_card_and_nothing_else_draws_one() {
        let a = Alert {
            progress: Some(40),
            ..alert(Severity::Info, "b", 0)
        };
        let plan = stack(&[spool("1", a)], "").plan();
        assert_eq!(plan.cards[0].progress, Some(40));
        let plan = stack(&[spool("1", alert(Severity::Info, "b", 0))], "").plan();
        assert_eq!(plan.cards[0].progress, None);
    }

    #[test]
    fn history_zero_keeps_a_card_out_of_the_history() {
        let dir = scratch("hist");
        let path = dir.join("notes");
        let mut a = alert(Severity::Info, "cuerpo", 0);
        a.app = "firefox".into();
        // Un criterio que apaga el historial solo para ese programa.
        let t = stack(&[], "[app-name=firefox]\nhistory=0");
        t.remember_in(&path, &a);
        assert!(lunarbar::notes::load(&path).is_empty());
        // Y el de al lado sí se guarda.
        let mut otra = a.clone();
        otra.app = "foot".into();
        t.remember_in(&path, &otra);
        assert_eq!(lunarbar::notes::load(&path).len(), 1);
        // max-history manda sobre cuántas se quedan.
        let t = stack(&[], "max-history=2");
        for i in 0..5 {
            let mut x = a.clone();
            x.title = format!("t{i}");
            t.remember_in(&path, &x);
        }
        assert_eq!(lunarbar::notes::load(&path).len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
