//! Files found by an index Smooth keeps itself, in the spirit of Nex's
//! indexer: walk the home folder once in the background, keep every name,
//! answer word searches from memory. No Windows Search, no Everything, no
//! service. Built lazily on first use; until it is ready there are no hits.

use super::{Hit, home, of_use, words};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Folders never descended into: program machinery, not the user's files.
const SKIP: &[&str] = &["appdata", "node_modules", ".git", "__pycache__", ".cargo", ".rustup", "target"];
const MAX_ENTRIES: usize = 250_000;
const MAX_DEPTH: usize = 8;

static INDEX: OnceLock<Mutex<Option<Vec<Hit>>>> = OnceLock::new();
static STARTED: OnceLock<()> = OnceLock::new();

fn cell() -> &'static Mutex<Option<Vec<Hit>>> {
    INDEX.get_or_init(|| Mutex::new(None))
}

/// The index, once built. The first caller starts the walk in the
/// background and gets nothing until it lands.
fn snapshot() -> Vec<Hit> {
    if let Ok(g) = cell().lock() {
        if let Some(hits) = &*g {
            return hits.clone();
        }
    }
    STARTED.get_or_init(|| {
        crate::util::thread("nex-index", move || {
            let hits = home().map_or_else(Vec::new, |h| build(Path::new(&h)));
            if let Ok(mut g) = cell().lock() {
                *g = Some(hits);
            }
        });
    });
    STARTED.get_or_init(|| {});
    Vec::new()
}

/// Is the first walk still running? (Started, not landed yet.)
pub fn indexing() -> bool {
    if STARTED.get().is_none() {
        return false;
    }
    cell().lock().is_ok_and(|g| g.is_none())
}

/// Word search over the built index (see `snapshot` for readiness).
pub fn indexed(query: &str, max: usize) -> Vec<Hit> {
    search_in(&snapshot(), query, max)
}

fn build(root: &Path) -> Vec<Hit> {
    let mut out = Vec::new();
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    while let Some((dir, depth)) = stack.pop() {
        if out.len() >= MAX_ENTRIES {
            break;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            if out.len() >= MAX_ENTRIES {
                break;
            }
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let ty = entry.file_type().ok();
            let is_dir = ty.as_ref().is_some_and(|t| t.is_dir());
            let is_link = ty.as_ref().is_some_and(|t| t.is_symlink());
            if is_dir && depth < MAX_DEPTH && !SKIP.contains(&name.to_lowercase().as_str()) {
                stack.push((path.clone(), depth + 1));
            }
            let shown = path.to_string_lossy().into_owned();
            if of_use(&shown) {
                out.push(Hit { name, path: shown, folder: is_dir || (is_link && path.is_dir()) });
            }
        }
    }
    out
}

fn search_in(hits: &[Hit], query: &str, max: usize) -> Vec<Hit> {
    let words: Vec<String> = words(query).map(|w| w.to_lowercase()).collect();
    if words.is_empty() {
        return vec![];
    }
    let mut scored: Vec<(i32, &Hit)> = hits
        .iter()
        .filter_map(|h| {
            let name = h.name.to_lowercase();
            let path = h.path.to_lowercase();
            let mut score = 0;
            for w in &words {
                if name == *w {
                    score += 100;
                } else if name.starts_with(w.as_str()) {
                    score += 60;
                } else if name.contains(w.as_str()) {
                    score += 40;
                } else if path.contains(w.as_str()) {
                    score += 10;
                } else {
                    return None;
                }
            }
            Some((score, h))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.len().cmp(&b.1.name.len())));
    scored.into_iter().take(max).map(|(_, h)| h.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("smooth-nexindex-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::create_dir_all(dir.join("node_modules/pkg")).unwrap();
        std::fs::write(dir.join("docs/report-2026.txt"), "x").unwrap();
        std::fs::write(dir.join("docs/notes.md"), "x").unwrap();
        std::fs::write(dir.join("report.txt"), "x").unwrap();
        std::fs::write(dir.join("node_modules/pkg/report.txt"), "x").unwrap();
        dir
    }

    #[test]
    fn walks_names_and_skips_program_folders() {
        let dir = tree("walk");
        let hits = build(&dir);
        let names: Vec<&str> = hits.iter().map(|h| h.name.as_str()).collect();
        assert!(names.contains(&"report.txt"), "{names:?}");
        assert!(names.contains(&"docs"), "{names:?}");
        assert!(!names.iter().any(|n| n.contains("pkg")), "node_modules walked: {names:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn searches_every_word_and_ranks_exact_first() {
        let dir = tree("search");
        let hits = build(&dir);
        let found = search_in(&hits, "report", 8);
        assert_eq!(found[0].name, "report.txt", "{found:?}");
        let both = search_in(&hits, "report 2026", 8);
        assert_eq!(both.len(), 1);
        assert_eq!(both[0].name, "report-2026.txt");
        assert!(search_in(&hits, "notes", 8)[0].folder == false);
        assert!(search_in(&hits, "docs", 8).iter().any(|h| h.folder));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
