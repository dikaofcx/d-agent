//! Telegram sticker description cache (Hermes `sticker_cache.py`).
//!
//! Static stickers arrive as WebP files; the first sighting is described
//! once by the configured vision model and cached by `file_unique_id`
//! under the profile (`sticker_cache.json`). Later sightings inject the
//! cached description without spending a vision call. Animated and video
//! stickers are injected as an emoji placeholder (no frame extraction).

use crate::paths::Paths;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StickerDescription {
    pub description: String,
    pub emoji: String,
    #[serde(default)]
    pub set_name: Option<String>,
    pub cached_at: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct CacheFile {
    #[serde(default)]
    entries: BTreeMap<String, StickerDescription>,
}

pub struct StickerCache {
    path: std::path::PathBuf,
    entries: BTreeMap<String, StickerDescription>,
}

impl StickerCache {
    pub fn load(paths: &Paths) -> Self {
        let path = paths.sticker_cache_file();
        let entries = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<CacheFile>(&text).ok())
            .map(|file| file.entries)
            .unwrap_or_default();
        Self { path, entries }
    }

    pub fn get(&self, file_unique_id: &str) -> Option<&StickerDescription> {
        self.entries.get(file_unique_id)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Records a description and persists the cache. Best-effort write.
    pub fn insert(
        &mut self,
        file_unique_id: &str,
        description: &str,
        emoji: &str,
        set_name: Option<&str>,
    ) {
        self.entries.insert(
            file_unique_id.to_string(),
            StickerDescription {
                description: description.trim().to_string(),
                emoji: emoji.to_string(),
                set_name: set_name.map(str::to_string),
                cached_at: crate::util::now_rfc3339(),
            },
        );
        self.save().ok();
    }

    fn save(&self) -> Result<()> {
        let file = CacheFile {
            entries: self.entries.clone(),
        };
        let text = serde_json::to_string_pretty(&file).context("serializing sticker cache")?;
        crate::util::atomic_write(&self.path, &text)
    }
}

/// Prompt injected for a sticker the agent cannot see directly.
pub fn build_sticker_injection(description: &str, emoji: &str, set_name: Option<&str>) -> String {
    match set_name.map(str::trim).filter(|s| !s.is_empty()) {
        Some(set) => format!("[Sticker: {description} (emoji: {emoji}, set: {set})]"),
        None => format!("[Sticker: {description} (emoji: {emoji})]"),
    }
}

/// Placeholder for animated/video stickers and for unseen static ones.
pub fn sticker_placeholder(emoji: &str, kind: &str) -> String {
    format!("[Sticker: {kind} sticker, no description available (emoji: {emoji})]")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn cache_roundtrips_and_hits_skip_descriptions() {
        let home = TempDir::new().unwrap();
        let paths = Paths::discover(Some(home.path().to_path_buf()), None).unwrap();
        let mut cache = StickerCache::load(&paths);
        assert!(cache.get("abc").is_none());
        cache.insert(
            "abc",
            "A smiling cat holding a fishing rod.",
            "\u{1f600}",
            Some("cats"),
        );
        assert_eq!(cache.len(), 1);
        // Reload from disk: hit, no vision call needed.
        let reloaded = StickerCache::load(&paths);
        let hit = reloaded.get("abc").expect("cached sticker");
        assert_eq!(hit.description, "A smiling cat holding a fishing rod.");
        assert_eq!(hit.emoji, "\u{1f600}");
        assert_eq!(hit.set_name.as_deref(), Some("cats"));
    }

    #[test]
    fn injection_formats() {
        assert_eq!(
            build_sticker_injection("A cat waving.", "\u{1f44b}", Some("catpacks")),
            "[Sticker: A cat waving. (emoji: \u{1f44b}, set: catpacks)]"
        );
        assert_eq!(
            build_sticker_injection("A cat waving.", "\u{1f44b}", None),
            "[Sticker: A cat waving. (emoji: \u{1f44b})]"
        );
        assert!(sticker_placeholder("\u{1f600}", "animated").contains("animated"));
    }
}
