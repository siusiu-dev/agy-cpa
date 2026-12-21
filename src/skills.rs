use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

fn norm_path(p: &Path) -> String {
    let abs = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let s = abs.to_string_lossy();
    let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s);
    stripped.to_ascii_lowercase()
}

fn resolve_clean(p: &Path) -> PathBuf {
    match fs::canonicalize(p) {
        Ok(c) => {
            let s = c.to_string_lossy();
            if let Some(rest) = s.strip_prefix(r"\\?\") {
                PathBuf::from(rest)
            } else {
                c
            }
        }
        Err(_) => p.to_path_buf(),
    }
}

pub fn register_skills(home: &Path, folders: &[PathBuf]) -> Result<(), String> {
    let manifest = home.join(".gemini").join("config").join("skills.json");
    let mut saved: Value = if manifest.is_file() {
        let raw = fs::read_to_string(&manifest).map_err(|e| format!("Failed reading skills.json: {e}"))?;
        let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
        serde_json::from_str(trimmed).map_err(|e| format!("Invalid skills.json: {e}"))?
    } else {
        json!({})
    };

    if !saved.is_object() {
        saved = json!({});
    }
    let obj = saved.as_object_mut().unwrap();
    if !obj.get("entries").map(|v| v.is_array()).unwrap_or(false) {
        obj.insert("entries".to_string(), json!([]));
    }
    let entries = obj.get_mut("entries").unwrap().as_array_mut().unwrap();

    let mut known: HashSet<String> = HashSet::new();
    for entry in entries.iter() {
        if let Some(p) = entry.get("path").and_then(|v| v.as_str()) {
            known.insert(norm_path(Path::new(p)));
        }
    }

    let mut added = false;
    for folder in folders {
        if folder.is_dir() {
            let resolved = resolve_clean(folder);
            let key = resolved.to_string_lossy().to_ascii_lowercase();
            if known.insert(key) {
                entries.push(json!({ "path": resolved.to_string_lossy().to_string() }));
                added = true;
            }
        }
    }

    if added {
        if let Some(parent) = manifest.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("Failed creating skills dir: {e}"))?;
        }
        let out = serde_json::to_string_pretty(&saved).map_err(|e| format!("Failed serializing skills.json: {e}"))?;
        fs::write(&manifest, out).map_err(|e| format!("Failed writing skills.json: {e}"))?;
    }
    Ok(())
}
