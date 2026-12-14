//! Replays kept by the app.
//!
//! VALORANT only keeps a handful of downloaded replays and deletes the
//! oldest as new ones arrive. When a match's replay is opened in Tracked, a
//! copy of its `.vrf` is kept in the app's data folder (`replays/<match
//! id>.vrf`, with a small `.json` describing the match) so the 2D replay keeps
//! working after VALORANT deletes its own copy. Copies stay until the user
//! deletes them in Settings.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// What the Settings list shows about a kept replay.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedReplay {
    pub match_id: String,
    pub map_id: String,
    pub queue_id: String,
    pub started_at_ms: i64,
    /// Size of the `.vrf` on disk.
    #[serde(skip)]
    pub bytes: u64,
}

/// `<data dir>/replays`.
pub fn dir() -> Option<PathBuf> {
    crate::config::data_dir().map(|d| d.join("replays"))
}

/// Match ids are UUIDs; anything else never becomes a file name.
fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

fn vrf_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{}.vrf", id.to_ascii_lowercase()))
}

fn meta_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{}.json", id.to_ascii_lowercase()))
}

/// The kept copy of `match_id`'s replay, if there is one.
pub fn find(dir: &Path, match_id: &str) -> Option<PathBuf> {
    if !valid_id(match_id) {
        return None;
    }
    let p = vrf_path(dir, match_id);
    p.is_file().then_some(p)
}

/// Copy `src` into `dir` as `meta.match_id`'s replay (if it isn't there
/// already) and return the kept copy's path. The copy is written under a
/// temporary name first, so a crash never leaves a half-written replay.
pub fn keep(dir: &Path, src: &Path, meta: &SavedReplay) -> std::io::Result<PathBuf> {
    if !valid_id(&meta.match_id) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid match id",
        ));
    }
    std::fs::create_dir_all(dir)?;
    let dest = vrf_path(dir, &meta.match_id);
    if !dest.is_file() {
        let tmp = dir.join(format!("{}.vrf.part", meta.match_id.to_ascii_lowercase()));
        std::fs::copy(src, &tmp)?;
        std::fs::rename(&tmp, &dest)?;
    }
    write_meta(dir, meta);
    Ok(dest)
}

/// Record (or refresh) what match a kept replay is.
pub fn write_meta(dir: &Path, meta: &SavedReplay) {
    if valid_id(&meta.match_id) {
        if let Ok(json) = serde_json::to_vec(meta) {
            let _ = std::fs::write(meta_path(dir, &meta.match_id), json);
        }
    }
}

/// Every kept replay, newest match first.
pub fn list(dir: &Path) -> Vec<SavedReplay> {
    let mut out: Vec<SavedReplay> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("vrf")))
        .filter_map(|p| {
            let id = p.file_stem()?.to_str()?.to_string();
            if !valid_id(&id) {
                return None;
            }
            let mut r: SavedReplay = std::fs::read(meta_path(dir, &id))
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default();
            r.match_id = id;
            r.bytes = p.metadata().map(|m| m.len()).unwrap_or(0);
            Some(r)
        })
        .collect();
    out.sort_by_key(|r| std::cmp::Reverse(r.started_at_ms));
    out
}

/// Delete `match_id`'s kept replay and its description.
pub fn delete(dir: &Path, match_id: &str) -> std::io::Result<()> {
    if !valid_id(match_id) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid match id",
        ));
    }
    let _ = std::fs::remove_file(meta_path(dir, match_id));
    match std::fs::remove_file(vrf_path(dir, match_id)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "57a72488-b0bd-490c-b7ec-df8974995ce6";

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tracked-saved-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn keeps_lists_and_deletes() {
        let root = temp_dir("roundtrip");
        let dir = root.join("replays");
        std::fs::create_dir_all(&root).unwrap();
        let src = root.join("Demos-copy.vrf");
        std::fs::write(&src, b"replay bytes").unwrap();
        let meta = SavedReplay {
            match_id: ID.into(),
            map_id: "/Game/Maps/Duality/Duality".into(),
            queue_id: "competitive".into(),
            started_at_ms: 42,
            bytes: 0,
        };
        let kept = keep(&dir, &src, &meta).unwrap();
        // VALORANT deleting its copy doesn't matter any more.
        std::fs::remove_file(&src).unwrap();
        assert_eq!(find(&dir, ID), Some(kept.clone()));
        assert_eq!(find(&dir, &ID.to_ascii_uppercase()), Some(kept));
        let listed = list(&dir);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].map_id, meta.map_id);
        assert_eq!(listed[0].bytes, 12);
        delete(&dir, ID).unwrap();
        assert!(find(&dir, ID).is_none());
        assert!(list(&dir).is_empty());
        // Deleting twice is fine.
        delete(&dir, ID).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ids_never_escape_the_folder() {
        let dir = temp_dir("ids");
        assert!(find(&dir, "../settings").is_none());
        assert!(delete(&dir, "..\\x").is_err());
        let meta = SavedReplay {
            match_id: "../../evil".into(),
            ..Default::default()
        };
        assert!(keep(&dir, Path::new("nope.vrf"), &meta).is_err());
    }
}
