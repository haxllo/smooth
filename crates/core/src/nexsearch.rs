//! Query operators for Start search, ported from Nex's query DSL
//! (haxllo/nex, MIT) and adapted to Smooth's hits. Operators:
//! `@apps`/`@files`/`@folders`/`@all`/`@commands` (or `mode:`) restrict what
//! answers, `>` or a bare `@word` means commands only, `ext:` keeps one
//! file extension, `NOT`/`-term` excludes, `OR` starts an alternative group
//! of required words. `modified:`/`created:` parse (today/week/month) but
//! file hits carry no dates yet, so they do not filter in this slice.

use crate::search::plain;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    All,
    Apps,
    Files,
    Folders,
    Commands,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Window {
    Today,
    Week,
    Month,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Parsed {
    /// The words left to search for, operators removed (quotes flattened).
    pub free_text: String,
    pub mode: Mode,
    pub extension: Option<String>,
    /// Alternative groups of required words, each already `plain()`-ed.
    pub groups: Vec<Vec<String>>,
    pub excludes: Vec<String>,
    pub modified: Option<Window>,
    pub created: Option<Window>,
}

fn mode_of(word: &str) -> Option<Mode> {
    match word.trim().to_ascii_lowercase().as_str() {
        "apps" | "app" => Some(Mode::Apps),
        "files" | "file" => Some(Mode::Files),
        "folders" | "folder" | "dirs" | "dir" => Some(Mode::Folders),
        "commands" | "command" | "actions" | "cmd" | "clip" | "clipboard" => Some(Mode::Commands),
        "all" => Some(Mode::All),
        _ => None,
    }
}

fn window_of(word: &str) -> Option<Window> {
    match word.trim().to_ascii_lowercase().as_str() {
        "today" => Some(Window::Today),
        "week" | "last_week" => Some(Window::Week),
        "month" | "last_month" => Some(Window::Month),
        _ => None,
    }
}

fn prefixed<'a>(token: &'a str, prefix: &str) -> Option<&'a str> {
    token
        .strip_prefix(prefix)
        .or_else(|| token.strip_prefix(&prefix.to_ascii_uppercase()))
}

fn tokens(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    for c in input.chars() {
        if c == '"' {
            quoted = !quoted;
            continue;
        }
        if c.is_whitespace() && !quoted {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            continue;
        }
        cur.push(c);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

impl Parsed {
    pub fn parse(query: &str) -> Self {
        let raw = query.trim();
        let mut mode = Mode::All;
        let mut working = raw;
        if let Some(rest) = working.strip_prefix('>') {
            mode = Mode::Commands;
            working = rest.trim_start();
        } else if let Some(rest) = working.strip_prefix('@') {
            let first = rest.split_whitespace().next().unwrap_or("");
            // `@apps notes` consumes the mode word; a bare `@clip` keeps its
            // word as the command query, like Nex.
            let after = rest[first.len()..].trim_start();
            match mode_of(first) {
                Some(m) => {
                    mode = m;
                    working = if after.is_empty() && m == Mode::Commands { rest } else { after };
                }
                None => {
                    mode = Mode::Commands;
                    working = rest;
                }
            }
        }
        let mut groups: Vec<Vec<String>> = vec![Vec::new()];
        let mut excludes = Vec::new();
        let mut free: Vec<String> = Vec::new();
        let mut extension = None;
        let mut modified = None;
        let mut created = None;
        let mut expect_not = false;
        for token in tokens(working) {
            let upper = token.to_ascii_uppercase();
            if upper == "AND" {
                continue;
            }
            if upper == "OR" {
                groups.push(Vec::new());
                expect_not = false;
                continue;
            }
            if upper == "NOT" {
                // A leading NOT with nothing before it is the word itself:
                // people search "not" meaning Notepad and Notion.
                if free.is_empty() && excludes.is_empty() && groups.iter().all(|g| g.is_empty()) {
                    groups.last_mut().unwrap().push(plain(&token));
                    free.push(token.clone());
                    continue;
                }
                expect_not = true;
                continue;
            }
            if let Some(value) = token.strip_prefix('@').and_then(mode_of) {
                mode = value;
                expect_not = false;
                continue;
            }
            if let Some(value) = prefixed(&token, "mode:") {
                if let Some(m) = mode_of(value) {
                    mode = m;
                }
                expect_not = false;
                continue;
            }
            if let Some(value) = prefixed(&token, "ext:").or_else(|| prefixed(&token, "extension:")) {
                let ext: String = value.trim().trim_start_matches('.').chars().flat_map(char::to_lowercase).collect();
                if !ext.is_empty() {
                    extension = Some(ext);
                }
                expect_not = false;
                continue;
            }
            if let Some(value) = prefixed(&token, "modified:") {
                modified = window_of(value);
                expect_not = false;
                continue;
            }
            if let Some(value) = prefixed(&token, "created:") {
                created = window_of(value);
                expect_not = false;
                continue;
            }
            let negative = token.starts_with('-') && token.len() > 1;
            let term = if negative { &token[1..] } else { &token };
            let term = plain(term);
            if term.is_empty() {
                expect_not = false;
                continue;
            }
            if expect_not || negative {
                excludes.push(term);
            } else {
                if groups.is_empty() {
                    groups.push(Vec::new());
                }
                groups.last_mut().unwrap().push(term);
                free.push(token.clone());
            }
            expect_not = false;
        }
        groups.retain(|g| !g.is_empty());
        Parsed {
            free_text: free.join(" "),
            mode,
            extension,
            groups,
            excludes,
            modified,
            created,
        }
    }

    /// Does this text survive the word operators? Groups are alternatives:
    /// some group must be fully inside the text. Excluded words never are.
    pub fn accepts(&self, text: &str) -> bool {
        let hay = plain(text);
        self.excludes.iter().all(|w| !hay.contains(w.as_str()))
            && (self.groups.is_empty() || self.groups.iter().any(|g| g.iter().all(|w| hay.contains(w.as_str()))))
    }

    /// Does a file hit survive mode + extension + word operators?
    pub fn accepts_file(&self, name: &str, path: &str, folder: bool) -> bool {
        match self.mode {
            Mode::Folders if !folder => return false,
            Mode::Apps | Mode::Commands => return false,
            _ => {}
        }
        if let Some(ext) = &self.extension {
            let lower = path.to_ascii_lowercase();
            if folder || !lower.ends_with(&format!(".{ext}")) {
                return false;
            }
        }
        self.accepts(&format!("{name} {path}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mode_ext_groups_and_excludes() {
        let p = Parsed::parse("@apps ext:md report OR notes NOT draft -temp modified:week");
        assert_eq!(p.mode, Mode::Apps);
        assert_eq!(p.extension.as_deref(), Some("md"));
        assert_eq!(p.modified, Some(Window::Week));
        assert_eq!(p.groups, vec![vec!["report".to_string()], vec!["notes".to_string()]]);
        assert_eq!(p.excludes, vec!["draft".to_string(), "temp".to_string()]);
        assert_eq!(p.free_text, "report notes");
    }

    #[test]
    fn command_prefix_and_bare_at() {
        let p = Parsed::parse(">shut down");
        assert_eq!(p.mode, Mode::Commands);
        assert_eq!(p.free_text, "shut down");
        let p = Parsed::parse("@clip");
        assert_eq!(p.mode, Mode::Commands);
    }

    #[test]
    fn at_mode_token_keeps_following_text() {
        let p = Parsed::parse("@files report");
        assert_eq!(p.mode, Mode::Files);
        assert_eq!(p.free_text, "report");
        let p = Parsed::parse("notes");
        assert_eq!(p.mode, Mode::All);
        assert_eq!(p.free_text, "notes");
    }

    #[test]
    fn accepts_terms_and_files() {
        let p = Parsed::parse("report OR notes NOT draft");
        assert!(p.accepts("Weekly Report 2026"));
        assert!(p.accepts("my notes on rust"));
        assert!(!p.accepts("report draft v2"));
        assert!(!p.accepts("unrelated thing"));
        let p = Parsed::parse("@folders ext:md notes");
        assert!(!p.accepts_file("notes.md", r"C:\notes.md", false));
        // An extension filter keeps files only; folders have none.
        assert!(!p.accepts_file("notes folder", r"C:\notes folder", true));
        let p = Parsed::parse("@folders notes");
        assert!(p.accepts_file("notes folder", r"C:\notes folder", true));
        let p = Parsed::parse("ext:md notes");
        assert!(p.accepts_file("notes.md", r"C:\x\notes.md", false));
        assert!(!p.accepts_file("notes.txt", r"C:\x\notes.txt", false));
    }
}
