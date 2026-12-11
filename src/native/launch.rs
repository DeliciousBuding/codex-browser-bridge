use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use super::drift;

pub(super) fn json_rows<'a>(
    rows: impl Iterator<Item = (&'a String, &'a toml::Value)>,
) -> Map<String, Value> {
    rows.filter_map(|(key, row)| serde_json::to_value(row).ok().map(|row| (key.clone(), row)))
        .collect()
}

fn describe_rows(rows: &Map<String, Value>) -> String {
    let described = drift::describe_rows(rows);
    if described.is_empty() {
        "none".to_string()
    } else {
        described.join(", ")
    }
}

pub(super) fn describe_config_rows(path: &Path) -> String {
    // A readable configuration without an `mcp_servers` table has no rows to
    // describe; only an unreadable or invalid file is reported as unreadable.
    let Ok(text) = std::fs::read_to_string(path) else {
        return "unreadable".to_string();
    };
    let Ok(document) = toml::from_str::<toml::Value>(&text) else {
        return "unreadable".to_string();
    };
    let Some(table) = document.get("mcp_servers").and_then(toml::Value::as_table) else {
        return "none".to_string();
    };
    describe_rows(&json_rows(table.iter()))
}

pub(super) const DEFAULT_START_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(300);
#[cfg(unix)]
const CORE_ENV_VARS: &[&str] = &[
    "HOME",
    "LOGNAME",
    "PATH",
    "SHELL",
    "USER",
    "__CF_USER_TEXT_ENCODING",
    "LANG",
    "LC_ALL",
    "TERM",
    "TMPDIR",
    "TZ",
];

#[cfg(windows)]
const CORE_ENV_VARS: &[&str] = &[
    "PATH",
    "PATHEXT",
    "SHELL",
    "COMSPEC",
    "SYSTEMROOT",
    "WINDIR",
    "SYSTEMDRIVE",
    "USERNAME",
    "USERDOMAIN",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMW6432",
    "PROGRAMDATA",
    "LOCALAPPDATA",
    "APPDATA",
    "TEMP",
    "TMP",
    "TMPDIR",
];

const CUSTOM_CA_ENV_VARS: &[&str] = &[
    "CODEX_CA_CERTIFICATE",
    "SSL_CERT_FILE",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "NODE_EXTRA_CA_CERTS",
    "GIT_SSL_CAINFO",
    "CARGO_HTTP_CAINFO",
    "PIP_CERT",
    "BUNDLE_SSL_CA_CERT",
    "npm_config_cafile",
    "NPM_CONFIG_CAFILE",
];

const NON_INHERITABLE_ENV_VARS: &[&str] = &[
    "CODEX_EXEC_SERVER_NOISE_AUTH_TOKEN",
    "NODE_REPL_AUTH_TOKEN",
    "CODEX_GUARDIAN_DECISIONS_API_KEY",
    "OPENAI_FEDERATION_RULE_ID",
    "OPENAI_IDENTITY_TOKEN_FILE",
    "OPENAI_WORKLOAD_IDENTITY_CONTEXT",
];

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum NativeEnvVar {
    Name(String),
    Config {
        name: String,
        #[serde(default)]
        source: Option<String>,
    },
}

impl NativeEnvVar {
    fn name(&self) -> &str {
        match self {
            Self::Name(name) => name,
            Self::Config { name, .. } => name,
        }
    }

    fn source(&self) -> Option<&str> {
        match self {
            Self::Name(_) => None,
            Self::Config { source, .. } => source.as_deref(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeServer {
    Computer,
    Browser,
}

impl NativeServer {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Computer => "cua_repl",
            Self::Browser => "node_repl",
        }
    }

    fn surface(self) -> &'static str {
        match self {
            Self::Computer => "computer",
            Self::Browser => "native-browser",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct LaunchRow {
    pub(super) command: String,
    #[serde(default)]
    pub(super) args: Vec<String>,
    #[serde(default)]
    pub(super) env: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) env_vars: Vec<NativeEnvVar>,
    #[serde(default)]
    pub(super) cwd: Option<PathBuf>,
    #[serde(default)]
    pub(super) enabled: Option<bool>,
    #[serde(default)]
    pub(super) startup_timeout_sec: Option<f64>,
    #[serde(default)]
    pub(super) startup_timeout_ms: Option<u64>,
    #[serde(default)]
    pub(super) tool_timeout_sec: Option<f64>,
    #[serde(default)]
    pub(super) enabled_tools: Option<Vec<String>>,
    #[serde(default)]
    pub(super) disabled_tools: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ConfigSource {
    ExplicitConfig { path: PathBuf },
    CodexConfigToml { path: PathBuf },
    BundledPluginCache { path: PathBuf, version: String },
}

#[derive(Debug, Clone)]
pub struct Launch {
    pub(super) server: NativeServer,
    config_source: ConfigSource,
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub env_vars: Vec<NativeEnvVar>,
    pub cwd: Option<PathBuf>,
    pub enabled: Option<bool>,
    pub startup_timeout_sec: Option<f64>,
    pub startup_timeout_ms: Option<u64>,
    pub tool_timeout_sec: Option<f64>,
    pub enabled_tools: Option<Vec<String>>,
    pub disabled_tools: Option<Vec<String>>,
    /// Non-fatal upstream drift observed while discovering this launch row.
    pub warnings: Vec<String>,
    /// Key the row was selected under; differs from the expected key when the
    /// row was matched by runtime identity.
    pub selected_key: Option<String>,
}

impl Launch {
    /// Read the native host's launch configuration; never rewrite generated caches.
    pub fn discover(server: NativeServer, explicit: Option<&Path>) -> Result<Self> {
        if let Some(path) = explicit {
            return Self::read(
                server,
                path,
                ConfigSource::ExplicitConfig { path: path.into() },
            );
        }
        let home = codex_home_dir()?;
        // Explicit native MCP tables own runtime paths/display context. Cache
        // templates can be stale or lack the host's current X11 environment.
        let native_config = home.join("config.toml");
        if native_config.is_file() {
            let text = std::fs::read_to_string(&native_config)
                .context("read Codex native configuration")?;
            if let Some(launch) = Self::from_toml(server, &text, native_config.clone())? {
                return Ok(launch);
            }
        }
        if matches!(server, NativeServer::Browser) {
            bail!(
                "native node_repl launch configuration unavailable in {} (mcp_servers rows: {}); configure [mcp_servers.node_repl] in Codex or pass --native-config <MCP JSON>",
                native_config.display(),
                describe_config_rows(&native_config)
            );
        }
        let cache = home.join("plugins/cache/openai-bundled/unified-computer-use");
        if let Some((version, path)) = newest_plugin_file(&cache, Path::new(".mcp.json")) {
            let source = ConfigSource::BundledPluginCache {
                path: path.clone(),
                version,
            };
            return Self::read(server, &path, source);
        }
        bail!(
            "installed native cua_repl launch configuration unavailable (mcp_servers rows in {}: {}); start the native app or pass --native-config <MCP JSON>",
            native_config.display(),
            describe_config_rows(&native_config)
        );
    }

    pub(super) fn from_toml(
        server: NativeServer,
        text: &str,
        path: PathBuf,
    ) -> Result<Option<Self>> {
        let document: toml::Value = toml::from_str(text).map_err(|err: toml::de::Error| {
            let line = err.span().map(|span| {
                text.as_bytes()[..span.start.min(text.len())]
                    .iter()
                    .filter(|b| **b == b'\n')
                    .count()
                    + 1
            });
            anyhow::anyhow!(
                "invalid Codex configuration TOML{}",
                line.map(|n| format!(" at line {n}")).unwrap_or_default()
            )
        })?;
        let Some(table) = document.get("mcp_servers").and_then(toml::Value::as_table) else {
            return Ok(None);
        };
        if let Some(row) = table.get(server.name()) {
            // TOML supports nonfinite floats. Preserve them for timeout validation, and
            // keep serde's source values out of diagnostics for ill-typed config rows.
            let row = row.clone().try_into().map_err(|_| {
                anyhow::anyhow!(
                    "invalid native {} launch row in Codex configuration TOML",
                    server.name()
                )
            })?;
            let mut launch = Self::from_row(server, row, ConfigSource::CodexConfigToml { path })?;
            launch.selected_key = Some(server.name().to_string());
            return Ok(Some(launch));
        }
        let rows = json_rows(table.iter());
        Self::from_rows(server, &rows, ConfigSource::CodexConfigToml { path })
    }

    /// Select a row by runtime identity when the expected key is absent.
    fn from_rows(
        server: NativeServer,
        rows: &Map<String, Value>,
        config_source: ConfigSource,
    ) -> Result<Option<Self>> {
        let Some((key, row)) = drift::select_row(server, rows) else {
            return Ok(None);
        };
        let row: LaunchRow = serde_json::from_value(row).map_err(|_| {
            anyhow::anyhow!("invalid native {} launch row '{}'", server.name(), key)
        })?;
        let mut launch = Self::from_row(server, row, config_source)?;
        launch.selected_key = Some(key.clone());
        launch.warnings.push(format!(
            "native launch row key '{}' is absent; selected '{}' by runtime identity",
            server.name(),
            key
        ));
        Ok(Some(launch))
    }

    fn read(server: NativeServer, path: &Path, source: ConfigSource) -> Result<Self> {
        let text = std::fs::read_to_string(path).context("read native MCP configuration")?;
        let document: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))?;
        let rows = document
            .get("mcpServers")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some(row) = rows.get(server.name()) {
            let row: LaunchRow = serde_json::from_value(row.clone())
                .map_err(|_| anyhow::anyhow!("invalid native {} launch row", server.name()))?;
            let mut launch = Self::from_row(server, row, source)?;
            launch.selected_key = Some(server.name().to_string());
            return Ok(launch);
        }
        Self::from_rows(server, &rows, source)?.with_context(|| {
            format!(
                "native configuration must contain mcpServers.{} (rows: {})",
                server.name(),
                describe_rows(&rows)
            )
        })
    }

    fn from_row(
        server: NativeServer,
        mut row: LaunchRow,
        config_source: ConfigSource,
    ) -> Result<Self> {
        let mut warnings = Vec::new();
        for env_var in &row.env_vars {
            if let Some(source) = env_var.source().filter(|source| *source != "local") {
                warnings.push(format!(
                    "ignoring env_vars entry '{}' with source '{}'; local stdio cannot forward it",
                    env_var.name(),
                    source
                ));
            }
        }
        drift::heal_packaged_paths(&mut row, &mut warnings, drift::default_root_resolver);
        let launch = Self {
            server,
            config_source,
            command: row.command,
            args: row.args,
            env: row.env,
            env_vars: row.env_vars,
            cwd: row.cwd,
            enabled: row.enabled,
            startup_timeout_sec: row.startup_timeout_sec,
            startup_timeout_ms: row.startup_timeout_ms,
            tool_timeout_sec: row.tool_timeout_sec,
            enabled_tools: row.enabled_tools,
            disabled_tools: row.disabled_tools,
            warnings,
            selected_key: None,
        };
        launch.validated()
    }

    fn validated(mut self) -> Result<Self> {
        if self.enabled == Some(false) {
            bail!(
                "native {} launch configuration is disabled",
                self.server.name()
            );
        }
        if self.command.trim().is_empty() {
            bail!("native command must be nonempty");
        }
        let command = Path::new(&self.command);
        if command.is_absolute() && !command.is_file() {
            bail!("native command must identify an installed executable");
        }
        let environment = self.environment()?;
        if matches!(self.server, NativeServer::Computer) {
            if let Some(repl) = env_value(&environment, "CUA_REPL_NODE_REPL_PATH") {
                let repl = Path::new(repl);
                if !repl.is_absolute() || !repl.is_file() {
                    // Diagnostics name the key only; runtime env values stay out of logs.
                    self.warnings.push(
                        "CUA_REPL_NODE_REPL_PATH is not an installed executable; the native runtime may fail to start"
                            .to_string(),
                    );
                }
            }
        }
        self.startup_timeout()?;
        self.tool_timeout()?;
        Ok(self)
    }

    pub(super) fn environment(&self) -> Result<BTreeMap<OsString, OsString>> {
        self.environment_from(|name| std::env::var_os(name))
    }

    pub(super) fn environment_from(
        &self,
        host_env: impl Fn(&str) -> Option<OsString>,
    ) -> Result<BTreeMap<OsString, OsString>> {
        let mut environment = CORE_ENV_VARS
            .iter()
            .filter_map(|name| host_env(name).map(|value| (OsString::from(name), value)))
            .collect::<BTreeMap<_, _>>();

        for env_var in &self.env_vars {
            // Sources other than `local` cannot be honored over local stdio;
            // discovery already reported them as warnings.
            if !matches!(env_var.source(), None | Some("local")) {
                continue;
            }
            if is_non_inheritable_env_var(env_var.name()) || is_ca_env_var(env_var.name()) {
                continue;
            }
            if let Some(value) = host_env(env_var.name()) {
                insert_env(&mut environment, env_var.name(), value);
            }
        }

        for name in CUSTOM_CA_ENV_VARS {
            let Some(value) = host_env(name).filter(|value| nonblank(value)) else {
                continue;
            };
            insert_env(&mut environment, name, value);
        }
        for (name, value) in &self.env {
            insert_env(&mut environment, name, value.into());
        }
        for (key, value) in &mut environment {
            let Some(name) = key.to_str().filter(|name| is_ca_env_var(name)) else {
                continue;
            };
            if !value.is_empty() {
                // insert_env retains the winning key's spelling on Windows.
                let base = if self.env.contains_key(name) {
                    self.cwd.as_deref()
                } else {
                    None
                };
                *value = std::path::absolute(base.unwrap_or(Path::new("")).join(&*value))?
                    .into_os_string();
            }
        }
        environment.retain(|name, _| {
            name.to_str()
                .is_none_or(|name| !is_non_inheritable_env_var(name))
        });
        Ok(environment)
    }

    pub(super) fn startup_timeout(&self) -> Result<Duration> {
        match (self.startup_timeout_sec, self.startup_timeout_ms) {
            (Some(seconds), _) => Duration::try_from_secs_f64(seconds).context(
                "native startup_timeout_sec must be finite and nonnegative and fit in Duration",
            ),
            (None, Some(millis)) => Ok(Duration::from_millis(millis)),
            (None, None) => Ok(DEFAULT_START_TIMEOUT),
        }
    }

    pub(super) fn tool_timeout(&self) -> Result<Duration> {
        self.tool_timeout_sec
            .map(|seconds| {
                Duration::try_from_secs_f64(seconds).context(
                    "native tool_timeout_sec must be finite and nonnegative and fit in Duration",
                )
            })
            .transpose()
            .map(|timeout| timeout.unwrap_or(DEFAULT_TOOL_TIMEOUT))
    }

    pub(super) fn tool_policy(&self) -> ToolPolicy {
        ToolPolicy {
            enabled: self
                .enabled_tools
                .as_ref()
                .map(|tools| tools.iter().cloned().collect()),
            disabled: self
                .disabled_tools
                .as_ref()
                .map(|tools| tools.iter().cloned().collect())
                .unwrap_or_default(),
        }
    }

    pub(super) fn command(&self) -> Result<process_wrap::tokio::CommandWrap> {
        let environment = self.environment()?;
        let cwd = std::path::absolute(self.cwd.as_deref().unwrap_or(Path::new(".")))
            .context("resolve native working directory")?;
        let program = resolve_program(&self.command, &environment, &cwd)?;
        let mut command = tokio::process::Command::new(program);
        command
            .args(&self.args)
            .env_clear()
            .envs(&environment)
            .current_dir(&cwd)
            .stderr(Stdio::inherit());
        let mut command = process_wrap::tokio::CommandWrap::from(command);
        #[cfg(windows)]
        command
            .wrap(process_wrap::tokio::CreationFlags(
                windows::Win32::System::Threading::CREATE_NO_WINDOW,
            ))
            .wrap(process_wrap::tokio::JobObject)
            .wrap(process_wrap::tokio::KillOnDrop);
        #[cfg(unix)]
        // OwnedProcess drops the whole group while it still owns the leader.
        // A second Tokio kill-on-drop guard could signal an already reaped PID.
        command.wrap(process_wrap::tokio::ProcessGroup::leader());
        Ok(command)
    }

    pub fn summary(&self) -> Value {
        let mut out = json!({
            "surface":self.server.surface(),"status":"launch_configuration_found",
            "config_source":self.config_source,"selected_key":self.selected_key,
            "command":self.command,"args":self.args,"cwd":self.cwd,
            "env_keys":self.env.keys().collect::<Vec<_>>(),
            "env_vars":self.env_vars.iter().map(NativeEnvVar::name).collect::<Vec<_>>(),
            "enabled":self.enabled.unwrap_or(true),
            "startup_timeout":self.startup_timeout().ok(),
            "tool_timeout":self.tool_timeout().ok(),
            "enabled_tools":self.enabled_tools,
            "disabled_tools":self.disabled_tools,
            "warnings":self.warnings,
            "live_support":"not established by discovery"
        });
        if matches!(self.server, NativeServer::Browser) {
            if let Ok(env) = self.environment() {
                let has = |target: &str| env_value(&env, target).is_some();
                out["browser_access_env"] = json!({
                    "executor_id": has("BROWSER_USE_ACCESS_EXECUTOR_ID"),
                    "pipe_path": has("BROWSER_USE_ACCESS_PIPE_PATH"),
                    "verifying_identity": has("BROWSER_USE_ACCESS_VERIFYING_IDENTITY")
                });
            }
            let (client_path, plugins) = discover_browser_client();
            out["browser_client_url"] = json!(client_path.as_deref().map(path_to_file_url));
            out["browser_client"] = json!(client_path);
            if !plugins.is_empty() {
                out["browser_plugins"] = json!(plugins);
            }
        }
        out
    }
}

fn nonblank(value: &OsStr) -> bool {
    value.to_str().is_none_or(|s| !s.trim().is_empty())
}

fn codex_home_dir() -> Result<PathBuf> {
    let var = |key| std::env::var_os(key).filter(|v| nonblank(v));
    if let Some(home) = var("CODEX_HOME") {
        return Ok(std::path::absolute(home)?);
    }
    #[cfg(windows)]
    let home = var("USERPROFILE").or_else(|| var("HOME"));
    #[cfg(not(windows))]
    let home = var("HOME");
    let home = home.context("cannot locate Codex home; set CODEX_HOME or pass --native-config")?;
    Ok(std::path::absolute(PathBuf::from(home).join(".codex"))?)
}

pub(super) fn path_to_file_url(path: &Path) -> String {
    let raw = path.to_string_lossy();
    #[cfg(windows)]
    let raw = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!("//{}", unc.replace('\\', "/"))
    } else {
        raw.strip_prefix(r"\\?\").unwrap_or(&raw).replace('\\', "/")
    };
    let mut encoded = String::with_capacity(raw.len() + 16);
    for ch in raw.chars() {
        match ch {
            '\\'
            | ' '
            | '#'
            | '?'
            | '%'
            | '"'
            | '<'
            | '>'
            | '['
            | ']'
            | '^'
            | '`'
            | '{'
            | '|'
            | '}'
            | '\x00'..='\x1f'
            | '\x7f' => {
                use std::fmt::Write;
                write!(encoded, "%{:02X}", ch as u8).expect("writing to a String");
            }
            _ => encoded.push(ch),
        }
    }
    #[cfg(windows)]
    if encoded.starts_with("//") {
        return format!("file:{encoded}");
    }
    if encoded.starts_with('/') {
        format!("file://{encoded}")
    } else {
        format!("file:///{encoded}")
    }
}

/// Discover the installed Codex `browser` / `chrome` plugin `browser-client.mjs`
/// entry point under `<CODEX_HOME>/plugins/cache/openai-bundled/` so non-Codex
/// MCP hosts can bootstrap `setupBrowserRuntime()` without guessing paths.
fn discover_browser_client() -> (Option<PathBuf>, BTreeMap<String, String>) {
    let mut plugins = BTreeMap::new();
    let mut selected: Option<PathBuf> = None;
    let Ok(home) = codex_home_dir() else {
        return (None, plugins);
    };
    let base = home.join("plugins").join("cache").join("openai-bundled");
    for plugin in ["browser", "chrome"] {
        let dir = base.join(plugin);
        if let Some((version, candidate)) =
            newest_plugin_file(&dir, Path::new("scripts/browser-client.mjs"))
        {
            plugins.insert(plugin.to_string(), version);
            if selected.is_none() {
                selected = Some(candidate);
            }
        }
    }
    (selected, plugins)
}

pub(super) fn plugin_version_key(version: &str) -> (bool, Vec<u64>) {
    (
        version != "latest",
        version
            .split(|c: char| !c.is_ascii_digit())
            .filter_map(|part| part.parse().ok())
            .collect(),
    )
}

fn newest_plugin_file(dir: &Path, relative: &Path) -> Option<(String, PathBuf)> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let version = entry.file_name().into_string().ok()?;
            let path = entry.path().join(relative);
            let metadata = std::fs::metadata(&path).ok()?;
            if !metadata.is_file() {
                return None;
            }
            Some((
                (
                    plugin_version_key(&version),
                    metadata.modified().ok(),
                    version,
                ),
                path,
            ))
        })
        .max()
        .map(|((_, _, version), path)| (version, path))
}

fn env_key_matches(key: &OsStr, name: &str) -> bool {
    if cfg!(windows) {
        key.eq_ignore_ascii_case(name)
    } else {
        key == name
    }
}

fn env_value<'a>(env: &'a BTreeMap<OsString, OsString>, name: &str) -> Option<&'a OsString> {
    env.iter()
        .find(|(key, _)| env_key_matches(key, name))
        .map(|(_, value)| value)
}

fn insert_env(env: &mut BTreeMap<OsString, OsString>, name: &str, value: OsString) {
    #[cfg(windows)]
    env.retain(|key, _| !env_key_matches(key, name));
    env.insert(name.into(), value);
}

#[derive(Clone, Debug, Default)]
pub(super) struct ToolPolicy {
    pub(super) enabled: Option<BTreeSet<String>>,
    pub(super) disabled: BTreeSet<String>,
}

impl ToolPolicy {
    pub(super) fn allows(&self, name: &str) -> bool {
        self.enabled
            .as_ref()
            .is_none_or(|enabled| enabled.contains(name))
            && !self.disabled.contains(name)
    }

    pub(super) fn filter_catalog(&self, result: &mut Value) {
        if let Some(tools) = result.get_mut("tools").and_then(Value::as_array_mut) {
            tools.retain(|tool| {
                tool.get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| self.allows(name))
            });
        }
    }
}

fn is_non_inheritable_env_var(name: &str) -> bool {
    NON_INHERITABLE_ENV_VARS
        .iter()
        .any(|restricted| env_key_matches(OsStr::new(name), restricted))
}

fn is_ca_env_var(name: &str) -> bool {
    CUSTOM_CA_ENV_VARS
        .iter()
        .any(|ca| env_key_matches(OsStr::new(name), ca))
}

#[cfg(unix)]
pub(super) fn resolve_program(
    program: &str,
    _environment: &BTreeMap<OsString, OsString>,
    _cwd: &Path,
) -> Result<OsString> {
    Ok(OsString::from(program))
}

#[cfg(windows)]
pub(super) fn resolve_program(
    program: &str,
    environment: &BTreeMap<OsString, OsString>,
    cwd: &Path,
) -> Result<OsString> {
    let path = Path::new(program);
    if path.is_absolute() {
        return Ok(path.into());
    }
    let qualified = path.components().count() > 1;
    let directories = if qualified {
        vec![cwd.to_owned()]
    } else {
        env_value(environment, "PATH")
            .map(|value| std::env::split_paths(value).collect())
            .unwrap_or_default()
    };
    let extensions = env_value(environment, "PATHEXT")
        .map(|value| value.to_string_lossy())
        .unwrap_or(".COM;.EXE;.BAT;.CMD".into());
    for directory in directories {
        if directory.as_os_str().is_empty() {
            continue;
        }
        let candidate = cwd.join(directory).join(path);
        if path.extension().is_some() && candidate.is_file() {
            return Ok(candidate.into());
        }
        for extension in extensions
            .split(';')
            .filter(|ext| ext.starts_with('.') && !ext.contains(['/', '\\']))
        {
            let mut file = candidate.clone().into_os_string();
            file.push(extension);
            if Path::new(&file).is_file() {
                return Ok(file);
            }
        }
    }
    bail!("native command unavailable on configured PATH")
}
