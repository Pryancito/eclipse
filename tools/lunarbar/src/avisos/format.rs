//! Format specifiers: what a card's text says, from the `format` option.
//!
//! ```text
//! format=%a: <b>%s</b>\n%b
//! ```
//!
//! `%a` the app, `%s` the summary, `%b` the body, `%g` how many
//! notifications are in this group, `%i` the id; `%h` and `%t` on the
//! placeholder card, for how many are hidden and how many there are in all.
//! `%%` is a per-cent sign and `\n` a new line (read when the config line is,
//! see `config::unescape`).
//!
//! Markup is not drawn, it is dropped: the bar has no Pango. `markup=1`, the
//! default, strips the tags and turns the five entities back into their
//! characters, so a client that sends `<b>bold</b>` reads as `bold` and not
//! as its own source. With `markup=0` the tags stay as the client wrote
//! them, which is what that option is for.

use super::{Notification, Style};

/// What the specifiers stand for in one card.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Fields {
    pub app: String,
    pub summary: String,
    pub body: String,
    pub id: u32,
    /// Notifications in this group, 1 when it is alone.
    pub group: usize,
    /// For the placeholder: hidden, and the total.
    pub hidden: usize,
    pub total: usize,
}

impl Fields {
    /// The fields of a notification, as the engine holds it.
    pub fn of(n: &Notification, group: usize) -> Fields {
        Fields {
            app: n.app_name.clone(),
            summary: n.summary.clone(),
            body: n.body.clone(),
            id: n.id,
            group,
            hidden: 0,
            total: 0,
        }
    }

    /// The fields of the placeholder card.
    pub fn placeholder(hidden: usize, total: usize) -> Fields {
        Fields {
            hidden,
            total,
            group: 0,
            ..Fields::default()
        }
    }
}

/// Fills `fmt` in. An unknown specifier is left as it was written: a format
/// is the user's text, and a `%` of theirs that we do not know is more
/// likely a per-cent sign than a mistake.
pub fn render(fmt: &str, f: &Fields) -> String {
    let mut out = String::with_capacity(fmt.len() + f.summary.len() + f.body.len());
    let mut chars = fmt.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('a') => out.push_str(&f.app),
            Some('s') => out.push_str(&f.summary),
            Some('b') => out.push_str(&f.body),
            Some('i') => out.push_str(&f.id.to_string()),
            Some('g') => out.push_str(&f.group.to_string()),
            Some('h') => out.push_str(&f.hidden.to_string()),
            Some('t') => out.push_str(&f.total.to_string()),
            Some('%') => out.push('%'),
            Some(other) => {
                out.push('%');
                out.push(other);
            }
            None => out.push('%'),
        }
    }
    out
}

/// The card's text under `style`: the format filled in, and the markup taken
/// out when the style asks for it.
pub fn card_text(style: &Style, f: &Fields) -> String {
    let text = render(&style.format, f);
    if style.markup {
        strip_markup(&text)
    } else {
        text
    }
}

/// The first line of a card's text is its title and the rest is its body,
/// which is what the layout draws.
pub fn title_and_body(text: &str) -> (String, String) {
    match text.split_once('\n') {
        Some((head, rest)) => (head.to_string(), rest.trim_end().to_string()),
        None => (text.to_string(), String::new()),
    }
}

/// Drops Pango tags and reads the five XML entities back.
pub fn strip_markup(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_tag = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if in_tag => {}
            '&' => {
                let mut name = String::new();
                while let Some(&n) = chars.peek() {
                    if n == ';' || name.len() > 6 {
                        break;
                    }
                    name.push(n);
                    chars.next();
                }
                let known = match name.as_str() {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" | "#39" => Some('\''),
                    _ => None,
                };
                match (known, chars.peek()) {
                    (Some(k), Some(';')) => {
                        chars.next();
                        out.push(k);
                    }
                    // Not an entity we know: the ampersand was a literal one.
                    _ => {
                        out.push('&');
                        out.push_str(&name);
                    }
                }
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
#[path = "format_tests.rs"]
mod tests;
