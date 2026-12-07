//! Update visibility without new dependencies.
//!
//! The npm wrapper refreshes a small cache file with the published version;
//! the bridge only reads it, reports it in `doctor` and logs one warning when
//! an MCP connection starts. Nothing is ever downloaded or installed here.

use serde_json::Value;
use std::cmp::Ordering;
use std::path::PathBuf;

const CACHE_ENV: &str = "CODEX_BRIDGE_UPDATE_CACHE";
const PACKAGE: &str = "@delicious233/codex-browser-bridge";

/// Path of the cache file the npm wrapper writes.
pub(super) fn cache_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(CACHE_ENV).filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(path));
    }
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_CACHE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".cache"))
        });
    base.map(|base| base.join("codex-browser-bridge").join("update.json"))
}

/// Last published version recorded in the cache file.
pub(super) fn cached_latest() -> Option<String> {
    let text = std::fs::read_to_string(cache_path()?).ok()?;
    let document: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    let latest = document.get("latest")?.as_str()?.trim();
    (!latest.is_empty()).then(|| latest.to_string())
}

/// `Some(latest)` when the cached published version is newer than this build.
pub(super) fn available_update() -> Option<String> {
    let latest = cached_latest()?;
    (compare(&latest, env!("CARGO_PKG_VERSION")) == Ordering::Greater).then_some(latest)
}

/// One-line hint for `doctor` warnings and startup logs.
pub(super) fn upgrade_hint(latest: &str) -> String {
    format!(
        "published version {latest} is newer than this build {}; upgrade with `npm install -g {PACKAGE}@latest`",
        env!("CARGO_PKG_VERSION")
    )
}

/// Compare two SemVer strings; a pre-release sorts below its release.
fn compare(left: &str, right: &str) -> Ordering {
    fn parts(version: &str) -> ([u64; 3], Option<&str>) {
        let (core, pre) = match version.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (version, None),
        };
        let mut numbers = [0u64; 3];
        for (slot, part) in numbers.iter_mut().zip(core.split('.')) {
            *slot = part.parse::<u64>().unwrap_or(0);
        }
        (numbers, pre)
    }
    let (left_core, left_pre) = parts(left);
    let (right_core, right_pre) = parts(right);
    left_core
        .cmp(&right_core)
        .then_with(|| match (left_pre, right_pre) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(left), Some(right)) => left.cmp(right),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_orders_releases_and_prereleases() {
        assert_eq!(compare("3.0.5", "3.0.5"), Ordering::Equal);
        assert_eq!(compare("3.0.6", "3.0.5"), Ordering::Greater);
        assert_eq!(compare("3.1.0", "3.0.99"), Ordering::Greater);
        assert_eq!(compare("3.0.5-beta.1", "3.0.5"), Ordering::Less);
        assert_eq!(compare("3.0.5-beta.2", "3.0.5-beta.1"), Ordering::Greater);
        assert_eq!(compare("3.0", "3.0.0"), Ordering::Equal);
    }

    #[test]
    fn cache_file_drives_the_available_update() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("update.json");
        std::env::set_var(CACHE_ENV, &file);
        assert_eq!(available_update(), None, "missing cache reports nothing");

        let current = env!("CARGO_PKG_VERSION");
        std::fs::write(&file, format!("{{\"latest\":\"{current}\"}}")).unwrap();
        assert_eq!(available_update(), None, "same version is not an update");

        std::fs::write(&file, "{\"latest\":\"999.0.0\"}").unwrap();
        assert_eq!(available_update().as_deref(), Some("999.0.0"));
        assert!(upgrade_hint("999.0.0").contains(PACKAGE));

        std::fs::write(&file, "{\"latest\":\"0.0.1\"}").unwrap();
        assert_eq!(available_update(), None, "older version is not an update");

        std::fs::write(&file, "not json").unwrap();
        assert_eq!(available_update(), None, "unreadable cache reports nothing");
        std::env::remove_var(CACHE_ENV);
    }
}
