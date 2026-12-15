//! Offline search over the bundled documentation.
//!
//! The Markdown files in `docs/` (plus the top-level README) are embedded
//! at compile time, so `d-agent docs search <term>` works from any
//! install — no checkout, no network. This is the local equivalent of
//! asking the model to re-read the manual: cheaper, deterministic, and
//! exact about which file and line matched.

/// (display name, embedded content) for every bundled doc page.
pub const DOCS: &[(&str, &str)] = &[
    ("README.md", include_str!("../README.md")),
    ("docs/README.md", include_str!("../docs/README.md")),
    ("docs/CONFIG.md", include_str!("../docs/CONFIG.md")),
    ("docs/PROVIDERS.md", include_str!("../docs/PROVIDERS.md")),
    ("docs/MCP.md", include_str!("../docs/MCP.md")),
    ("docs/GATEWAY.md", include_str!("../docs/GATEWAY.md")),
    ("docs/HEADLESS.md", include_str!("../docs/HEADLESS.md")),
    ("docs/AUTOMATION.md", include_str!("../docs/AUTOMATION.md")),
    ("docs/TUI.md", include_str!("../docs/TUI.md")),
    ("docs/PARITY.md", include_str!("../docs/PARITY.md")),
    ("docs/FOLLOWUPS.md", include_str!("../docs/FOLLOWUPS.md")),
    ("docs/ROADMAP.md", include_str!("../docs/ROADMAP.md")),
    ("docs/TESTING.md", include_str!("../docs/TESTING.md")),
];

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DocHit {
    pub file: String,
    pub line: usize,
    pub heading: Option<String>,
    pub text: String,
    pub score: usize,
}

/// Bundled doc page names, in embedding order.
pub fn list() -> Vec<&'static str> {
    DOCS.iter().map(|(name, _)| *name).collect()
}

/// Searches every embedded page for lines containing all query terms
/// (case-insensitive). Lines matching more terms rank first; ties keep
/// document order. Multi-word queries also match as a phrase.
pub fn search(query: &str, limit: usize) -> Vec<DocHit> {
    let limit = limit.clamp(1, 200);
    let terms: Vec<String> = query
        .to_ascii_lowercase()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    if terms.is_empty() {
        return Vec::new();
    }
    let phrase = terms.join(" ");
    let mut hits: Vec<DocHit> = Vec::new();
    for (file, content) in DOCS {
        let mut heading: Option<String> = None;
        for (index, line) in content.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with('#') {
                heading = Some(trimmed.trim_start_matches('#').trim().to_string());
            }
            if trimmed.is_empty() {
                continue;
            }
            let lower = line.to_ascii_lowercase();
            let matched = terms
                .iter()
                .filter(|term| lower.contains(term.as_str()))
                .count();
            if matched == 0 {
                continue;
            }
            let mut score = matched * 10;
            if terms.len() > 1 && lower.contains(&phrase) {
                score += 25;
            }
            if matched == terms.len() {
                score += 5;
            }
            if heading
                .as_deref()
                .map(|h| {
                    terms
                        .iter()
                        .any(|t| h.to_ascii_lowercase().contains(t.as_str()))
                })
                .unwrap_or(false)
            {
                score += 3;
            }
            hits.push(DocHit {
                file: (*file).to_string(),
                line: index + 1,
                heading: heading.clone(),
                text: crate::util::truncate_chars(trimmed, 240),
                score,
            });
        }
    }
    hits.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then(a.file.cmp(&b.file))
            .then(a.line.cmp(&b.line))
    });
    hits.truncate(limit);
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_known_topics() {
        let hits = search("gateway", 50);
        assert!(!hits.is_empty());
        assert!(hits.iter().any(|h| h.file.contains("GATEWAY")));
        let hits = search("telegram allowed chats", 5);
        assert!(!hits.is_empty());
        assert!(hits[0].score >= 25);
    }

    #[test]
    fn empty_and_absent_queries_return_nothing() {
        assert!(search("", 5).is_empty());
        assert!(search("zzz-no-such-term-zzz", 5).is_empty());
    }

    #[test]
    fn bundled_docs_cover_the_reference_set() {
        let names = list();
        assert!(names.len() >= 10);
        assert!(names.contains(&"docs/CONFIG.md"));
        assert!(names.contains(&"README.md"));
    }
}
