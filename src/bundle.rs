//! Profile bundle export/import: one portable archive of config (secrets
//! stripped), SOUL, memory, personalities, commands and skills, so a
//! profile can move between machines without copying the whole home.
//!
//! The archive is a ZIP with stored (uncompressed) entries, written and
//! read by hand — no zip dependency, and stored entries keep the format
//! trivially auditable. Import is a dry run by default and refuses path
//! traversal outside the profile root.

use crate::paths::Paths;
use anyhow::{anyhow, bail, Context, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const FORMAT: &str = "d-agent.bundle.v1";

/// CRC-32 (IEEE) as required by the ZIP format.
fn crc32(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (i, slot) in table.iter_mut().enumerate() {
        let mut crc = i as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                0xEDB8_8320 ^ (crc >> 1)
            } else {
                crc >> 1
            };
        }
        *slot = crc;
    }
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc = table[((crc ^ byte as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc ^ 0xFFFF_FFFF
}

struct Entry {
    name: String,
    data: Vec<u8>,
}

fn write_zip(entries: &[Entry]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    let mut central: Vec<u8> = Vec::new();
    for entry in entries {
        let crc = crc32(&entry.data);
        let size = entry.data.len() as u32;
        let name = entry.name.as_bytes();
        let offset = out.len() as u32;
        // Local file header.
        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&14u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&0u16.to_le_bytes()); // method: stored
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name);
        out.extend_from_slice(&entry.data);
        // Central directory record.
        central.extend_from_slice(b"PK\x01\x02");
        central.extend_from_slice(&20u16.to_le_bytes()); // version made by
        central.extend_from_slice(&14u16.to_le_bytes()); // version needed
        central.extend_from_slice(&0u16.to_le_bytes()); // flags
        central.extend_from_slice(&0u16.to_le_bytes()); // method
        central.extend_from_slice(&0u16.to_le_bytes()); // time
        central.extend_from_slice(&0u16.to_le_bytes()); // date
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra
        central.extend_from_slice(&0u16.to_le_bytes()); // comment
        central.extend_from_slice(&0u16.to_le_bytes()); // disk
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name);
    }
    let central_offset = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&central_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn read_zip(data: &[u8]) -> Result<BTreeMap<String, Vec<u8>>> {
    if data.len() < 22 {
        bail!("bundle is too small to be a zip archive");
    }
    // Find End Of Central Directory by scanning backwards.
    let eocd_sig = [b'P', b'K', 0x05, 0x06];
    let mut eocd_pos = None;
    let search_from = data.len().saturating_sub(22 + 65_576);
    let mut i = data.len().saturating_sub(4);
    loop {
        if data[i..i + 4] == eocd_sig {
            eocd_pos = Some(i);
            break;
        }
        if i == search_from {
            break;
        }
        i -= 1;
    }
    let eocd = eocd_pos.ok_or_else(|| anyhow!("end of central directory not found"))?;
    let u16_at = |pos: usize| -> Result<u16> {
        data.get(pos..pos + 2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .ok_or_else(|| anyhow!("truncated bundle"))
    };
    let u32_at = |pos: usize| -> Result<u32> {
        data.get(pos..pos + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .ok_or_else(|| anyhow!("truncated bundle"))
    };
    let count = u16_at(eocd + 10)? as usize;
    let mut cursor = u32_at(eocd + 16)? as usize;
    let mut entries = BTreeMap::new();
    for _ in 0..count {
        if data.get(cursor..cursor + 4) != Some(b"PK\x01\x02") {
            bail!("corrupt central directory");
        }
        let method = u16_at(cursor + 10)?;
        if method != 0 {
            bail!("unsupported zip entry compression method {method} (stored only)");
        }
        let compressed = u32_at(cursor + 20)? as usize;
        let name_len = u16_at(cursor + 28)? as usize;
        let extra_len = u16_at(cursor + 30)? as usize;
        let comment_len = u16_at(cursor + 32)? as usize;
        let local_offset = u32_at(cursor + 42)? as usize;
        let name_start = cursor + 46;
        let name = String::from_utf8_lossy(
            data.get(name_start..name_start + name_len)
                .ok_or_else(|| anyhow!("truncated bundle entry name"))?,
        )
        .into_owned();
        // Local header: data follows name + extra.
        if data.get(local_offset..local_offset + 4) != Some(b"PK\x03\x04") {
            bail!("corrupt local header for entry '{name}'");
        }
        let local_name_len = u16_at(local_offset + 26)? as usize;
        let local_extra_len = u16_at(local_offset + 28)? as usize;
        let data_start = local_offset + 30 + local_name_len + local_extra_len;
        let bytes = data
            .get(data_start..data_start + compressed)
            .ok_or_else(|| anyhow!("truncated bundle entry '{name}'"))?
            .to_vec();
        entries.insert(name, bytes);
        cursor = name_start + name_len + extra_len + comment_len;
    }
    Ok(entries)
}

fn add_tree(out: &mut Vec<(String, PathBuf)>, rel_dir: &str, abs_dir: &Path) {
    let mut stack = vec![(abs_dir.to_path_buf(), rel_dir.to_string())];
    while let Some((dir, rel)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            let child_rel = format!("{rel}/{name}");
            if path.is_dir() {
                stack.push((path, child_rel));
            } else if path.is_file() {
                out.push((child_rel, path));
            }
        }
    }
}

fn collect_files(paths: &Paths) -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    let add_file = |rel: &str, path: PathBuf, out: &mut Vec<(String, PathBuf)>| {
        if path.is_file() {
            out.push((rel.to_string(), path));
        }
    };
    add_file("SOUL.md", paths.soul_file(), &mut out);
    add_file("memories/MEMORY.md", paths.memory_file(), &mut out);
    add_file("memories/USER.md", paths.user_file(), &mut out);
    add_tree(&mut out, "personalities", &paths.personalities_dir());
    add_tree(&mut out, "commands", &paths.commands_dir());
    add_tree(&mut out, "skills", &paths.skills_dir());
    out.sort();
    out
}

/// Strips literal secrets from a config document before bundling.
fn redact_config(raw: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return raw.to_string();
    };
    if let Some(providers) = value.get_mut("providers").and_then(|p| p.as_object_mut()) {
        for provider in providers.values_mut() {
            if let Some(obj) = provider.as_object_mut() {
                obj.remove("api_key");
                obj.remove("runtime_api_key");
                if let Some(headers) = obj.get_mut("headers").and_then(|h| h.as_object_mut()) {
                    for key in ["Authorization", "authorization", "x-api-key", "X-Api-Key"] {
                        headers.remove(key);
                    }
                }
            }
        }
    }
    serde_json::to_string_pretty(&value).unwrap_or_else(|_| raw.to_string())
}

/// Builds a bundle archive from the profile at `paths`. Returns the
/// number of files included.
pub fn export_bundle(paths: &Paths, cfg: &crate::config::Config, out_path: &Path) -> Result<usize> {
    let mut entries: Vec<Entry> = Vec::new();
    // Config is serialized from the live config (runtime keys never
    // serialize, literal keys are stripped explicitly).
    let serialized = serde_json::to_string_pretty(cfg).context("serializing config")?;
    entries.push(Entry {
        name: "dagent.json".into(),
        data: redact_config(&serialized).into_bytes(),
    });
    let mut file_names: Vec<String> = vec!["dagent.json".into()];
    for (rel, path) in collect_files(paths) {
        let data = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        file_names.push(rel.clone());
        entries.push(Entry { name: rel, data });
    }
    let manifest = serde_json::json!({
        "format": FORMAT,
        "app_version": crate::VERSION,
        "exported_at": crate::util::now_rfc3339(),
        "profile": paths.profile,
        "files": file_names,
    });
    entries.insert(
        0,
        Entry {
            name: "manifest.json".into(),
            data: serde_json::to_string_pretty(&manifest)?.into_bytes(),
        },
    );
    let bytes = write_zip(&entries);
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(out_path, &bytes).with_context(|| format!("writing {}", out_path.display()))?;
    Ok(entries.len())
}

pub struct BundlePlan {
    pub entries: Vec<String>,
    pub manifest_ok: bool,
}

/// Reads a bundle and validates its manifest + entry paths.
pub fn plan_bundle(data: &[u8]) -> Result<BundlePlan> {
    let entries = read_zip(data)?;
    let manifest_ok = entries
        .get("manifest.json")
        .and_then(|raw| serde_json::from_slice::<serde_json::Value>(raw).ok())
        .and_then(|v| v.get("format").and_then(|f| f.as_str()).map(str::to_string))
        .map(|format| format == FORMAT)
        .unwrap_or(false);
    if !manifest_ok {
        bail!("not a d-agent bundle (manifest.json missing or wrong format)");
    }
    for name in entries.keys() {
        validate_entry_name(name)?;
    }
    Ok(BundlePlan {
        entries: entries.keys().cloned().collect(),
        manifest_ok,
    })
}

fn validate_entry_name(name: &str) -> Result<()> {
    let path = Path::new(name);
    if path.is_absolute()
        || name.starts_with('/')
        || name.starts_with('\\')
        || name.contains('\\')
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        bail!("unsafe bundle entry path: {name}");
    }
    Ok(())
}

/// Writes bundle entries under `paths.root`. `dagent.json` is only
/// written when `with_config`; `manifest.json` is never written.
pub fn apply_bundle(paths: &Paths, data: &[u8], with_config: bool) -> Result<Vec<String>> {
    let plan = plan_bundle(data)?;
    let entries = read_zip(data)?;
    let mut written = Vec::new();
    for name in &plan.entries {
        if name == "manifest.json" {
            continue;
        }
        if name == "dagent.json" && !with_config {
            continue;
        }
        let dest = paths.root.join(name);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Back up replaced memory files once.
        if (name == "memories/MEMORY.md" || name == "memories/USER.md") && dest.exists() {
            let backup = dest.with_extension("md.bak");
            let _ = std::fs::copy(&dest, backup);
        }
        std::fs::write(&dest, &entries[name])
            .with_context(|| format!("writing {}", dest.display()))?;
        written.push(name.clone());
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn crc32_matches_known_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn zip_roundtrip_preserves_entries() {
        let entries = vec![
            Entry {
                name: "a.txt".into(),
                data: b"hello".to_vec(),
            },
            Entry {
                name: "dir/b.bin".into(),
                data: vec![0, 1, 2, 255],
            },
        ];
        let bytes = write_zip(&entries);
        let read = read_zip(&bytes).unwrap();
        assert_eq!(read["a.txt"], b"hello");
        assert_eq!(read["dir/b.bin"], vec![0, 1, 2, 255]);
    }

    #[test]
    fn export_import_roundtrip_skips_config_and_secrets() {
        let home = TempDir::new().unwrap();
        let paths = Paths::discover(Some(home.path().to_path_buf()), None).unwrap();
        std::fs::write(paths.soul_file(), "soul here").unwrap();
        std::fs::write(paths.memory_file(), "- a fact").unwrap();
        let mut cfg = crate::config::Config::defaults();
        cfg.providers.get_mut("openai").unwrap().api_key = Some("sk-secret".into());
        let bundle_path = home.path().join("out.zip");
        let count = export_bundle(&paths, &cfg, &bundle_path).unwrap();
        assert!(count >= 3);
        let data = std::fs::read(&bundle_path).unwrap();
        assert!(
            !String::from_utf8_lossy(&data).contains("sk-secret"),
            "secret leaked into bundle"
        );

        let home2 = TempDir::new().unwrap();
        let paths2 = Paths::discover(Some(home2.path().to_path_buf()), None).unwrap();
        let plan = plan_bundle(&data).unwrap();
        assert!(plan.manifest_ok);
        let written = apply_bundle(&paths2, &data, false).unwrap();
        assert!(!written.iter().any(|w| w == "dagent.json"));
        assert_eq!(
            std::fs::read_to_string(paths2.soul_file()).unwrap(),
            "soul here"
        );
        assert!(std::fs::read_to_string(paths2.memory_file())
            .unwrap()
            .contains("a fact"));

        let written_cfg = apply_bundle(&paths2, &data, true).unwrap();
        assert!(written_cfg.iter().any(|w| w == "dagent.json"));
    }

    #[test]
    fn traversal_entries_are_rejected() {
        assert!(validate_entry_name("../evil").is_err());
        assert!(validate_entry_name("/abs/path").is_err());
        assert!(validate_entry_name("ok/file.md").is_ok());
    }
}
