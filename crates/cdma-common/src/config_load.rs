//! JSON config loading with optional `<name>.local.json` overrides.
//!
//! Each node config (`bts.json`, `bsc.json`, ...) may have a sibling
//! `<name>.local.json` containing a sparse override. The override is
//! deep-merged on top of the base file before deserialization, so users can
//! customize a few fields without editing the checked-in defaults.
//!
//! Merge rules:
//! - Objects merge recursively, key by key.
//! - Arrays and scalars in the overlay replace whatever is in the base.
//! - `null` in the overlay deletes the key from the base.
//!
//! See `docs/CONFIG.md` for the user-facing documentation.

use std::fs;
use std::io;
use std::path::Path;

use serde_json::Value;

pub fn load_json_with_local_override(path: &Path) -> io::Result<Value> {
    let raw = fs::read_to_string(path)?;
    let mut base = parse_json(path, &raw)?;

    if let Some(local_path) = local_override_path(path) {
        if local_path.exists() {
            let local_raw = fs::read_to_string(&local_path)?;
            let overlay = parse_json(&local_path, &local_raw)?;
            merge_json(&mut base, overlay);
        }
    }

    Ok(base)
}

/// Like [`load_json_with_local_override`], but a missing base file is not an
/// error when its `.local.json` override exists. The override alone is then
/// the config.
pub fn load_json_or_local_only(path: &Path) -> io::Result<Value> {
    if path.exists() {
        return load_json_with_local_override(path);
    }
    match local_override_path(path) {
        Some(local_path) if local_path.exists() => {
            let raw = fs::read_to_string(&local_path)?;
            parse_json(&local_path, &raw)
        }
        _ => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "{}: no such file, and no .local.json override",
                path.display()
            ),
        )),
    }
}

/// Resolves a profile name to the file holding `component`'s settings in
/// `config_dir`.
///
/// A profile name is one or more `/`-separated parts of lowercase letters,
/// digits and hyphens, so it cannot address a file outside `config_dir`. When
/// the whole name is a directory, the file is `<component>.json` inside it.
/// Otherwise the last part names the file `<component>.<last>.json` in the
/// directory the other parts give: `sprint` is `bts.sprint.json`, and
/// `one-radio/cell2` is `one-radio/bts.cell2.json`.
pub fn resolve_profile_path(
    config_dir: &Path,
    component: &str,
    profile: &str,
) -> Result<std::path::PathBuf, String> {
    let valid_part = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    };
    let parts: Vec<&str> = profile.split('/').collect();
    if !parts.iter().all(|part| valid_part(part)) {
        return Err(format!(
            "invalid {component} profile {profile:?}; use lowercase letters, digits and hyphens, with `/` between directories"
        ));
    }
    let directory = parts
        .iter()
        .fold(config_dir.to_path_buf(), |path, part| path.join(part));
    if directory.is_dir() {
        return Ok(directory.join(format!("{component}.json")));
    }
    let (name, parents) = parts.split_last().expect("split always yields a part");
    let parent = parents
        .iter()
        .fold(config_dir.to_path_buf(), |path, part| path.join(part));
    Ok(parent.join(format!("{component}.{name}.json")))
}

fn parse_json(path: &Path, raw: &str) -> io::Result<Value> {
    serde_json::from_str(raw)
        .map_err(|error| io::Error::other(format!("{}: {error}", path.display())))
}

fn local_override_path(path: &Path) -> Option<std::path::PathBuf> {
    let file_name = path.file_name()?.to_str()?;
    if file_name.ends_with(".local.json") {
        return None;
    }
    let stem = file_name
        .strip_suffix(".example.json")
        .or_else(|| file_name.strip_suffix(".json"))?;
    Some(path.with_file_name(format!("{stem}.local.json")))
}

/// Deep-merge `overlay` into `base`.
///
/// - Objects merge recursively.
/// - Arrays and scalars in `overlay` replace the value in `base`.
/// - A `null` value in `overlay` removes the key from `base`.
pub fn merge_json(base: &mut Value, overlay: Value) {
    match (base, overlay) {
        (Value::Object(b), Value::Object(o)) => {
            for (k, v) in o {
                if v.is_null() {
                    b.remove(&k);
                } else {
                    merge_json(b.entry(k).or_insert(Value::Null), v);
                }
            }
        }
        (b, o) => *b = o,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn merges_nested_objects() {
        let mut base = json!({ "a": { "x": 1, "y": 2 }, "b": 3 });
        merge_json(&mut base, json!({ "a": { "y": 20, "z": 30 } }));
        assert_eq!(base, json!({ "a": { "x": 1, "y": 20, "z": 30 }, "b": 3 }));
    }

    #[test]
    fn overlay_scalar_replaces_base() {
        let mut base = json!({ "a": 1 });
        merge_json(&mut base, json!({ "a": "two" }));
        assert_eq!(base, json!({ "a": "two" }));
    }

    #[test]
    fn overlay_array_replaces_base_array() {
        let mut base = json!({ "xs": [1, 2, 3] });
        merge_json(&mut base, json!({ "xs": [9] }));
        assert_eq!(base, json!({ "xs": [9] }));
    }

    #[test]
    fn null_overlay_deletes_key() {
        let mut base = json!({ "a": 1, "b": 2 });
        merge_json(&mut base, json!({ "a": null }));
        assert_eq!(base, json!({ "b": 2 }));
    }

    #[test]
    fn overlay_adds_new_key() {
        let mut base = json!({ "a": 1 });
        merge_json(&mut base, json!({ "b": 2 }));
        assert_eq!(base, json!({ "a": 1, "b": 2 }));
    }

    #[test]
    fn object_replaces_scalar() {
        let mut base = json!({ "a": 1 });
        merge_json(&mut base, json!({ "a": { "nested": true } }));
        assert_eq!(base, json!({ "a": { "nested": true } }));
    }

    #[test]
    fn local_override_path_for_plain_json() {
        assert_eq!(
            local_override_path(Path::new("/x/bts.json")),
            Some(Path::new("/x/bts.local.json").to_path_buf()),
        );
    }

    #[test]
    fn local_override_path_for_example_json() {
        assert_eq!(
            local_override_path(Path::new("/x/voice-gw.example.json")),
            Some(Path::new("/x/voice-gw.local.json").to_path_buf()),
        );
    }

    #[test]
    fn local_override_path_skips_local_json() {
        assert_eq!(local_override_path(Path::new("/x/bts.local.json")), None);
    }

    #[test]
    fn parse_error_names_the_config_file() {
        let error = parse_json(Path::new("config/ms.local.json"), "").unwrap_err();
        assert!(error.to_string().starts_with("config/ms.local.json: EOF"));
    }
}
