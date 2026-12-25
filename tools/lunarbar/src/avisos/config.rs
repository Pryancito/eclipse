//! The config file: mako's grammar, read into [`Config`].
//!
//! ```text
//! # ~/.config/lunar/avisos  (or ~/.config/mako/config, read too)
//! max-visible=5
//! default-timeout=8000
//! on-button-right=dismiss
//!
//! [urgency=critical]
//! border-color=#ff5555
//! default-timeout=0
//!
//! [app-name="Firefox" actionable]
//! on-button-left=invoke-action default
//!
//! [mode=no-molestar]
//! invisible=1
//! ```
//!
//! Lines are `key=value`; a line starting with `#` and an empty line are
//! skipped. A `[field=value ...]` header opens a *criteria* section, and
//! every option under it applies only to the notifications that match it.
//! Criteria are tried in the order they are written and the **last** one to
//! set an option wins, which is why a section that is written later is the
//! stronger one.
//!
//! What a parse answers
//! --------------------
//! A bad line is not a dead config: it becomes a [`Problem`] with its file
//! and line number, the line is skipped, and everything else is kept. A
//! desktop whose notifications stop because of one typo is worse than one
//! that tells you about the typo — the bar shows the problems as a
//! notification of their own.

use super::{
    Act, Align, Anchor, Color, Criteria, Edges, Field, GroupField, IconLocation, Layer,
    ProgressMode, Sort, Style, Urgency, GROUPED_FORMAT,
};

/// Config files included past this depth are not read: an `include` that
/// names itself would otherwise be a loop.
const MAX_DEPTH: usize = 8;

/// Something the parser could not read, with where it was.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    /// The file it came from, as the config named it.
    pub file: String,
    /// Counted from 1, as an editor counts.
    pub line: usize,
    pub text: String,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}: {}", self.file, self.line, self.text)
    }
}

/// One option a section sets. Every field is `None` until the section says
/// otherwise, which is what makes "the last criteria wins, option by option"
/// work: a section that sets only `border-color` leaves everything else to
/// the sections before it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Patch {
    pub font: Option<String>,
    pub background: Option<Color>,
    pub text: Option<Color>,
    pub border: Option<Color>,
    pub progress: Option<(ProgressMode, Color)>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub outer_margin: Option<Edges>,
    pub margin: Option<Edges>,
    pub padding: Option<Edges>,
    pub border_size: Option<i32>,
    pub border_radius: Option<Edges>,
    pub icons: Option<bool>,
    pub max_icon_size: Option<i32>,
    pub icon_path: Option<String>,
    pub icon_location: Option<IconLocation>,
    pub icon_border_radius: Option<i32>,
    pub markup: Option<bool>,
    pub actions: Option<bool>,
    pub history: Option<bool>,
    pub format: Option<String>,
    pub text_alignment: Option<Align>,
    /// The outer `Option` is "the section said something"; the inner one is
    /// the style's own "unset means the urgency decides".
    pub default_timeout_ms: Option<Option<u32>>,
    pub ignore_timeout: Option<bool>,
    pub group_by: Option<Vec<GroupField>>,
    pub max_visible: Option<i32>,
    pub output: Option<String>,
    pub layer: Option<Layer>,
    pub anchor: Option<Anchor>,
    pub invisible: Option<bool>,
    pub on_button_left: Option<Act>,
    pub on_button_middle: Option<Act>,
    pub on_button_right: Option<Act>,
    pub on_touch: Option<Act>,
    pub on_notify: Option<Act>,
}

impl Patch {
    /// Lay this section's options over `style`.
    pub fn apply(&self, style: &mut Style) {
        macro_rules! put {
            ($($f:ident),* $(,)?) => {
                $(if let Some(v) = self.$f.clone() { style.$f = v; })*
            };
        }
        put!(
            font,
            width,
            height,
            outer_margin,
            margin,
            padding,
            border_size,
            border_radius,
            icons,
            max_icon_size,
            icon_path,
            icon_location,
            icon_border_radius,
            markup,
            actions,
            history,
            format,
            text_alignment,
            ignore_timeout,
            group_by,
            max_visible,
            output,
            layer,
            anchor,
            invisible,
            on_button_left,
            on_button_middle,
            on_button_right,
            on_touch,
            on_notify,
        );
        // The colours are an Option in the style too: a section can only set
        // one, never put one back to "the palette decides".
        if let Some(c) = self.background {
            style.background = Some(c);
        }
        if let Some(c) = self.text {
            style.text = Some(c);
        }
        if let Some(c) = self.border {
            style.border = Some(c);
        }
        if let Some((mode, c)) = self.progress {
            style.progress = Some(c);
            style.progress_mode = mode;
        }
        if let Some(t) = self.default_timeout_ms {
            style.default_timeout_ms = t;
        }
    }

    /// Whether this section would move a notification somewhere else, which a
    /// criteria matching `grouped` or `group-index` is not allowed to do:
    /// grouping has already happened by then, and redoing it could not end.
    pub fn repositions(&self) -> bool {
        self.anchor.is_some() || self.output.is_some() || self.group_by.is_some()
    }
}

/// A criteria and the options it sets.
#[derive(Clone, Debug, PartialEq)]
pub struct Section {
    pub criteria: Criteria,
    pub patch: Patch,
    /// Where the section was written, for a problem to point at.
    pub line: usize,
}

/// A whole config: the global options and every criteria, in the order they
/// are applied.
#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    /// Dismissed notifications kept; 0 turns the history off.
    pub max_history: usize,
    pub sort: Sort,
    /// The three implicit sections first (all notifications, `[grouped]` and
    /// `[group-index=0]`), then the file's own, in order.
    pub sections: Vec<Section>,
    pub problems: Vec<Problem>,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            // What `crate::notes::MAX_ENTRIES` has always kept, not mako's
            // five: the history is a window of its own here (Super+N), not
            // just a buffer to restore the last card from.
            max_history: 100,
            sort: Sort::default(),
            sections: implicit_sections(),
            problems: Vec::new(),
        }
    }
}

/// The three sections mako keeps at the front of the list, and for the same
/// reasons: the defaults of every option, then grouped notifications hidden
/// behind one card, and then that one card made visible again.
fn implicit_sections() -> Vec<Section> {
    vec![
        Section {
            criteria: Criteria::always(),
            patch: Patch::default(),
            line: 0,
        },
        Section {
            criteria: Criteria::of(vec![Field::Grouped(true)]),
            patch: Patch {
                format: Some(GROUPED_FORMAT.to_string()),
                invisible: Some(true),
                ..Patch::default()
            },
            line: 0,
        },
        Section {
            criteria: Criteria::of(vec![Field::GroupIndex(0)]),
            patch: Patch {
                invisible: Some(false),
                ..Patch::default()
            },
            line: 0,
        },
    ]
}

impl Config {
    /// The style of a notification that matches nothing else: the global
    /// section, which is the first implicit one.
    pub fn base_style(&self) -> Style {
        let mut style = Style::default();
        if let Some(s) = self.sections.first() {
            s.patch.apply(&mut style);
        }
        style
    }
}

// ── values ───────────────────────────────────────────────────────────────────

/// `#RRGGBB` or `#RRGGBBAA`. Nothing else: a name would need a table of
/// names, and mako has none either.
pub fn color(s: &str) -> Result<Color, String> {
    let hex = s
        .strip_prefix('#')
        .ok_or_else(|| format!("«{s}» no es un color: falta la almohadilla"))?;
    if hex.len() != 6 && hex.len() != 8 {
        return Err(format!("«{s}» no es #RRGGBB ni #RRGGBBAA"));
    }
    let b = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16);
    let (Ok(r), Ok(g), Ok(bl)) = (b(0), b(2), b(4)) else {
        return Err(format!("«{s}» tiene algo que no es hexadecimal"));
    };
    let a = if hex.len() == 8 {
        b(6).map_err(|_| format!("«{s}» tiene algo que no es hexadecimal"))?
    } else {
        0xff
    };
    Ok(Color { r, g, b: bl, a })
}

/// mako's *directional value*: one, two, three or four numbers.
pub fn edges(s: &str) -> Result<Edges, String> {
    let parts: Vec<i32> = s
        .split(',')
        .map(|p| {
            p.trim()
                .parse::<i32>()
                .map_err(|_| format!("«{}» no es un número", p.trim()))
        })
        .collect::<Result<_, _>>()?;
    Ok(match parts[..] {
        [v] => Edges::all(v),
        [v, h] => Edges {
            top: v,
            right: h,
            bottom: v,
            left: h,
        },
        [t, h, b] => Edges {
            top: t,
            right: h,
            bottom: b,
            left: h,
        },
        [t, r, b, l] => Edges {
            top: t,
            right: r,
            bottom: b,
            left: l,
        },
        _ => return Err(format!("«{s}» no son de una a cuatro medidas")),
    })
}

/// `0`/`1`, `true`/`false`, `yes`/`no`.
pub fn boolean(s: &str) -> Result<bool, String> {
    match s {
        "1" | "true" | "yes" => Ok(true),
        "0" | "false" | "no" => Ok(false),
        _ => Err(format!("«{s}» no es ni sí ni no")),
    }
}

fn number(s: &str) -> Result<i32, String> {
    s.trim()
        .parse()
        .map_err(|_| format!("«{s}» no es un número"))
}

fn size(s: &str) -> Result<i32, String> {
    match number(s)? {
        n if n < 0 => Err(format!("«{s}» no puede ser negativo")),
        n => Ok(n),
    }
}

/// `progress-color=[over|source] #RRGGBBAA`.
fn progress(s: &str) -> Result<(ProgressMode, Color), String> {
    let (mode, rest) = match s.split_once(char::is_whitespace) {
        Some(("over", r)) => (ProgressMode::Over, r.trim()),
        Some(("source", r)) => (ProgressMode::Source, r.trim()),
        Some((other, _)) => return Err(format!("«{other}» no es ni over ni source")),
        None => (ProgressMode::Over, s),
    };
    Ok((mode, color(rest)?))
}

fn group_by(s: &str) -> Result<Vec<GroupField>, String> {
    if s.trim().is_empty() || s.trim() == "none" {
        return Ok(Vec::new());
    }
    s.split(',')
        .map(|f| {
            let f = f.trim();
            GroupField::parse(f).ok_or_else(|| format!("«{f}» no es un campo de agrupación"))
        })
        .collect()
}

/// Reads one `key=value` into `patch`. Unknown keys are an error, as in
/// mako: a key nobody reads is a line the user believes is doing something.
pub fn set(patch: &mut Patch, key: &str, val: &str) -> Result<(), String> {
    match key {
        "font" => patch.font = Some(val.to_string()),
        "background-color" => patch.background = Some(color(val)?),
        "text-color" => patch.text = Some(color(val)?),
        "border-color" => patch.border = Some(color(val)?),
        "progress-color" => patch.progress = Some(progress(val)?),
        "width" => patch.width = Some(size(val)?),
        "height" => patch.height = Some(size(val)?),
        "outer-margin" => patch.outer_margin = Some(edges(val)?),
        "margin" => patch.margin = Some(edges(val)?),
        "padding" => patch.padding = Some(edges(val)?),
        "border-size" => patch.border_size = Some(size(val)?),
        "border-radius" => patch.border_radius = Some(edges(val)?),
        "icons" => patch.icons = Some(boolean(val)?),
        "max-icon-size" => patch.max_icon_size = Some(size(val)?),
        "icon-path" => patch.icon_path = Some(val.to_string()),
        "icon-location" => {
            patch.icon_location = Some(
                IconLocation::parse(val)
                    .ok_or_else(|| format!("«{val}» no es left, right, top ni bottom"))?,
            )
        }
        "icon-border-radius" => patch.icon_border_radius = Some(size(val)?),
        "markup" => patch.markup = Some(boolean(val)?),
        "actions" => patch.actions = Some(boolean(val)?),
        "history" => patch.history = Some(boolean(val)?),
        "format" => patch.format = Some(unescape(val)),
        "text-alignment" => {
            patch.text_alignment = Some(
                Align::parse(val).ok_or_else(|| format!("«{val}» no es left, center ni right"))?,
            )
        }
        "default-timeout" => patch.default_timeout_ms = Some(Some(size(val)? as u32)),
        "ignore-timeout" => patch.ignore_timeout = Some(boolean(val)?),
        "group-by" => patch.group_by = Some(group_by(val)?),
        "max-visible" => patch.max_visible = Some(number(val)?.max(-1)),
        "output" => patch.output = Some(val.to_string()),
        "layer" => {
            patch.layer = Some(
                Layer::parse(val)
                    .ok_or_else(|| format!("«{val}» no es background, bottom, top ni overlay"))?,
            )
        }
        "anchor" => {
            patch.anchor =
                Some(Anchor::parse(val).ok_or_else(|| format!("«{val}» no es una posición"))?)
        }
        "invisible" => patch.invisible = Some(boolean(val)?),
        "on-button-left" => patch.on_button_left = Some(act(val)?),
        "on-button-middle" => patch.on_button_middle = Some(act(val)?),
        "on-button-right" => patch.on_button_right = Some(act(val)?),
        "on-touch" => patch.on_touch = Some(act(val)?),
        "on-notify" => patch.on_notify = Some(act(val)?),
        _ => return Err(format!("«{key}» no es una opción de avisos")),
    }
    Ok(())
}

fn act(val: &str) -> Result<Act, String> {
    Act::parse(val).ok_or_else(|| format!("«{val}» no es una acción"))
}

/// `\n` and `\\` in a format string, which is the one value where a literal
/// backslash has to survive the line.
pub fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

// ── criteria headers ─────────────────────────────────────────────────────────

/// Splits `[...]`'s insides into its fields, honouring quotes and
/// backslashes: `app-name="Google Chrome" actionable` is two fields.
pub fn split_fields(s: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut any = false;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some(e) => {
                    cur.push(e);
                    any = true;
                }
                None => return Err("una barra invertida al final".to_string()),
            },
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any {
                    out.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            c => {
                cur.push(c);
                any = true;
            }
        }
    }
    if quoted {
        return Err("falta cerrar una comilla".to_string());
    }
    if any {
        out.push(cur);
    }
    Ok(out)
}

/// One field of a criteria header.
pub fn field(token: &str) -> Result<Field, String> {
    // `!name` is the bare word said the other way round.
    if let Some(name) = token.strip_prefix('!') {
        return boolean_field(name, false);
    }
    let Some((name, value)) = token.split_once('=') else {
        return boolean_field(token, true);
    };
    Ok(match name {
        "app-name" => Field::AppName(value.to_string()),
        "app-icon" => Field::AppIcon(value.to_string()),
        "summary" => Field::Summary(value.to_string()),
        "summary~" => Field::SummaryRe(super::criteria::regex(value)?),
        "body" => Field::Body(value.to_string()),
        "body~" => Field::BodyRe(super::criteria::regex(value)?),
        "category" => Field::Category(value.to_string()),
        "desktop-entry" => Field::DesktopEntry(value.to_string()),
        "output" => Field::Output(value.to_string()),
        "mode" => Field::Mode(value.to_string()),
        "urgency" => Field::Urgency(
            Urgency::parse(value).ok_or_else(|| format!("«{value}» no es una urgencia"))?,
        ),
        "anchor" => Field::Anchor(
            Anchor::parse(value).ok_or_else(|| format!("«{value}» no es una posición"))?,
        ),
        "group-index" => Field::GroupIndex(number(value)?),
        "actionable" => Field::Actionable(boolean(value)?),
        "expiring" => Field::Expiring(boolean(value)?),
        "grouped" => Field::Grouped(boolean(value)?),
        "hidden" => Field::Hidden(boolean(value)?),
        _ => return Err(format!("«{name}» no es un campo de criterio")),
    })
}

fn boolean_field(name: &str, yes: bool) -> Result<Field, String> {
    Ok(match name {
        "actionable" => Field::Actionable(yes),
        "expiring" => Field::Expiring(yes),
        "grouped" => Field::Grouped(yes),
        "hidden" => Field::Hidden(yes),
        _ => return Err(format!("«{name}» no es un campo de sí o no")),
    })
}

// ── the file ─────────────────────────────────────────────────────────────────

/// Reads a config, with `open` standing for the file system so the parser
/// stays pure: it is given a name and answers with the text, or `None`.
pub fn parse_with(name: &str, text: &str, open: &mut dyn FnMut(&str) -> Option<String>) -> Config {
    let mut cfg = Config {
        sections: implicit_sections(),
        ..Config::default()
    };
    read_into(&mut cfg, name, text, open, 0);
    cfg
}

/// Reads a config from `text` alone; an `include` in it is a problem, since
/// there is nothing to read it with.
pub fn parse(text: &str) -> Config {
    parse_with("avisos", text, &mut |_| None)
}

fn read_into(
    cfg: &mut Config,
    name: &str,
    text: &str,
    open: &mut dyn FnMut(&str) -> Option<String>,
    depth: usize,
) {
    // Options before the first `[...]` are the global ones, which are the
    // first implicit section's.
    let mut section = 0usize;
    for (i, raw) in text.lines().enumerate() {
        let line = i + 1;
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut problem = |text: String| {
            cfg.problems.push(Problem {
                file: name.to_string(),
                line,
                text,
            })
        };
        if let Some(head) = trimmed.strip_prefix('[') {
            let Some(head) = head.strip_suffix(']') else {
                problem("falta cerrar el corchete".to_string());
                continue;
            };
            match split_fields(head).and_then(|tokens| {
                tokens
                    .iter()
                    .map(|t| field(t))
                    .collect::<Result<Vec<_>, _>>()
            }) {
                Ok(fields) => {
                    cfg.sections.push(Section {
                        criteria: Criteria::of(fields),
                        patch: Patch::default(),
                        line,
                    });
                    section = cfg.sections.len() - 1;
                }
                Err(e) => {
                    problem(e);
                    // The section's options would otherwise land in whatever
                    // section came before it, which is worse than dropping
                    // them: a style would apply to notifications nobody asked
                    // it for.
                    cfg.sections.push(Section {
                        criteria: Criteria::never(),
                        patch: Patch::default(),
                        line,
                    });
                    section = cfg.sections.len() - 1;
                }
            }
            continue;
        }
        let Some((key, val)) = trimmed.split_once('=') else {
            problem(format!("«{trimmed}» no es clave=valor"));
            continue;
        };
        let (key, val) = (key.trim(), val.trim());
        // Three options only mean something once, for the whole config.
        match key {
            "max-history" if section == 0 => {
                match size(val) {
                    Ok(n) => cfg.max_history = n as usize,
                    Err(e) => problem(e),
                }
                continue;
            }
            "sort" if section == 0 => {
                match Sort::parse(val) {
                    Some(s) => cfg.sort = s,
                    None => problem(format!("«{val}» no es +/-time ni +/-priority")),
                }
                continue;
            }
            "include" if section == 0 => {
                if depth + 1 >= MAX_DEPTH {
                    problem(format!("«{val}»: demasiados include anidados"));
                    continue;
                }
                match open(val) {
                    Some(text) => {
                        let text = text.clone();
                        read_into(cfg, val, &text, open, depth + 1);
                        // Everything after an include is global again, not
                        // part of the included file's last section.
                        section = 0;
                    }
                    None => problem(format!("«{val}» no se puede leer")),
                }
                continue;
            }
            "max-history" | "sort" | "include" => {
                problem(format!("«{key}» solo vale fuera de un criterio"));
                continue;
            }
            _ => {}
        }
        let Some(target) = cfg.sections.get_mut(section) else {
            continue;
        };
        if let Err(e) = set(&mut target.patch, key, val) {
            problem(e);
            continue;
        }
        // mako's rule, and it is not a style question: a criteria that
        // matches the grouping cannot change the grouping, or the placement
        // it was matched against would no longer be the one it asked for.
        if target.criteria.is_second_pass() && target.patch.repositions() {
            problem(format!(
                "«{key}» no se puede cambiar en un criterio de agrupación"
            ));
            match key {
                "anchor" => target.patch.anchor = None,
                "output" => target.patch.output = None,
                _ => target.patch.group_by = None,
            }
        }
    }
}

/// Where the config lives, in the order they are tried: lunar's own path
/// first, then mako's, so a config written for mako is read unchanged.
pub fn paths(home: &str, config_home: Option<&str>) -> Vec<std::path::PathBuf> {
    let base = match config_home {
        Some(d) if !d.is_empty() => std::path::PathBuf::from(d),
        _ => std::path::Path::new(home).join(".config"),
    };
    vec![
        base.join("lunar/avisos"),
        base.join("lunar/avisos.conf"),
        base.join("mako/config"),
        std::path::PathBuf::from("/etc/lunar/avisos"),
    ]
}

/// Reads the first config of [`paths`] that exists, following its includes.
/// With no config at all the answer is the defaults, which is a desktop that
/// works before anyone has configured anything.
pub fn load() -> Config {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
    let config_home = std::env::var("XDG_CONFIG_HOME").ok();
    let explicit = std::env::var("LUNAR_AVISOS_CONFIG")
        .ok()
        .filter(|s| !s.is_empty());
    let candidates: Vec<std::path::PathBuf> = match &explicit {
        Some(p) => vec![std::path::PathBuf::from(p)],
        None => paths(&home, config_home.as_deref()),
    };
    let mut open = |name: &str| -> Option<String> {
        let path = if let Some(rest) = name.strip_prefix("~/") {
            std::path::Path::new(&home).join(rest)
        } else {
            std::path::PathBuf::from(name)
        };
        std::fs::read_to_string(path).ok()
    };
    for path in candidates {
        if let Ok(text) = std::fs::read_to_string(&path) {
            return parse_with(&path.to_string_lossy(), &text, &mut open);
        }
    }
    Config::default()
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod tests;
