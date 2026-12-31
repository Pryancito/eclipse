//! `org.freedesktop.portal.OpenURI`: which program opens a link, and the
//! command line that does it.
//!
//! Why the portal has to answer this
//! ---------------------------------
//! The session exports `GTK_USE_PORTAL=1` once the portal is up. Firefox reads
//! that as "ask the portal" for more than files: a link to a scheme it does not
//! handle itself (`claude://` when Claude's sign-in page hands the browser back
//! to the app, `mailto:`, `zoommtg:`) goes to `OpenURI.OpenURI` instead of
//! GIO's own lookup. A portal without the interface answers `UnknownMethod`,
//! Firefox drops the link without a word, and "Abrir Claude" does nothing.
//!
//! What this does is what `xdg-open` and GIO do for a scheme, without either
//! being in the image: the default named in a `mimeapps.list` for
//! `x-scheme-handler/<scheme>`, else the first `.desktop` entry that claims it,
//! in XDG search order. Its `Exec=` line becomes an argument vector with the
//! link put where the entry asks for it, and is started WITHOUT a shell: the
//! link comes from a web page, so it must never be read as a command.
//!
//! Everything here is pure, so the lookup and the `Exec=` expansion are tested
//! without a bus, a compositor or the files of a real desktop.

use std::path::{Path, PathBuf};

/// The interface name.
pub const IFACE_OPEN_URI: &str = "org.freedesktop.portal.OpenURI";

/// The `version` property. Version 1 is `OpenURI` and `OpenFile`; this portal
/// has `OpenURI` only (`OpenFile` takes a descriptor to a local file, which the
/// file side of the session opens by extension, see `lunarbar::open`), and a
/// client that calls `OpenFile` gets `UnknownMethod` rather than a guess.
pub const OPEN_URI_VERSION: u32 = 1;

/// The scheme of `uri`, lower-cased, when it has one (RFC 3986: a letter, then
/// letters, digits, `+`, `-` or `.`, then `:`).
pub fn scheme_of(uri: &str) -> Option<String> {
    let (scheme, _) = uri.split_once(':')?;
    let mut chars = scheme.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
        return None;
    }
    Some(scheme.to_ascii_lowercase())
}

/// The `[Desktop Entry]` keys that decide whether and how an entry opens a
/// link.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Entry {
    pub exec: String,
    pub mime_types: Vec<String>,
    /// `Hidden=true` is a deleted entry (`Hidden` in the spec), so it opens
    /// nothing. `NoDisplay` is not looked at: it hides an entry from menus,
    /// and handler-only entries set it precisely because they open links.
    pub hidden: bool,
    /// `Type=Application`; a `Link` or a `Directory` opens nothing.
    pub application: bool,
}

/// The keys of the `[Desktop Entry]` group of a `.desktop` file.
pub fn parse_entry(text: &str) -> Entry {
    let mut e = Entry::default();
    let mut in_group = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_group = line == "[Desktop Entry]";
            continue;
        }
        if !in_group || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        match k.trim() {
            "Exec" => e.exec = v.trim().to_string(),
            "MimeType" => {
                e.mime_types = v
                    .split(';')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            }
            "Hidden" => e.hidden = v.trim() == "true",
            "Type" => e.application = v.trim() == "Application",
            _ => {}
        }
    }
    e
}

/// The desktop-file ids `mimeapps.list` names as the default for `mime`, in
/// the order they are written.
pub fn mimeapps_defaults(text: &str, mime: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_group = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_group = line == "[Default Applications]";
            continue;
        }
        if !in_group {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            if k.trim() == mime {
                out.extend(
                    v.split(';')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                );
            }
        }
    }
    out
}

/// Where the lookup reads, in the spec's order of precedence.
#[derive(Clone, Debug, PartialEq)]
pub struct Search {
    /// `mimeapps.list` files, most important first: `$XDG_CONFIG_HOME`, then
    /// `$XDG_CONFIG_DIRS`, then each applications directory.
    pub mimeapps: Vec<PathBuf>,
    /// `applications` directories: `$XDG_DATA_HOME`, then `$XDG_DATA_DIRS`.
    pub applications: Vec<PathBuf>,
}

/// The search paths from the XDG variables, with the spec's defaults.
pub fn search_paths(
    home: &str,
    config_home: Option<&str>,
    config_dirs: Option<&str>,
    data_home: Option<&str>,
    data_dirs: Option<&str>,
) -> Search {
    let nonempty = |v: Option<&str>| v.filter(|s| !s.is_empty()).map(str::to_string);
    let config_home = nonempty(config_home).unwrap_or_else(|| format!("{home}/.config"));
    let config_dirs = nonempty(config_dirs).unwrap_or_else(|| "/etc/xdg".to_string());
    let data_home = nonempty(data_home).unwrap_or_else(|| format!("{home}/.local/share"));
    let data_dirs =
        nonempty(data_dirs).unwrap_or_else(|| "/usr/local/share:/usr/share".to_string());
    let mut applications = vec![PathBuf::from(&data_home).join("applications")];
    applications.extend(
        data_dirs
            .split(':')
            .filter(|d| !d.is_empty())
            .map(|d| PathBuf::from(d).join("applications")),
    );
    let mut mimeapps = vec![PathBuf::from(&config_home).join("mimeapps.list")];
    mimeapps.extend(
        config_dirs
            .split(':')
            .filter(|d| !d.is_empty())
            .map(|d| PathBuf::from(d).join("mimeapps.list")),
    );
    mimeapps.extend(applications.iter().map(|a| a.join("mimeapps.list")));
    Search {
        mimeapps,
        applications,
    }
}

/// A desktop-file id (`foo.desktop`, or `vendor-foo.desktop` for
/// `applications/vendor/foo.desktop`) and where it was found, for every entry
/// under `dir`. The first directory that has an id wins, as in the spec.
fn entries_in(
    dir: &Path,
    read_dir: &dyn Fn(&Path) -> Vec<(String, bool)>,
) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), String::new())];
    while let Some((d, prefix)) = stack.pop() {
        let mut names = read_dir(&d);
        names.sort();
        for (name, is_dir) in names {
            if is_dir {
                stack.push((d.join(&name), format!("{prefix}{name}-")));
            } else if name.ends_with(".desktop") {
                out.push((format!("{prefix}{name}"), d.join(&name)));
            }
        }
    }
    out
}

/// The entry that opens links of `scheme`, and its id.
///
/// `read` gives a file's text (None when it does not exist) and `read_dir` a
/// directory's names (with whether each is a directory), so the whole lookup
/// can run over a table in a test.
pub fn find_handler(
    scheme: &str,
    search: &Search,
    read: &dyn Fn(&Path) -> Option<String>,
    read_dir: &dyn Fn(&Path) -> Vec<(String, bool)>,
) -> Option<(String, Entry)> {
    let mime = format!("x-scheme-handler/{scheme}");
    // Every id once, from the first directory that has it.
    let mut ids: Vec<(String, PathBuf)> = Vec::new();
    for dir in &search.applications {
        for (id, path) in entries_in(dir, read_dir) {
            if !ids.iter().any(|(i, _)| *i == id) {
                ids.push((id, path));
            }
        }
    }
    let load = |id: &str| -> Option<Entry> {
        let (_, path) = ids.iter().find(|(i, _)| i == id)?;
        let e = parse_entry(&read(path)?);
        (e.application && !e.hidden && !e.exec.is_empty()).then_some(e)
    };
    // A default that names an entry which is gone, or cannot open anything,
    // falls through to the next one, as `xdg-mime query default` does.
    for list in &search.mimeapps {
        let Some(text) = read(list) else { continue };
        for id in mimeapps_defaults(&text, &mime) {
            if let Some(e) = load(&id) {
                return Some((id, e));
            }
        }
    }
    for (id, _) in &ids {
        if let Some(e) = load(id) {
            if e.mime_types.contains(&mime) {
                return Some((id.clone(), e));
            }
        }
    }
    None
}

/// The words of an `Exec=` value, per the Desktop Entry spec: separated by
/// spaces, a word in double quotes keeps its spaces, and inside quotes `\"`,
/// `` \` ``, `\$` and `\\` are the characters themselves. None when a quote is
/// left open, which the spec calls invalid.
pub fn exec_words(exec: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut quoted = false;
    let mut chars = exec.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                quoted = !quoted;
                in_word = true;
            }
            '\\' if quoted => cur.push(chars.next()?),
            ' ' | '\t' if !quoted => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            c => {
                cur.push(c);
                in_word = true;
            }
        }
    }
    if quoted {
        return None;
    }
    if in_word {
        words.push(cur);
    }
    Some(words)
}

/// The command that opens `uri` with an entry whose `Exec=` is `exec`.
///
/// `%u`, `%U`, `%f` and `%F` take the link (a field code alone in its word, as
/// the spec requires; the link is ONE argument whatever it contains). `%%` is
/// a `%`. The deprecated codes and `%i`, `%c`, `%k` are dropped: they need an
/// icon, a translated name and a path this caller does not pass, and a word
/// that is only one of them vanishes. An `Exec=` with no place for the link
/// gets it at the end, as GIO does.
pub fn command_for(exec: &str, uri: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut placed = false;
    for word in exec_words(exec)? {
        if matches!(word.as_str(), "%u" | "%U" | "%f" | "%F") {
            if !placed {
                out.push(uri.to_string());
                placed = true;
            }
            continue;
        }
        let mut w = String::new();
        let mut chars = word.chars();
        while let Some(c) = chars.next() {
            if c != '%' {
                w.push(c);
                continue;
            }
            // `%%` is a `%`. Any other code inside a longer word (`--x=%u`)
            // is one the spec forbids there, so it is dropped rather than
            // spliced into an argument.
            if chars.next() == Some('%') {
                w.push('%');
            }
        }
        if !w.is_empty() || word.is_empty() {
            out.push(w);
        }
    }
    if out.is_empty() {
        return None;
    }
    if !placed {
        out.push(uri.to_string());
    }
    Some(out)
}

/// What the session exports, from the `KEY=value` lines of labwc's
/// `environment` file (the file the session writes for its own programs, with
/// `DISPLAY`, `XDG_CURRENT_DESKTOP` and the toolkit switches). Comments, blank
/// lines and `export ` prefixes are allowed; surrounding quotes are stripped.
pub fn session_env(text: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let k = k.trim();
        if k.is_empty() || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let v = v.trim();
        let v = v
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| v.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
            .unwrap_or(v);
        out.retain(|(o, _)| o != k);
        out.push((k.to_string(), v.to_string()));
    }
    out
}

/// What `OpenURI` does with `uri`: the command that opens it, or why not.
///
/// A local file is refused here: the portal's own interface takes local files
/// through `OpenFile` with a descriptor, and launching whatever a page names
/// as `file:///…` would let it pick a file to run. A link with no handler is
/// refused too, except the web's own schemes, which fall back to the browser
/// wrapper so that a page or an app asking for `https://` still opens one.
pub fn plan(
    uri: &str,
    search: &Search,
    read: &dyn Fn(&Path) -> Option<String>,
    read_dir: &dyn Fn(&Path) -> Vec<(String, bool)>,
) -> Result<(String, Vec<String>), String> {
    let scheme = scheme_of(uri).ok_or_else(|| format!("{uri:?} no es un enlace"))?;
    if scheme == "file" {
        return Err("los ficheros locales van por OpenFile".to_string());
    }
    if let Some((id, e)) = find_handler(&scheme, search, read, read_dir) {
        let cmd = command_for(&e.exec, uri).ok_or_else(|| format!("{id}: Exec= mal formado"))?;
        return Ok((id, cmd));
    }
    if matches!(scheme.as_str(), "http" | "https") {
        return Ok((
            "eclipse-firefox".to_string(),
            vec!["eclipse-firefox".to_string(), uri.to_string()],
        ));
    }
    Err(format!("nadie abre enlaces {scheme}:"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// A file tree in a table: path -> text.
    struct Tree(BTreeMap<PathBuf, String>);

    impl Tree {
        fn new(files: &[(&str, &str)]) -> Tree {
            Tree(
                files
                    .iter()
                    .map(|(p, t)| (PathBuf::from(p), t.to_string()))
                    .collect(),
            )
        }
        fn read(&self, p: &Path) -> Option<String> {
            self.0.get(p).cloned()
        }
        fn read_dir(&self, d: &Path) -> Vec<(String, bool)> {
            let mut out: Vec<(String, bool)> = Vec::new();
            for p in self.0.keys() {
                if let Ok(rest) = p.strip_prefix(d) {
                    let mut parts = rest.components();
                    let first = parts
                        .next()
                        .unwrap()
                        .as_os_str()
                        .to_string_lossy()
                        .to_string();
                    let entry = (first, parts.next().is_some());
                    if !out.contains(&entry) {
                        out.push(entry);
                    }
                }
            }
            out
        }
        fn plan(&self, uri: &str) -> Result<(String, Vec<String>), String> {
            plan(uri, &paths(), &|p| self.read(p), &|d| self.read_dir(d))
        }
    }

    fn paths() -> Search {
        search_paths("/root", None, None, None, None)
    }

    /// The package's own entry, as claude-desktop-unofficial ships it.
    const CLAUDE: &str = "[Desktop Entry]\nName=Claude\n\
        Exec=/usr/bin/claude-desktop-unofficial %u\nType=Application\n\
        MimeType=x-scheme-handler/claude;\n";

    #[test]
    fn claude_sign_in_link_opens_the_app_that_claims_the_scheme() {
        let t = Tree::new(&[(
            "/usr/share/applications/claude-desktop-unofficial.desktop",
            CLAUDE,
        )]);
        let link = "claude://login/google-auth?code=abc&state=x y";
        assert_eq!(
            t.plan(link),
            Ok((
                "claude-desktop-unofficial.desktop".to_string(),
                vec![
                    "/usr/bin/claude-desktop-unofficial".to_string(),
                    link.to_string()
                ]
            ))
        );
    }

    #[test]
    fn mimeapps_default_wins_over_an_entry_found_first() {
        let other = CLAUDE.replace("claude-desktop-unofficial", "other");
        let t = Tree::new(&[
            ("/root/.local/share/applications/aaa.desktop", &other),
            ("/usr/share/applications/claude-desktop-unofficial.desktop", CLAUDE),
            (
                "/root/.config/mimeapps.list",
                "[Added Associations]\nx-scheme-handler/claude=aaa.desktop\n\
                 [Default Applications]\nx-scheme-handler/claude=gone.desktop;claude-desktop-unofficial.desktop\n",
            ),
        ]);
        assert_eq!(
            t.plan("claude://x").unwrap().0,
            "claude-desktop-unofficial.desktop"
        );
    }

    #[test]
    fn a_hidden_or_non_application_entry_opens_nothing() {
        let hidden = format!("{CLAUDE}Hidden=true\n");
        let link = CLAUDE.replace("Type=Application", "Type=Link");
        for text in [hidden.as_str(), link.as_str()] {
            let t = Tree::new(&[("/usr/share/applications/c.desktop", text)]);
            assert!(t.plan("claude://x").is_err(), "{text}");
        }
    }

    #[test]
    fn the_home_entry_shadows_the_system_one_with_the_same_id() {
        let mine = CLAUDE.replace("/usr/bin/claude-desktop-unofficial %u", "/opt/mine %u");
        let t = Tree::new(&[
            (
                "/root/.local/share/applications/claude-desktop-unofficial.desktop",
                &mine,
            ),
            (
                "/usr/share/applications/claude-desktop-unofficial.desktop",
                CLAUDE,
            ),
        ]);
        assert_eq!(t.plan("claude://x").unwrap().1[0], "/opt/mine");
    }

    #[test]
    fn an_entry_in_a_vendor_subdirectory_has_a_prefixed_id() {
        let t = Tree::new(&[("/usr/share/applications/vendor/claude.desktop", CLAUDE)]);
        assert_eq!(t.plan("claude://x").unwrap().0, "vendor-claude.desktop");
    }

    #[test]
    fn web_links_fall_back_to_the_browser_and_unknown_ones_are_refused() {
        let t = Tree::new(&[]);
        assert_eq!(
            t.plan("https://claude.ai").unwrap().1,
            vec!["eclipse-firefox", "https://claude.ai"]
        );
        assert!(t.plan("zoommtg://x").is_err());
        assert!(t.plan("file:///etc/passwd").is_err());
        assert!(t.plan("not a link").is_err());
        assert!(t.plan("1abc:x").is_err());
    }

    #[test]
    fn exec_expansion_follows_the_spec() {
        let u = "claude://a b;$(rm -rf /)";
        assert_eq!(
            command_for("app %U --flag", u).unwrap(),
            vec!["app", u, "--flag"]
        );
        assert_eq!(command_for("app", u).unwrap(), vec!["app", u]);
        assert_eq!(
            command_for("app %i %c %k 100%% %u", u).unwrap(),
            vec!["app", "100%", u]
        );
        assert_eq!(
            command_for("\"/opt/My App/bin\" --x=\"a \\\"b\\\"\" %u", u).unwrap(),
            vec!["/opt/My App/bin", "--x=a \"b\"", u]
        );
        assert_eq!(command_for("app %u %u", u).unwrap(), vec!["app", u]);
        assert_eq!(command_for("\"open", u), None);
        assert_eq!(command_for("", u), None);
    }

    #[test]
    fn session_env_reads_labwcs_file() {
        let env = session_env(
            "# comment\nDISPLAY=:0\nexport XDG_CURRENT_DESKTOP=labwc:wlroots\n\
             GTK_THEME=\"Adwaita:dark\"\nbad key=1\nDISPLAY=:1\n",
        );
        assert_eq!(
            env,
            vec![
                ("XDG_CURRENT_DESKTOP".into(), "labwc:wlroots".into()),
                ("GTK_THEME".into(), "Adwaita:dark".into()),
                ("DISPLAY".into(), ":1".into()),
            ]
        );
    }

    #[test]
    fn search_paths_follow_xdg_defaults_and_overrides() {
        let s = paths();
        assert_eq!(
            s.applications[0],
            PathBuf::from("/root/.local/share/applications")
        );
        assert_eq!(s.applications[2], PathBuf::from("/usr/share/applications"));
        assert_eq!(s.mimeapps[0], PathBuf::from("/root/.config/mimeapps.list"));
        let s = search_paths("/h", Some("/c"), Some(""), Some("/d"), Some("/x:/y"));
        assert_eq!(
            s.applications,
            vec![
                PathBuf::from("/d/applications"),
                PathBuf::from("/x/applications"),
                PathBuf::from("/y/applications")
            ]
        );
        assert_eq!(s.mimeapps[1], PathBuf::from("/etc/xdg/mimeapps.list"));
    }
}
