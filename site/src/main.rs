use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const INDEX: &str = include_str!("index.html");
const CSS: &str = include_str!("site.css");
const VIZ: &str = include_str!("viz.js");
const FAVICON: &str = include_str!("favicon.svg");
const APP_JS: &str = include_str!("../legal/app.js");
const INSTALL: &str = include_str!("install.sh");

fn main() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let out = env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("dist"));

    if let Err(error) = build(&root, &out) {
        eprintln!("site build failed: {error}");
        std::process::exit(1);
    }
    println!("wrote {}", out.display());
}

fn build(root: &Path, out: &Path) -> std::io::Result<()> {
    if out.exists() {
        fs::remove_dir_all(out)?;
    }
    fs::create_dir_all(out)?;

    let html = INDEX.replace("/*__CSS__*/", CSS);
    fs::write(out.join("index.html"), html)?;
    fs::write(out.join("viz.js"), VIZ)?;
    fs::write(out.join("favicon.svg"), FAVICON)?;
    fs::write(out.join("install.sh"), INSTALL)?;

    copy_dir(&root.join("legal"), &out.join("legal"))?;
    // One shared script at the root; the legal pages reference it with ../app.js.
    fs::remove_file(out.join("legal/app.js"))?;
    fs::write(out.join("app.js"), APP_JS)?;
    Ok(())
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}
