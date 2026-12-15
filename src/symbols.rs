//! Lightweight repository symbol map.
//!
//! `search_files` finds text; this index finds *definitions*. It scans
//! source files (respecting .gitignore via the `ignore` walker) for
//! declaration-shaped lines across the common languages — Rust, Python,
//! Go, JS/TS, C/C++/Java, shell — and caches the result under the profile
//! cache directory, invalidated when the newest source mtime moves.
//! No parser dependency: regexes over declaration lines keep it cheap
//! enough to run on a phone-class machine.

use crate::paths::Paths;
use anyhow::Result;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::UNIX_EPOCH;

const MAX_FILES: usize = 4_000;
const MAX_FILE_BYTES: u64 = 512 * 1024;
const SOURCE_EXTS: &[&str] = &[
    "rs", "py", "js", "jsx", "ts", "tsx", "go", "c", "h", "cpp", "cc", "hpp", "java", "rb", "sh",
    "bash", "swift", "kt", "scala", "php", "lua",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Symbol {
    pub name: String,
    pub kind: String,
    pub file: String,
    pub line: usize,
    pub signature: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CacheFile {
    root: String,
    fingerprint: u64,
    symbols: Vec<Symbol>,
}

fn patterns() -> &'static Vec<(Regex, &'static str)> {
    static PATTERNS: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        vec![
            (
                Regex::new(r"^\s*(?:pub\s+)?(?:async\s+)?fn\s+([A-Za-z_][\w]*)").unwrap(),
                "fn",
            ),
            (
                Regex::new(r"^\s*(?:pub\s+)?struct\s+([A-Za-z_][\w]*)").unwrap(),
                "struct",
            ),
            (
                Regex::new(r"^\s*(?:pub\s+)?enum\s+([A-Za-z_][\w]*)").unwrap(),
                "enum",
            ),
            (
                Regex::new(r"^\s*(?:pub\s+)?trait\s+([A-Za-z_][\w]*)").unwrap(),
                "trait",
            ),
            (
                Regex::new(r"^\s*impl(?:\s*<[^>]*>)?\s+([A-Za-z_][\w:]*)").unwrap(),
                "impl",
            ),
            (
                Regex::new(r"^\s*(?:async\s+)?def\s+([A-Za-z_][\w]*)").unwrap(),
                "fn",
            ),
            (
                Regex::new(r"^\s*class\s+([A-Za-z_][\w]*)").unwrap(),
                "class",
            ),
            (
                Regex::new(r"^func\s+(?:\([^)]*\)\s*)?([A-Za-z_][\w]*)").unwrap(),
                "fn",
            ),
            (
                Regex::new(r"^type\s+([A-Za-z_][\w]*)\s+(?:struct|interface)\b").unwrap(),
                "type",
            ),
            (
                Regex::new(r"\bfunction\s+([A-Za-z_$][\w$]*)\s*\(").unwrap(),
                "fn",
            ),
            (
                Regex::new(r"\bclass\s+([A-Za-z_$][\w$]*)\b").unwrap(),
                "class",
            ),
            (
                Regex::new(r"^\s*(?:export\s+)?(?:const|let|var)\s+([A-Za-z_$][\w$]*)\s*=")
                    .unwrap(),
                "fn",
            ),
            (
                Regex::new(
                    r"^\s*(?:pub\s+)?(?:fn|func|fun|void|static)\s+([A-Za-z_][\w]*)\s*[\(<]",
                )
                .unwrap(),
                "fn",
            ),
        ]
    })
}

fn is_source(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| SOURCE_EXTS.contains(&ext.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

fn scan_root(root: &Path) -> Result<(Vec<Symbol>, u64)> {
    let mut files: Vec<PathBuf> = Vec::new();
    let mut newest: u64 = 0;
    let walker = ignore::WalkBuilder::new(root)
        .standard_filters(true)
        .max_depth(Some(12))
        .build();
    for entry in walker {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if !path.is_file() || !is_source(path) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if meta.len() > MAX_FILE_BYTES {
            continue;
        }
        if let Ok(modified) = meta.modified() {
            if let Ok(secs) = modified.duration_since(UNIX_EPOCH) {
                newest = newest.max(secs.as_secs());
            }
        }
        files.push(path.to_path_buf());
        if files.len() >= MAX_FILES {
            break;
        }
    }
    files.sort();
    let patterns = patterns();
    let mut symbols = Vec::new();
    for path in &files {
        let Ok(content) = std::fs::read_to_string(path) else {
            continue;
        };
        let relative = path
            .strip_prefix(root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        for (index, line) in content.lines().enumerate() {
            for (regex, kind) in patterns {
                if let Some(caps) = regex.captures(line) {
                    if let Some(name) = caps.get(1) {
                        symbols.push(Symbol {
                            name: name.as_str().to_string(),
                            kind: (*kind).to_string(),
                            file: relative.clone(),
                            line: index + 1,
                            signature: crate::util::truncate_chars(line.trim(), 160),
                        });
                        break;
                    }
                }
            }
        }
    }
    symbols.sort_by(|a, b| a.file.cmp(&b.file).then(a.line.cmp(&b.line)));
    symbols.dedup_by(|a, b| a.file == b.file && a.line == b.line && a.name == b.name);
    Ok((
        symbols,
        newest ^ (files.len() as u64).wrapping_mul(0x9E37_79B9),
    ))
}

/// Scans `root` for symbols, using the cache under `paths` when the
/// fingerprint (newest source mtime + file count) is unchanged.
/// `refresh = true` rebuilds unconditionally.
pub fn scan_cached(paths: &Paths, root: &Path, refresh: bool) -> Result<Vec<Symbol>> {
    let root_key = root.to_string_lossy().to_string();
    let cache_path = paths.cache_dir().join("symbols.json");
    if !refresh {
        if let Ok(text) = std::fs::read_to_string(&cache_path) {
            if let Ok(cache) = serde_json::from_str::<CacheFile>(&text) {
                // Cheap fingerprint: recompute the file list stat only.
                if cache.root == root_key {
                    let fingerprint = scan_fingerprint(root)?;
                    if fingerprint == cache.fingerprint {
                        return Ok(cache.symbols);
                    }
                }
            }
        }
    }
    let (symbols, fingerprint) = scan_root(root)?;
    let cache = CacheFile {
        root: root_key,
        fingerprint,
        symbols: symbols.clone(),
    };
    if let Ok(text) = serde_json::to_string(&cache) {
        let _ = crate::util::atomic_write(&cache_path, &text);
    }
    Ok(symbols)
}

fn scan_fingerprint(root: &Path) -> Result<u64> {
    let mut count: u64 = 0;
    let mut newest: u64 = 0;
    let walker = ignore::WalkBuilder::new(root)
        .standard_filters(true)
        .max_depth(Some(12))
        .build();
    for entry in walker.flatten() {
        let path = entry.path();
        if !path.is_file() || !is_source(path) {
            continue;
        }
        count += 1;
        if count >= MAX_FILES as u64 {
            break;
        }
        if let Ok(meta) = entry.metadata() {
            if let Ok(modified) = meta.modified() {
                if let Ok(secs) = modified.duration_since(UNIX_EPOCH) {
                    newest = newest.max(secs.as_secs());
                }
            }
        }
    }
    Ok(newest ^ count.wrapping_mul(0x9E37_79B9))
}

/// Filters symbols by a case-insensitive substring query. Empty query
/// returns everything (bounded by `limit`).
pub fn filter<'a>(symbols: &'a [Symbol], query: &str, limit: usize) -> Vec<&'a Symbol> {
    let limit = limit.clamp(1, 500);
    let needle = query.trim().to_ascii_lowercase();
    let mut out: Vec<&Symbol> = symbols
        .iter()
        .filter(|s| needle.is_empty() || s.name.to_ascii_lowercase().contains(&needle))
        .collect();
    if !needle.is_empty() {
        out.sort_by(|a, b| {
            let rank = |s: &Symbol| -> u8 {
                let name = s.name.to_ascii_lowercase();
                if name == needle {
                    0
                } else if name.starts_with(&needle) {
                    1
                } else {
                    2
                }
            };
            rank(a).cmp(&rank(b)).then(a.name.len().cmp(&b.name.len()))
        });
    }
    out.truncate(limit);
    out
}

pub fn render(symbols: &[Symbol], query: &str, limit: usize) -> String {
    let hits = filter(symbols, query, limit);
    if hits.is_empty() {
        return if query.trim().is_empty() {
            "No symbols found.".into()
        } else {
            format!("No symbols matching '{query}'.")
        };
    }
    let mut out = format!("{} symbol(s):\n", hits.len());
    for symbol in hits {
        out.push_str(&format!(
            "{:<8} {}:{}  {}  {}\n",
            symbol.kind, symbol.file, symbol.line, symbol.name, symbol.signature
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn scans_rust_and_python_definitions() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("a.rs"),
            "pub fn build_index() {}\nstruct Widget;\nimpl Widget {}\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("b.py"),
            "def helper():\n    pass\n\nclass Thing:\n    pass\n",
        )
        .unwrap();
        let (symbols, _) = scan_root(tmp.path()).unwrap();
        let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"build_index"), "{names:?}");
        assert!(names.contains(&"Widget"));
        assert!(names.contains(&"helper"));
        assert!(names.contains(&"Thing"));
        let hits = filter(&symbols, "build", 10);
        assert_eq!(hits[0].name, "build_index");
    }

    #[test]
    fn cache_roundtrips_and_filters() {
        let tmp = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        let paths = Paths::discover(Some(home.path().to_path_buf()), None).unwrap();
        std::fs::write(tmp.path().join("a.rs"), "fn alpha() {}\n").unwrap();
        let first = scan_cached(&paths, tmp.path(), true).unwrap();
        assert_eq!(first.len(), 1);
        let second = scan_cached(&paths, tmp.path(), false).unwrap();
        assert_eq!(second, first);
        let text = render(&second, "alp", 10);
        assert!(text.contains("alpha"));
    }
}
