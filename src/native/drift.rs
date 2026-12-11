//! Upstream drift tolerance for launch-row discovery.
//!
//! Codex renames launch-row keys, adds environment keys and relocates its
//! packaged runtime between releases. The bridge only needs the row that
//! launches the requested native runtime, so rows are classified by runtime
//! identity when the expected key is absent, and stale packaged paths are
//! healed in memory. Upstream caches are never rewritten.

use super::launch::{LaunchRow, NativeServer};
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Environment keys that only a Computer Use (`cua_repl`) launch row carries.
const COMPUTER_ENV_MARKERS: &[&str] = &[
    "CUA_REPL_ENABLED_SURFACES",
    "CUA_REPL_CONFIRMATION_POLICY_CONFIG",
    "CUA_REPL_OMIT_CONFIRMATION_POLICY",
    "CUA_REPL_NODE_REPL_PATH",
    "CUA_REPL_BROWSER_ENV",
];

/// Environment keys that only a Browser Use (`node_repl`) launch row carries.
const BROWSER_ENV_MARKERS: &[&str] = &[
    "NODE_REPL_INSTRUCTIONS_USE_CASE_BROWSER",
    "NODE_REPL_INSTRUCTIONS_USE_CASE_CHROME",
];

/// Longest first: `OpenAI.CodexPrimaryRuntime.*` also starts with `OpenAI.Codex`.
const PACKAGE_FAMILIES: &[&str] = &["OpenAI.CodexPrimaryRuntime", "OpenAI.Codex"];

const PACKAGE_DIR: &str = "WindowsApps";

/// Classify a launch row by the runtime it starts, never by its key alone.
pub(super) fn classify_row(row: &Value) -> Option<NativeServer> {
    if has_computer_marker(row) {
        return Some(NativeServer::Computer);
    }
    if has_browser_marker(row) {
        return Some(NativeServer::Browser);
    }
    None
}

fn env_map(row: &Value) -> Option<&Map<String, Value>> {
    row.get("env").and_then(Value::as_object)
}

fn has_computer_marker(row: &Value) -> bool {
    if let Some(env) = env_map(row) {
        if COMPUTER_ENV_MARKERS
            .iter()
            .any(|marker| env.contains_key(*marker))
        {
            return true;
        }
        if env
            .get("NODE_REPL_JS_BANNER")
            .and_then(Value::as_str)
            .is_some_and(|banner| banner.contains("@oai/cua"))
        {
            return true;
        }
        if env
            .get("NODE_REPL_TOOL_OVERRIDES")
            .and_then(Value::as_str)
            .is_some_and(|overrides| overrides.contains("cua_repl"))
        {
            return true;
        }
    }
    row.get("args")
        .and_then(Value::as_array)
        .is_some_and(|args| {
            args.iter()
                .filter_map(Value::as_str)
                .any(|arg| arg == "--require-browser-access")
        })
}

fn has_browser_marker(row: &Value) -> bool {
    if env_map(row).is_some_and(|env| {
        BROWSER_ENV_MARKERS
            .iter()
            .any(|marker| env.contains_key(*marker))
    }) {
        return true;
    }
    row.get("env_vars")
        .and_then(Value::as_array)
        .is_some_and(|vars| {
            vars.iter()
                // `env_vars` entries are names or `{name, source}` objects.
                .filter_map(|var| var.as_str().or_else(|| var.get("name")?.as_str()))
                .any(|name| name.starts_with("BROWSER_USE_ACCESS_"))
        })
}

/// Pick the single row whose runtime identity matches `server`.
///
/// Classification uses runtime markers only, never the row key: unrelated MCP
/// servers (for example an SSH entry that starts a remote bridge) can be named
/// `*-cua`. Returns `None` when no row matches and also when several rows
/// match, so discovery falls through to its next source instead of guessing.
pub(super) fn select_row(
    server: NativeServer,
    rows: &Map<String, Value>,
) -> Option<(String, Value)> {
    let mut matches = rows
        .iter()
        .filter(|(_, row)| classify_row(row) == Some(server));
    let (key, row) = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some((key.clone(), row.clone()))
}

/// One line per row for diagnostics when no row matches.
pub(super) fn describe_rows(rows: &Map<String, Value>) -> Vec<String> {
    rows.iter()
        .map(|(key, row)| match classify_row(row) {
            Some(NativeServer::Computer) => format!("{key} (computer use)"),
            Some(NativeServer::Browser) => format!("{key} (browser use)"),
            None => format!("{key} (unrecognized)"),
        })
        .collect()
}

/// Absolute packaged roots such as
/// `C:\Program Files\WindowsApps\OpenAI.Codex_26.1201.5006.0_x64__2p2nqsd0c76g0`
/// referenced anywhere inside one launch-row string.
pub(super) fn packaged_roots(text: &str) -> BTreeSet<String> {
    let mut roots = BTreeSet::new();
    let lower = text.to_ascii_lowercase();
    let marker = PACKAGE_DIR.to_ascii_lowercase();
    let mut from = 0;
    while let Some(offset) = lower[from..].find(&marker) {
        let at = from + offset;
        from = at + marker.len();
        let Some(separator) = text[from..].chars().next() else {
            continue;
        };
        if separator != '\\' && separator != '/' {
            continue;
        }
        let package_start = from + separator.len_utf8();
        let package_end = text[package_start..]
            .find(|c: char| {
                matches!(
                    c,
                    '\\' | '/'
                        | '"'
                        | '\''
                        | ';'
                        | ','
                        | ' '
                        | ')'
                        | '}'
                        | ']'
                        | '\n'
                        | '\r'
                        | '\t'
                )
            })
            .map_or(text.len(), |index| package_start + index);
        let package = &text[package_start..package_end];
        if package_family(package).is_none() {
            continue;
        }
        let start = text[..at]
            .rfind(|c: char| {
                matches!(
                    c,
                    '"' | '\''
                        | ';'
                        | '='
                        | ','
                        | '('
                        | ')'
                        | '['
                        | ']'
                        | '{'
                        | '}'
                        | '\n'
                        | '\r'
                        | '\t'
                        | '|'
                        | '<'
                        | '>'
                )
            })
            .map_or(0, |index| index + 1)
            .max(drive_anchor(&text[..at]).unwrap_or(0));
        roots.insert(text[start..package_end].to_string());
    }
    roots
}

/// Byte index of the last `X:\` / `X:/` drive prefix in `prefix`.
///
/// `Program Files` keeps a space out of the delimiter set, so text written
/// directly in front of a packaged path (`--prefix C:\Program Files\…`, a
/// backtick template) would otherwise become part of the root and be dropped
/// when the root is rewritten.
fn drive_anchor(prefix: &str) -> Option<usize> {
    let bytes = prefix.as_bytes();
    (0..bytes.len().saturating_sub(2)).rev().find(|&index| {
        bytes[index].is_ascii_alphabetic()
            && bytes[index + 1] == b':'
            && matches!(bytes[index + 2], b'\\' | b'/')
    })
}

fn package_family(package: &str) -> Option<&'static str> {
    PACKAGE_FAMILIES.iter().copied().find(|family| {
        // MSIX names are `Name_Version_Arch__Publisher` (the primary runtime
        // uses `Name.vXX-…`); a sibling package must not join another family.
        package.len() > family.len()
            && package[..family.len()].eq_ignore_ascii_case(family)
            && package[family.len()..].starts_with(['_', '.'])
    })
}

fn row_strings(row: &LaunchRow) -> Vec<String> {
    let mut values = Vec::with_capacity(2 + row.args.len() + row.env.len());
    values.push(row.command.clone());
    values.extend(row.args.iter().cloned());
    values.extend(row.env.values().cloned());
    if let Some(cwd) = &row.cwd {
        values.push(cwd.to_string_lossy().into_owned());
    }
    values
}

/// Packaged roots referenced by the row that no longer exist on disk.
pub(super) fn stale_packaged_roots(row: &LaunchRow) -> BTreeSet<String> {
    let mut roots = BTreeSet::new();
    for text in row_strings(row) {
        roots.extend(packaged_roots(&text));
    }
    roots.retain(|root| !Path::new(root).is_dir());
    roots
}

/// Replace every occurrence of one packaged root in the row; returns the
/// number of replaced values. Each separator style maps to the same style of
/// the new root, so JSON and path-list values keep their own form.
pub(super) fn rewrite_root(row: &mut LaunchRow, old: &str, new: &str) -> usize {
    let variants = [
        (old.replace('/', "\\"), new.replace('/', "\\")),
        (old.replace('\\', "/"), new.replace('\\', "/")),
        (old.to_string(), new.to_string()),
    ];
    let mut replaced = 0;
    let mut fix = |text: &mut String| {
        for (from, to) in &variants {
            if from == to || !text.contains(from.as_str()) {
                continue;
            }
            replaced += text.matches(from.as_str()).count();
            *text = text.replace(from.as_str(), to.as_str());
        }
    };
    fix(&mut row.command);
    for arg in &mut row.args {
        fix(arg);
    }
    for value in row.env.values_mut() {
        fix(value);
    }
    if let Some(cwd) = &mut row.cwd {
        let mut text = cwd.to_string_lossy().into_owned();
        fix(&mut text);
        if text != cwd.to_string_lossy() {
            *cwd = PathBuf::from(text);
        }
    }
    replaced
}

/// Heal stale packaged roots in memory and report what changed.
///
/// `resolve` maps a stale root to the currently installed root of the same
/// package family; returning `None` keeps the row untouched and records why.
pub(super) fn heal_packaged_paths(
    row: &mut LaunchRow,
    warnings: &mut Vec<String>,
    resolve: impl Fn(&str) -> Option<PathBuf>,
) {
    let mut packages: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    for root in stale_packaged_roots(row) {
        let package = package_name(&root).to_string();
        packages.entry(package).or_default().push(root);
    }
    for (package, roots) in packages {
        let Some(new) = resolve(&roots[0]) else {
            warnings.push(format!(
                "packaged runtime root '{}' no longer exists and no installed package replaced it; Codex must refresh its launch row",
                roots[0]
            ));
            continue;
        };
        let new = new
            .to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .to_string();
        if roots.contains(&new) {
            continue;
        }
        let replaced = roots
            .iter()
            .map(|old| rewrite_root(row, old, &new))
            .sum::<usize>();
        warnings.push(format!(
            "healed {replaced} stale packaged path value(s) for package '{package}' from '{}' to '{new}'",
            roots[0]
        ));
    }
}

fn package_name(root: &str) -> &str {
    root.rsplit(['\\', '/']).next().unwrap_or(root)
}

/// Resolver used by discovery: reads the installed package root on Windows.
pub(super) fn default_root_resolver(root: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let package = root.rsplit(['\\', '/']).next().unwrap_or(root);
        installed_package_root(package_family(package)?)
    }
    #[cfg(not(windows))]
    {
        let _ = root;
        None
    }
}

/// Read the newest installed root of one package family from the current
/// user's AppModel repository.
#[cfg(windows)]
pub(super) fn installed_package_root(family: &str) -> Option<PathBuf> {
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{ERROR_NO_MORE_ITEMS, ERROR_SUCCESS};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER,
        KEY_READ, REG_SZ, REG_VALUE_TYPE,
    };

    const PACKAGES: &str = r"Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\Repository\Packages";
    const NAME_CAPACITY: usize = 256;

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe fn read_root(key: HKEY, subkey: &str) -> Option<PathBuf> {
        let name = wide(subkey);
        let mut child = HKEY(std::ptr::null_mut());
        if RegOpenKeyExW(key, PCWSTR(name.as_ptr()), None, KEY_READ, &mut child) != ERROR_SUCCESS {
            return None;
        }
        let value = wide("PackageRootFolder");
        let mut kind = REG_VALUE_TYPE(0);
        let mut size = 0u32;
        let mut root = None;
        if RegQueryValueExW(
            child,
            PCWSTR(value.as_ptr()),
            None,
            Some(&mut kind),
            None,
            Some(&mut size),
        ) == ERROR_SUCCESS
            && kind == REG_SZ
            && size > 0
        {
            let mut buffer = vec![0u16; (size as usize / 2) + 1];
            let mut length = (buffer.len() * 2) as u32;
            if RegQueryValueExW(
                child,
                PCWSTR(value.as_ptr()),
                None,
                Some(&mut kind),
                Some(buffer.as_mut_ptr().cast()),
                Some(&mut length),
            ) == ERROR_SUCCESS
            {
                let units = (length as usize / 2).min(buffer.len());
                let text = String::from_utf16_lossy(&buffer[..units]);
                let text = text.trim_end_matches('\0');
                if !text.is_empty() {
                    root = Some(PathBuf::from(text));
                }
            }
        }
        let _ = RegCloseKey(child);
        root
    }

    unsafe {
        let path = wide(PACKAGES);
        let mut key = HKEY(std::ptr::null_mut());
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(path.as_ptr()),
            None,
            KEY_READ,
            &mut key,
        ) != ERROR_SUCCESS
        {
            return None;
        }
        let mut best: Option<(Vec<u64>, PathBuf)> = None;
        let mut index = 0u32;
        loop {
            let mut name = [0u16; NAME_CAPACITY];
            let mut length = NAME_CAPACITY as u32;
            let status = RegEnumKeyExW(
                key,
                index,
                Some(PWSTR(name.as_mut_ptr())),
                &mut length,
                None,
                None,
                None,
                None,
            );
            if status != ERROR_SUCCESS {
                if status != ERROR_NO_MORE_ITEMS {
                    best = None;
                }
                break;
            }
            index += 1;
            let name = String::from_utf16_lossy(&name[..length as usize]);
            if package_family(&name) != Some(family) {
                continue;
            }
            let Some(root) = read_root(key, &name) else {
                continue;
            };
            if !root.is_dir() {
                continue;
            }
            let version = super::launch::plugin_version_key(&name).1;
            if best.as_ref().is_none_or(|(current, _)| version > *current) {
                best = Some((version, root));
            }
        }
        let _ = RegCloseKey(key);
        best.map(|(_, root)| root)
    }
}
