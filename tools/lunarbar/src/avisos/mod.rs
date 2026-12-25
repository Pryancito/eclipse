//! AVISOS: the notifier behind the bar's chip, with mako's grammar and
//! lunar's look.
//!
//! What this is
//! ------------
//! Eclipse already had the two ends of a notification: a session bus server
//! (`eclipse-dbusd`'s `eclipse-notifyd`, which owns
//! `org.freedesktop.Notifications`) and cards the bar pops up in the corner
//! (`crate::hunter_notify` for what an alert is, `hunter_toast` for the
//! surface). What it did not have is what `mako`(1) is: a notifier the user
//! can *configure* — one file of `key=value` lines and criteria sections that
//! say which notification gets which look, how long it stays, what a click
//! does, which ones group together and which ones are not shown at all.
//!
//! This module is that engine, and nothing else: it is pure. It reads text
//! and notifications and answers with styles and placement. The surface, the
//! spool, the clock and the clicks stay where they were; the bar asks this
//! module what to draw and what a button means.
//!
//! The grammar is mako's, option for option ([`config`]), so a `~/.config/mako/config`
//! works here unchanged. Where we answer differently it is written down in
//! this file's `DIVERGENCIAS` and in the option's own doc.
//!
//! ```text
//!   notification ──► criteria, in order ──► Style  (pass 1: look, group-by, anchor)
//!                         │
//!                         ▼
//!                 group, sort, cut to max-visible          (place)
//!                         │
//!                         ▼
//!   notification ──► criteria, in order ──► Style  (pass 2: grouped, group-index, hidden)
//! ```
//!
//! DIVERGENCIAS with mako
//! ----------------------
//! - **Colours are a palette, not a constant.** An unset colour is the look's
//!   (`eclipse`, `kde`, `win11`, `tecno`), so AVISOS follows the desktop the
//!   user picked instead of mako's blue. Set one and it wins, as in mako.
//! - **`default-timeout` unset is not "never".** mako's default is 0, which
//!   means no timeout at all; here an unset `default-timeout` means the
//!   urgency's own default ([`Urgency::default_timeout_ms`]), which is what
//!   the bar did before this module existed. `default-timeout=0` still means
//!   "until the user closes it", as in mako.
//! - **No Pango.** `font` is a face name for the bar's own renderer and
//!   `markup` strips tags rather than drawing them: the bar has no Pango and
//!   does not link one (see `crate::vtext`).
//! - **`max-history` defaults to 100**, which is what the bar's history file
//!   has always kept, not mako's 5.
//! - **`max-visible` defaults to 3**, which is what the bar's stack already
//!   showed, not mako's 5.
//! - **The anchor defaults to `bottom-right`**, not mako's `top-right`: the
//!   bar is at the bottom of the screen and the cards have always come up
//!   over it, beside the chip that counts them.
//! - **`margin` defaults to `4,0`** — the 8 px the bar already left between
//!   two cards, and nothing on the sides — and `height` to `0`, which is the
//!   three lines of body it already drew.

pub mod alerta;
pub mod config;
pub mod criteria;
pub mod ctl;
pub mod format;
pub mod place;

pub use config::{Config, Problem};
pub use criteria::{Criteria, Field, Pass2};
pub use place::{Item, Laid};

/// How urgent a notification is, as the specification's `urgency` hint
/// numbers it: 0 low, 1 normal, 2 critical.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Urgency {
    Low,
    #[default]
    Normal,
    Critical,
}

impl Urgency {
    pub fn parse(s: &str) -> Option<Urgency> {
        match s {
            "low" => Some(Urgency::Low),
            "normal" => Some(Urgency::Normal),
            "critical" | "crit" => Some(Urgency::Critical),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Urgency::Low => "low",
            Urgency::Normal => "normal",
            Urgency::Critical => "critical",
        }
    }

    /// The hint's byte, for a client that asks what we understood.
    pub fn as_byte(self) -> u8 {
        self as u8
    }

    /// Milliseconds on screen when neither the client nor the config said.
    /// `None` is "until someone deals with it", which is what a critical
    /// notification is for and what the specification asks for it.
    pub fn default_timeout_ms(self) -> Option<u32> {
        match self {
            Urgency::Low => Some(6_000),
            Urgency::Normal => Some(12_000),
            Urgency::Critical => None,
        }
    }
}

/// One button a client offered.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Button {
    /// The client's own key, which goes back in `ActionInvoked`.
    pub key: String,
    pub label: String,
}

/// One notification, as the engine sees it. Everything a criteria can match
/// on is a field here; nothing else is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Notification {
    /// The server's id, which `avisosctl` names and `%i` prints.
    pub id: u32,
    pub app_name: String,
    pub app_icon: String,
    pub summary: String,
    pub body: String,
    pub category: String,
    pub desktop_entry: String,
    pub urgency: Urgency,
    pub actions: Vec<Button>,
    /// The `value` hint, 0..=100, drawn as a progress bar.
    pub progress: Option<u8>,
    /// What the client asked for, in milliseconds: `None` is "the server
    /// decides", `Some(0)` is "until it is closed".
    pub timeout_ms: Option<u32>,
    /// When it arrived, in milliseconds since the epoch; `sort` orders by it.
    pub when_ms: u64,
}

impl Notification {
    /// Whether the notification carries buttons, which is mako's
    /// `actionable`.
    pub fn actionable(&self) -> bool {
        !self.actions.is_empty()
    }

    /// Whether it will go on its own, which is mako's `expiring`. A client
    /// asking for 0 said it will not.
    pub fn expiring(&self, style: &Style) -> bool {
        self.lifetime_ms(style).is_some()
    }

    /// How long this notification stays up under `style`, in milliseconds;
    /// `None` is until it is closed.
    ///
    /// The client's own timeout wins unless `ignore-timeout` is set, which is
    /// the point of that option; with no client timeout the config's
    /// `default-timeout` decides, and with neither, the urgency's.
    pub fn lifetime_ms(&self, style: &Style) -> Option<u32> {
        let from_config = match style.default_timeout_ms {
            None => self.urgency.default_timeout_ms(),
            Some(0) => None,
            Some(ms) => Some(ms),
        };
        if style.ignore_timeout {
            return from_config;
        }
        match self.timeout_ms {
            Some(0) => None,
            Some(ms) => Some(ms),
            None => from_config,
        }
    }
}

/// `#RRGGBB` or `#RRGGBBAA`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    pub const fn rgb(r: u8, g: u8, b: u8) -> Color {
        Color { r, g, b, a: 0xff }
    }

    /// The bar's own colour type, which has no alpha: the alpha is what the
    /// caller blends with.
    pub fn as_rgb(self) -> (u8, u8, u8) {
        (self.r, self.g, self.b)
    }

    /// The alpha as the 0.0..=1.0 the drawing helpers take.
    pub fn alpha(self) -> f32 {
        self.a as f32 / 255.0
    }
}

/// A value that applies to the four edges of a card, mako's *directional
/// value*: one number for all four, two for vertical and horizontal, three
/// for top/horizontal/bottom, four for top/right/bottom/left.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Edges {
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub left: i32,
}

impl Edges {
    pub const fn all(v: i32) -> Edges {
        Edges {
            top: v,
            right: v,
            bottom: v,
            left: v,
        }
    }

    /// Left plus right, which is what a width has to leave room for.
    pub fn horizontal(self) -> i32 {
        self.left + self.right
    }

    /// Top plus bottom.
    pub fn vertical(self) -> i32 {
        self.top + self.bottom
    }
}

/// Where the stack sits on the output.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Anchor {
    TopLeft,
    TopCenter,
    #[default]
    TopRight,
    BottomLeft,
    BottomCenter,
    BottomRight,
    CenterLeft,
    CenterRight,
    Center,
}

impl Anchor {
    pub fn parse(s: &str) -> Option<Anchor> {
        Some(match s {
            "top-left" => Anchor::TopLeft,
            "top-center" => Anchor::TopCenter,
            "top-right" => Anchor::TopRight,
            "bottom-left" => Anchor::BottomLeft,
            "bottom-center" => Anchor::BottomCenter,
            "bottom-right" => Anchor::BottomRight,
            "center-left" => Anchor::CenterLeft,
            "center-right" => Anchor::CenterRight,
            "center" => Anchor::Center,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Anchor::TopLeft => "top-left",
            Anchor::TopCenter => "top-center",
            Anchor::TopRight => "top-right",
            Anchor::BottomLeft => "bottom-left",
            Anchor::BottomCenter => "bottom-center",
            Anchor::BottomRight => "bottom-right",
            Anchor::CenterLeft => "center-left",
            Anchor::CenterRight => "center-right",
            Anchor::Center => "center",
        }
    }

    /// Whether the stack grows upwards from the bottom of the screen. It
    /// decides which end of the sorted list is drawn first: the first card
    /// is always the one nearest the anchor, so at a bottom anchor the list
    /// is drawn from the bottom up.
    pub fn from_bottom(self) -> bool {
        matches!(
            self,
            Anchor::BottomLeft | Anchor::BottomCenter | Anchor::BottomRight
        )
    }

    /// Whether the stack is pinned to the left edge, to the right edge, or
    /// to neither (centred).
    pub fn sides(self) -> (bool, bool) {
        match self {
            Anchor::TopLeft | Anchor::BottomLeft | Anchor::CenterLeft => (true, false),
            Anchor::TopRight | Anchor::BottomRight | Anchor::CenterRight => (false, true),
            _ => (false, false),
        }
    }

    /// Whether the stack is pinned to the top edge, the bottom edge, or
    /// neither.
    pub fn ends(self) -> (bool, bool) {
        match self {
            Anchor::TopLeft | Anchor::TopCenter | Anchor::TopRight => (true, false),
            Anchor::BottomLeft | Anchor::BottomCenter | Anchor::BottomRight => (false, true),
            _ => (false, false),
        }
    }
}

/// The layer-shell layer the stack lives on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Layer {
    Background,
    Bottom,
    Top,
    /// Over a fullscreen window too, which is where the bar's cards were
    /// already and the only place a critical one is of any use.
    #[default]
    Overlay,
}

impl Layer {
    pub fn parse(s: &str) -> Option<Layer> {
        Some(match s {
            "background" => Layer::Background,
            "bottom" => Layer::Bottom,
            "top" => Layer::Top,
            "overlay" => Layer::Overlay,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Layer::Background => "background",
            Layer::Bottom => "bottom",
            Layer::Top => "top",
            Layer::Overlay => "overlay",
        }
    }
}

/// Where the icon goes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IconLocation {
    #[default]
    Left,
    Right,
    Top,
    Bottom,
}

impl IconLocation {
    pub fn parse(s: &str) -> Option<IconLocation> {
        Some(match s {
            "left" => IconLocation::Left,
            "right" => IconLocation::Right,
            "top" => IconLocation::Top,
            "bottom" => IconLocation::Bottom,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            IconLocation::Left => "left",
            IconLocation::Right => "right",
            IconLocation::Top => "top",
            IconLocation::Bottom => "bottom",
        }
    }
}

/// How the text of a card is aligned.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Align {
    #[default]
    Left,
    Center,
    Right,
}

impl Align {
    pub fn parse(s: &str) -> Option<Align> {
        Some(match s {
            "left" => Align::Left,
            "center" => Align::Center,
            "right" => Align::Right,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Align::Left => "left",
            Align::Center => "center",
            Align::Right => "right",
        }
    }
}

/// Whether the progress bar is drawn over the background or replaces it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProgressMode {
    #[default]
    Over,
    Source,
}

impl ProgressMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ProgressMode::Over => "over",
            ProgressMode::Source => "source",
        }
    }
}

/// What a notification is ordered by, and in which direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sort {
    /// Priority first, time within it.
    pub by_priority: bool,
    /// Newest (or most urgent) first.
    pub descending: bool,
}

impl Default for Sort {
    fn default() -> Sort {
        Sort {
            by_priority: false,
            descending: true,
        }
    }
}

impl Sort {
    /// `+time`, `-time`, `+priority`, `-priority`. An unsigned value is
    /// ascending, as mako reads it.
    pub fn parse(s: &str) -> Option<Sort> {
        let (descending, rest) = match s.as_bytes().first() {
            Some(b'-') => (true, &s[1..]),
            Some(b'+') => (false, &s[1..]),
            _ => (false, s),
        };
        let by_priority = match rest {
            "time" => false,
            "priority" => true,
            _ => return None,
        };
        Some(Sort {
            by_priority,
            descending,
        })
    }

    pub fn as_str(self) -> &'static str {
        match (self.by_priority, self.descending) {
            (false, true) => "-time",
            (false, false) => "+time",
            (true, true) => "-priority",
            (true, false) => "+priority",
        }
    }
}

/// A field two notifications must share to end up in the same group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupField {
    AppName,
    AppIcon,
    Summary,
    Body,
    Category,
    DesktopEntry,
    Urgency,
}

impl GroupField {
    pub fn parse(s: &str) -> Option<GroupField> {
        Some(match s {
            "app-name" => GroupField::AppName,
            "app-icon" => GroupField::AppIcon,
            "summary" => GroupField::Summary,
            "body" => GroupField::Body,
            "category" => GroupField::Category,
            "desktop-entry" => GroupField::DesktopEntry,
            "urgency" => GroupField::Urgency,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            GroupField::AppName => "app-name",
            GroupField::AppIcon => "app-icon",
            GroupField::Summary => "summary",
            GroupField::Body => "body",
            GroupField::Category => "category",
            GroupField::DesktopEntry => "desktop-entry",
            GroupField::Urgency => "urgency",
        }
    }

    /// This field's value on `n`, which is what grouping compares.
    pub fn of(self, n: &Notification) -> String {
        match self {
            GroupField::AppName => n.app_name.clone(),
            GroupField::AppIcon => n.app_icon.clone(),
            GroupField::Summary => n.summary.clone(),
            GroupField::Body => n.body.clone(),
            GroupField::Category => n.category.clone(),
            GroupField::DesktopEntry => n.desktop_entry.clone(),
            GroupField::Urgency => n.urgency.as_str().to_string(),
        }
    }
}

/// What a binding does when its event fires.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Act {
    #[default]
    None,
    Dismiss {
        /// `--no-history`: closing it forgets it instead of filing it.
        no_history: bool,
    },
    DismissAll,
    DismissGroup,
    InvokeAction(String),
    InvokeDefaultAction,
    /// A `/bin/sh -c` command, with `id` in the environment.
    Exec(String),
}

impl Act {
    /// Reads a binding's value: an action name and its argument.
    pub fn parse(s: &str) -> Option<Act> {
        let s = s.trim();
        let (name, rest) = match s.split_once(char::is_whitespace) {
            Some((n, r)) => (n, r.trim()),
            None => (s, ""),
        };
        Some(match name {
            "none" => Act::None,
            "dismiss" => Act::Dismiss {
                no_history: rest == "--no-history",
            },
            "dismiss-all" => Act::DismissAll,
            "dismiss-group" => Act::DismissGroup,
            "invoke-action" if !rest.is_empty() => Act::InvokeAction(rest.to_string()),
            "invoke-default-action" => Act::InvokeDefaultAction,
            "exec" if !rest.is_empty() => Act::Exec(rest.to_string()),
            _ => return None,
        })
    }
}

/// The default action's key, which a click on the body invokes.
pub const DEFAULT_ACTION: &str = "default";

/// Everything a criteria can say about one notification.
///
/// Colours are `Option`: unset means the look's palette decides, which is the
/// one place AVISOS does not start from mako's constants (see this module's
/// `DIVERGENCIAS`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Style {
    pub font: String,
    pub background: Option<Color>,
    pub text: Option<Color>,
    pub border: Option<Color>,
    pub progress: Option<Color>,
    pub progress_mode: ProgressMode,
    pub width: i32,
    /// The tallest a card may be, not counting the line that names the
    /// program; `0` is the bar's own three lines of body.
    pub height: i32,
    pub outer_margin: Edges,
    pub margin: Edges,
    pub padding: Edges,
    pub border_size: i32,
    pub border_radius: Edges,
    pub icons: bool,
    pub max_icon_size: i32,
    pub icon_path: String,
    pub icon_location: IconLocation,
    pub icon_border_radius: i32,
    pub markup: bool,
    pub actions: bool,
    pub history: bool,
    pub format: String,
    pub text_alignment: Align,
    /// `None` is "the urgency decides"; `Some(0)` is "until it is closed".
    pub default_timeout_ms: Option<u32>,
    pub ignore_timeout: bool,
    pub group_by: Vec<GroupField>,
    /// `-1` is "all of them".
    pub max_visible: i32,
    pub output: String,
    pub layer: Layer,
    pub anchor: Anchor,
    pub invisible: bool,
    pub on_button_left: Act,
    pub on_button_middle: Act,
    pub on_button_right: Act,
    pub on_touch: Act,
    pub on_notify: Act,
}

/// The card the bar drew before AVISOS was configurable, written as a style:
/// 360 px wide, three at a time, 12 px of padding, the look's colours.
impl Default for Style {
    fn default() -> Style {
        Style {
            font: String::new(),
            background: None,
            text: None,
            border: None,
            progress: None,
            progress_mode: ProgressMode::Over,
            width: 360,
            height: 0,
            outer_margin: Edges::all(4),
            margin: Edges {
                top: 4,
                right: 0,
                bottom: 4,
                left: 0,
            },
            padding: Edges::all(12),
            border_size: 1,
            border_radius: Edges::all(10),
            icons: true,
            max_icon_size: 48,
            icon_path: String::new(),
            icon_location: IconLocation::Left,
            icon_border_radius: 0,
            markup: true,
            actions: true,
            history: true,
            format: "%s\n%b".to_string(),
            text_alignment: Align::Left,
            default_timeout_ms: None,
            ignore_timeout: false,
            group_by: Vec::new(),
            max_visible: 3,
            output: String::new(),
            layer: Layer::Overlay,
            anchor: Anchor::BottomRight,
            invisible: false,
            on_button_left: Act::InvokeDefaultAction,
            on_button_middle: Act::None,
            on_button_right: Act::Dismiss { no_history: false },
            on_touch: Act::Dismiss { no_history: false },
            on_notify: Act::None,
        }
    }
}

/// The format a grouped card takes unless the config says another, and the
/// one the implicit `[grouped]` criteria carries.
pub const GROUPED_FORMAT: &str = "(%g) %s\n%b";

#[cfg(test)]
#[path = "mod_tests.rs"]
mod tests;
