use super::{client::*, drift, launch::*, relay::*, transport::*};
use anyhow::Result;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
#[cfg(windows)]
use std::{collections::BTreeMap, ffi::OsString};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use uuid::Uuid;

#[test]
fn native_launch_preserves_host_policy_environment_and_working_directory() {
    let directory = tempfile::tempdir().unwrap();
    let executable = std::env::current_exe().unwrap();
    let services = json!({
        "browser":"@oai/browser-desktop/service",
        "sky":"@installed/sky/service",
        "host":"@installed/host/service"
    });
    let configuration = json!({"mcpServers":{"cua_repl":{
        "command":executable,"args":["native-entry.mjs"],"cwd":directory.path(),
        "env":{
            "CUA_REPL_NODE_REPL_PATH":executable,
            "CUA_REPL_ENABLED_SURFACES":"browser,computer",
            "NODE_REPL_TRUSTED_SERVICES":services.to_string(),
            "NATIVE_SANDBOX_CONTEXT":"host-owned"
        },
        "env_vars":[
            "HOST_FORWARDED_ENV",
            {"name":"HOST_LOCAL_FORWARDED_ENV","source":"local"}
        ],
        "startup_timeout_ms":4500,
        "tool_timeout_sec":12.5,
        "enabled_tools":["js","turn_ended"],
        "disabled_tools":["js_reset"]
    }}});
    let path = directory.path().join("native.json");
    std::fs::write(&path, configuration.to_string()).unwrap();
    let launch = Launch::discover(NativeServer::Computer, Some(&path)).unwrap();
    assert_eq!(launch.command, executable.to_string_lossy());
    assert_eq!(launch.args, ["native-entry.mjs"]);
    assert_eq!(launch.cwd.as_deref(), Some(directory.path()));
    assert_eq!(launch.env["NATIVE_SANDBOX_CONTEXT"], "host-owned");
    assert_eq!(launch.env["CUA_REPL_ENABLED_SURFACES"], "browser,computer");
    let selected: Value = serde_json::from_str(&launch.env["NODE_REPL_TRUSTED_SERVICES"]).unwrap();
    assert_eq!(selected, services);
    assert_eq!(launch.env_vars.len(), 2);
    assert_eq!(
        launch.startup_timeout().unwrap(),
        Duration::from_millis(4500)
    );
    assert_eq!(launch.tool_timeout().unwrap(), Duration::from_millis(12500));
    let policy = launch.tool_policy();
    assert!(policy.allows("js"));
    assert!(policy.allows("turn_ended"));
    assert!(!policy.allows("js_reset"));
    assert!(!policy.allows("js_add_node_module_dir"));
}

#[test]
fn tool_timeout_defaults_to_codex_cli_values() {
    let directory = tempfile::tempdir().unwrap();
    let configuration = json!({"mcpServers":{"cua_repl":{
        "command":std::env::current_exe().unwrap(),
        "env":{"CUA_REPL_NODE_REPL_PATH":std::env::current_exe().unwrap()}
    }}});
    let path = directory.path().join("native.json");
    std::fs::write(&path, configuration.to_string()).unwrap();
    let launch = Launch::discover(NativeServer::Computer, Some(&path)).unwrap();
    assert_eq!(launch.startup_timeout().unwrap(), Duration::from_secs(30));
    assert_eq!(launch.tool_timeout().unwrap(), Duration::from_secs(300));
}

#[test]
fn native_launch_rejects_invalid_absolute_command_and_timeouts() {
    let directory = tempfile::tempdir().unwrap();
    let executable = std::env::current_exe().unwrap();
    for (name, row, expected) in [
        ("empty-command", json!({"command":" \t"}), "nonempty"),
        (
            "missing-command",
            json!({
                "command":directory.path().join("missing.exe"),
                "env":{"CUA_REPL_NODE_REPL_PATH":executable}
            }),
            "installed executable",
        ),
        (
            "negative-timeout",
            json!({
                "command":executable,
                "env":{"CUA_REPL_NODE_REPL_PATH":executable},
                "tool_timeout_sec":-1
            }),
            "finite and nonnegative",
        ),
        (
            "disabled",
            json!({
                "command":executable,
                "env":{"CUA_REPL_NODE_REPL_PATH":executable},
                "enabled":false
            }),
            "disabled",
        ),
    ] {
        let path = directory.path().join(format!("{name}.json"));
        std::fs::write(&path, json!({"mcpServers":{"cua_repl":row}}).to_string()).unwrap();
        let error = Launch::discover(NativeServer::Computer, Some(&path)).unwrap_err();
        assert!(error.to_string().contains(expected), "{name}: {error:#}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn unix_close_detects_loss_of_group_ownership() {
    use rustix::process::{waitpid, Pid, WaitOptions};
    let launch = Launch::from_toml(
        NativeServer::Browser,
        "[mcp_servers.node_repl]\ncommand='sh'\nargs=['-c', 'echo $$']",
        "config.toml".into(),
    )
    .unwrap()
    .unwrap();
    let (mut process, output, input) = OwnedProcess::spawn(&launch).unwrap();
    drop(input);
    let mut line = String::new();
    let mut reader = BufReader::new(output);
    tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    let pid = Pid::from_raw(line.trim().parse().unwrap()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while waitpid(Some(pid), WaitOptions::NOHANG).unwrap().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let error = tokio::time::timeout(Duration::from_secs(2), process.close())
        .await
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("process group ownership lost"));
    assert!(error.downcast_ref::<rustix::io::Errno>() == Some(&rustix::io::Errno::CHILD));
}

#[cfg(windows)]
#[test]
fn windows_program_resolution_uses_constructed_path() {
    let directory = tempfile::tempdir().unwrap();
    let executable = directory.path().join("native-probe.probe");
    std::fs::copy(std::env::current_exe().unwrap(), &executable).unwrap();
    let environment = BTreeMap::from([
        (
            OsString::from("Path"),
            directory.path().as_os_str().to_os_string(),
        ),
        ("PathExt".into(), ".PROBE".into()),
    ]);
    let resolved = resolve_program(
        "native-probe",
        &environment,
        &std::env::current_dir().unwrap(),
    );
    assert_eq!(
        std::fs::canonicalize(resolved.unwrap()).unwrap(),
        std::fs::canonicalize(executable).unwrap()
    );

    let empty = tempfile::tempdir().unwrap();
    let environment = BTreeMap::from([(
        OsString::from("PATH"),
        empty.path().as_os_str().to_os_string(),
    )]);
    assert!(resolve_program(
        "native-probe",
        &environment,
        &std::env::current_dir().unwrap()
    )
    .is_err());
}

#[cfg(windows)]
#[test]
fn windows_resolves_dotted_names_and_skips_empty_path_entries() {
    let cwd = tempfile::tempdir().unwrap();
    let bin = cwd.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let environment = BTreeMap::from([
        ("PATH".into(), ";bin;;".into()),
        ("PATHEXT".into(), ".exe".into()),
    ]);
    let resolve = |name| resolve_program(name, &environment, cwd.path()).map(PathBuf::from);
    std::fs::write(cwd.path().join("cwd-only.exe"), []).unwrap();
    assert!(resolve("cwd-only").is_err());
    std::fs::write(bin.join("runtime.v22.exe"), []).unwrap();
    assert_eq!(resolve("runtime.v22").unwrap(), bin.join("runtime.v22.exe"));
    std::fs::write(bin.join("runtime.v22"), []).unwrap();
    assert_eq!(resolve("runtime.v22").unwrap(), bin.join("runtime.v22"));
}

#[test]
fn parse_context_accepts_object_and_json_string_forms() {
    for value in [
        json!({"session_id":"session","turn_id":"turn","thread_id":"thread"}),
        json!(r#"{"session_id":"session","turn_id":"turn"}"#),
    ] {
        assert_eq!(parse_context(&value).unwrap()["session_id"], "session");
    }
    let error = parse_context(&json!({"session_id":"session","turn_id":""})).unwrap_err();
    assert!(error.to_string().contains("turn_id"), "{error:#}");
}

#[test]
fn native_launch_skips_unforwardable_env_vars_with_warning() {
    let directory = tempfile::tempdir().unwrap();
    let executable = std::env::current_exe().unwrap();
    let configuration = json!({"mcpServers":{"cua_repl":{
        "command":executable,
        "env":{"CUA_REPL_NODE_REPL_PATH":executable},
        "env_vars":[
            {"name":"REMOTE_ONLY","source":"remote"},
            {"name":"FUTURE","source":"broker"}
        ]
    }}});
    let path = directory.path().join("native.json");
    std::fs::write(&path, configuration.to_string()).unwrap();
    let launch = Launch::discover(NativeServer::Computer, Some(&path)).unwrap();
    assert_eq!(launch.warnings.len(), 2, "{:?}", launch.warnings);
    assert!(launch.warnings[0].contains("REMOTE_ONLY") && launch.warnings[0].contains("remote"));
    assert!(launch.warnings[1].contains("FUTURE") && launch.warnings[1].contains("broker"));
    let environment = launch
        .environment_from(|name| {
            matches!(name, "REMOTE_ONLY" | "FUTURE").then(|| std::ffi::OsString::from("value"))
        })
        .unwrap();
    assert!(!environment.contains_key(std::ffi::OsStr::new("REMOTE_ONLY")));
    assert!(!environment.contains_key(std::ffi::OsStr::new("FUTURE")));
}

#[test]
fn renamed_launch_row_key_is_selected_by_runtime_identity() {
    let directory = tempfile::tempdir().unwrap();
    let executable = std::env::current_exe().unwrap();
    let path = directory.path().join("native.json");
    let write = |configuration: &Value| {
        std::fs::write(&path, configuration.to_string()).unwrap();
    };

    write(&json!({"mcpServers":{
        "desktop-runtime":{
            "command":executable,
            "args":["--require-browser-access"],
            "env":{"CUA_REPL_ENABLED_SURFACES":"computer"}
        },
        "web-runtime":{
            "command":executable,
            "env":{"NODE_REPL_INSTRUCTIONS_USE_CASE_BROWSER":""}
        }
    }}));
    let computer = Launch::discover(NativeServer::Computer, Some(&path)).unwrap();
    assert_eq!(computer.selected_key.as_deref(), Some("desktop-runtime"));
    assert!(computer
        .warnings
        .iter()
        .any(|warning| warning.contains("by runtime identity")));
    assert_eq!(computer.summary()["selected_key"], "desktop-runtime");
    let browser = Launch::discover(NativeServer::Browser, Some(&path)).unwrap();
    assert_eq!(browser.selected_key.as_deref(), Some("web-runtime"));

    // Two rows with the same runtime identity never resolve to a guess.
    write(&json!({"mcpServers":{
        "first":{"command":executable,"env":{"CUA_REPL_ENABLED_SURFACES":"computer"}},
        "second":{"command":executable,"env":{"CUA_REPL_OMIT_CONFIRMATION_POLICY":"{}"}}
    }}));
    let error = Launch::discover(NativeServer::Computer, Some(&path)).unwrap_err();
    assert!(
        error.to_string().contains("first (computer use)")
            && error.to_string().contains("second (computer use)"),
        "{error:#}"
    );

    // An unrelated MCP server whose key only looks like a CUA row is ignored.
    write(&json!({"mcpServers":{
        "doris-cua":{"command":executable,"args":["-T","remote-host","remote-cua-launcher.py"]},
        "native-desktop":{"command":executable,"env":{"CUA_REPL_ENABLED_SURFACES":"computer"}}
    }}));
    let computer = Launch::discover(NativeServer::Computer, Some(&path)).unwrap();
    assert_eq!(computer.selected_key.as_deref(), Some("native-desktop"));

    write(&json!({"mcpServers":{"other":{"command":executable}}}));
    let error = Launch::discover(NativeServer::Computer, Some(&path)).unwrap_err();
    assert!(
        error.to_string().contains("mcpServers.cua_repl")
            && error.to_string().contains("other (unrecognized)"),
        "{error:#}"
    );
}

#[test]
fn toml_launch_row_falls_back_to_runtime_identity() {
    let executable = std::env::current_exe().unwrap();
    let text = format!(
        "[mcp_servers.unified_desktop]\ncommand='{executable}'\n\n[mcp_servers.unified_desktop.env]\nCUA_REPL_ENABLED_SURFACES='computer'\n",
        executable = executable.to_string_lossy()
    );
    let launch = Launch::from_toml(NativeServer::Computer, &text, "config.toml".into())
        .unwrap()
        .unwrap();
    assert_eq!(launch.selected_key.as_deref(), Some("unified_desktop"));
    assert!(
        Launch::from_toml(NativeServer::Browser, &text, "config.toml".into())
            .unwrap()
            .is_none()
    );
}

#[test]
fn packaged_roots_are_found_in_lists_and_json_values() {
    let old = r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1101.1.0_x64__2p2nqsd0c76g0";
    let text = format!(
        "C:\\Users\\user\\.codex;{old}\\app\\resources\\cua_node\\bin\\node_modules|{{\"sky\":\"{}/app/resources\"}}",
        old.replace('\\', "/")
    );
    let roots = drift::packaged_roots(&text);
    assert_eq!(roots.len(), 2, "{roots:?}");
    assert!(roots
        .iter()
        .all(|root| root.ends_with("OpenAI.Codex_26.1101.1.0_x64__2p2nqsd0c76g0")));
    assert!(
        drift::packaged_roots(r"C:\Program Files\WindowsApps\Other.Package_1.0_x64__abc")
            .is_empty()
    );
    // A sibling package that only starts with the family name is not the family.
    assert!(
        drift::packaged_roots(r"C:\Program Files\WindowsApps\OpenAI.CodexCli_1.0_x64__abc")
            .is_empty()
    );
    assert_eq!(
        drift::packaged_roots(
            r"C:\Program Files\WindowsApps\OpenAI.CodexPrimaryRuntime.v26-1207-868-0\app"
        ),
        BTreeSet::from([
            r"C:\Program Files\WindowsApps\OpenAI.CodexPrimaryRuntime.v26-1207-868-0".to_string()
        ])
    );
    // Text written directly in front of a packaged path stays outside the root.
    for text in [format!(r"--prefix {old}\bin"), format!("`{old}/app`")] {
        let roots = drift::packaged_roots(&text);
        assert_eq!(roots.len(), 1, "{roots:?}");
        assert!(
            roots
                .iter()
                .all(|root| root.starts_with(r"C:\Program Files\WindowsApps\OpenAI.Codex_")),
            "{roots:?}"
        );
    }
}

#[test]
fn browser_identity_reads_object_env_vars_and_ignores_key_names() {
    let rows = json!({
        "doris-cua": {"command": "cua", "env": {"BROWSER_USE_AVAILABLE_BACKENDS": "chrome"}},
        "renamed": {
            "command": "node",
            "env_vars": [{"name": "BROWSER_USE_ACCESS_PIPE_PATH", "source": "local"}]
        }
    });
    let rows = rows.as_object().unwrap();
    assert_eq!(drift::classify_row(&rows["doris-cua"]), None);
    assert_eq!(
        drift::classify_row(&rows["renamed"]),
        Some(NativeServer::Browser)
    );
    let (key, _) = drift::select_row(NativeServer::Browser, rows).unwrap();
    assert_eq!(key, "renamed");
}

#[test]
fn config_without_mcp_servers_reports_no_rows() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.toml");
    std::fs::write(&path, "model = \"gpt-5\"\n").unwrap();
    assert_eq!(describe_config_rows(&path), "none");
    std::fs::write(&path, "[mcp_servers.other]\ncommand = 'x'\n").unwrap();
    assert_eq!(describe_config_rows(&path), "other (unrecognized)");
    std::fs::write(&path, "not = [toml\n").unwrap();
    assert_eq!(describe_config_rows(&path), "unreadable");
}

#[test]
fn stale_packaged_roots_are_healed_in_memory() {
    let old = r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1101.1.0_x64__2p2nqsd0c76g0";
    let new = r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1215.1000.0_x64__2p2nqsd0c76g0";
    let row_value = json!({
        "command":format!(r"{old}\app\resources\cua_node\bin\node_repl.exe"),
        "env":{
            "NODE_REPL_NODE_PATH":format!(r"{old}\app\resources\cua_node\bin\node.exe"),
            "NODE_REPL_TRUSTED_CODE_PATHS":format!(r"C:\Users\user\.codex;{old}\app\resources\cua_node\bin\node_modules"),
            "NODE_REPL_TRUSTED_SERVICES":format!("{{\"sky\":\"{}/app/resources\"}}", old.replace('\\', "/")),
            "CUA_REPL_ENABLED_SURFACES":"computer"
        }
    });
    let mut row: LaunchRow = serde_json::from_value(row_value.clone()).unwrap();
    // The same package appears with both separators inside one row.
    assert_eq!(drift::stale_packaged_roots(&row).len(), 2);

    let mut warnings = Vec::new();
    drift::heal_packaged_paths(&mut row, &mut warnings, |_| Some(PathBuf::from(new)));
    // Every value keeps the separator style it already used.
    assert!(
        row.command
            .contains(r"OpenAI.Codex_26.1215.1000.0_x64__2p2nqsd0c76g0\app"),
        "{}",
        row.command
    );
    assert!(row.env["NODE_REPL_NODE_PATH"]
        .contains(r"OpenAI.Codex_26.1215.1000.0_x64__2p2nqsd0c76g0\app"));
    assert!(row.env["NODE_REPL_TRUSTED_CODE_PATHS"]
        .contains(r"OpenAI.Codex_26.1215.1000.0_x64__2p2nqsd0c76g0\app"));
    assert!(row.env["NODE_REPL_TRUSTED_SERVICES"]
        .contains("OpenAI.Codex_26.1215.1000.0_x64__2p2nqsd0c76g0/app"));
    assert!(!row.command.contains("26.1101.1.0"));
    assert_eq!(row.env["CUA_REPL_ENABLED_SURFACES"], "computer");
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("healed"), "{}", warnings[0]);

    // Without an installed replacement the row stays untouched and says why.
    let mut untouched: LaunchRow = serde_json::from_value(row_value).unwrap();
    let mut warnings = Vec::new();
    drift::heal_packaged_paths(&mut untouched, &mut warnings, |_| None);
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("no longer exists"), "{}", warnings[0]);
    assert!(untouched.command.contains("26.1101.1.0"));

    // A row without packaged roots is left alone.
    let mut plain: LaunchRow =
        serde_json::from_value(json!({"command": std::env::current_exe().unwrap()})).unwrap();
    let mut warnings = Vec::new();
    drift::heal_packaged_paths(&mut plain, &mut warnings, |_| None);
    assert!(warnings.is_empty());
}

#[test]
fn missing_node_repl_path_is_a_warning_not_a_failure() {
    let directory = tempfile::tempdir().unwrap();
    let executable = std::env::current_exe().unwrap();
    let configuration = json!({"mcpServers":{"cua_repl":{
        "command":executable,
        "env":{"CUA_REPL_NODE_REPL_PATH":"relative.exe"}
    }}});
    let path = directory.path().join("native.json");
    std::fs::write(&path, configuration.to_string()).unwrap();
    let launch = Launch::discover(NativeServer::Computer, Some(&path)).unwrap();
    let warning = launch
        .warnings
        .iter()
        .find(|warning| warning.contains("CUA_REPL_NODE_REPL_PATH"))
        .expect("warning names the key");
    // Runtime env values stay out of diagnostics.
    assert!(!warning.contains("relative.exe"), "{warning}");
}

#[test]
fn codex_fixture_rows_classify_and_select_by_identity() {
    // Every version directory in the corpus is checked, so a newly captured
    // row that changed shape fails here instead of on a user machine.
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codex");
    let mut versions = std::fs::read_dir(&corpus)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect::<Vec<_>>();
    versions.sort();
    assert!(
        !versions.is_empty(),
        "no fixture versions in {}",
        corpus.display()
    );
    for version in versions {
        let label = version.file_name().unwrap().to_string_lossy().into_owned();
        let computer: Value = serde_json::from_str(
            &std::fs::read_to_string(version.join("unified-computer-use.mcp.json"))
                .unwrap_or_else(|error| panic!("{label}: {error}")),
        )
        .unwrap();
        let rows = computer["mcpServers"].as_object().unwrap();
        let row = &rows["cua_repl"];
        assert_eq!(
            drift::classify_row(row),
            Some(NativeServer::Computer),
            "{label}"
        );
        // Unknown upstream fields must not break row deserialization.
        let parsed: LaunchRow = serde_json::from_value(row.clone()).unwrap();
        assert_eq!(parsed.args, ["--require-browser-access"], "{label}");
        assert_eq!(
            parsed.enabled_tools.as_deref(),
            Some(
                [
                    "js".to_string(),
                    "js_reset".to_string(),
                    "turn_ended".to_string()
                ]
                .as_slice()
            ),
            "{label}"
        );

        let mut renamed = rows.clone();
        let moved = renamed.remove("cua_repl").unwrap();
        renamed.insert("unified-desktop".into(), moved);
        let (key, _) = drift::select_row(NativeServer::Computer, &renamed).unwrap();
        assert_eq!(key, "unified-desktop", "{label}");
        assert!(
            drift::select_row(NativeServer::Browser, &renamed).is_none(),
            "{label}"
        );

        let browser: toml::Value = toml::from_str(
            &std::fs::read_to_string(version.join("config.node_repl.toml"))
                .unwrap_or_else(|error| panic!("{label}: {error}")),
        )
        .unwrap();
        let table = browser["mcp_servers"].as_table().unwrap();
        let rows = json_rows(table.iter());
        assert_eq!(
            drift::classify_row(&rows["node_repl"]),
            Some(NativeServer::Browser),
            "{label}"
        );
        assert!(
            drift::select_row(NativeServer::Computer, &rows).is_none(),
            "{label}"
        );
        // Discovery deserializes the TOML row itself; keep the real sample valid.
        let parsed: LaunchRow = table["node_repl"].clone().try_into().unwrap();
        assert!(!parsed.command.is_empty(), "{label}");
    }
}

#[test]
fn tool_policy_filters_catalog_after_allowlist_then_denylist() {
    let policy = ToolPolicy {
        enabled: Some(BTreeSet::from(["js".to_string(), "js_reset".to_string()])),
        disabled: BTreeSet::from(["js_reset".to_string()]),
    };
    let mut catalog = json!({"tools":[
        {"name":"js"},
        {"name":"js_reset"},
        {"name":"turn_ended"}
    ],"nextCursor":"next"});
    policy.filter_catalog(&mut catalog);
    assert_eq!(
        catalog,
        json!({"tools":[{"name":"js"}],"nextCursor":"next"})
    );
}

async fn send<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    transport: &mut JsonTransport<R, W>,
    row: Value,
) {
    tokio::time::timeout(Duration::from_secs(2), transport.send(row))
        .await
        .unwrap()
        .unwrap();
}

async fn receive<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    transport: &mut JsonTransport<R, W>,
) -> Value {
    tokio::time::timeout(Duration::from_secs(2), transport.receive())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}

fn assert_cleanup_metadata(actual: &Value, execution: &Value) {
    let mut expected = execution.clone();
    expected.as_object_mut().unwrap().remove("progressToken");
    expected["callId"] = actual["callId"].clone();
    Uuid::parse_str(actual["callId"].as_str().unwrap()).unwrap();
    assert_ne!(actual["callId"], execution["callId"]);
    assert_eq!(*actual, expected);
}

#[tokio::test]
async fn relay_preserves_unknown_fields_in_known_mcp_messages() {
    let (host_io, mut client_io) = tokio::io::duplex(32768);
    let (bridge_io, fixture_io) = tokio::io::duplex(32768);
    let (hr, hw) = tokio::io::split(host_io);
    let (nr, nw) = tokio::io::split(bridge_io);
    let task = tokio::spawn(async move {
        relay(
            &mut JsonTransport::new(hr, hw),
            &mut JsonTransport::new(nr, nw),
            std::future::pending(),
            &ToolPolicy::default(),
        )
        .await
    });
    let (fr, mut fw) = tokio::io::split(fixture_io);
    let mut fixture = BufReader::new(fr);
    let initialize = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-03-26","capabilities":{"nativeCapability":{"required":true}},
        "clientInfo":{"name":"synthetic","version":"1"},"nativeHandshake":{"keep":true}
    }});
    client_io
        .write_all(format!("{initialize}\n").as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    timeout_read_line(&mut fixture, &mut line).await;
    assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), initialize);
    let initialized = json!({"jsonrpc":"2.0","id":1,"result":{
        "protocolVersion":"2025-03-26","capabilities":{"tools":{},"nativeCapability":{"required":true}},
        "serverInfo":{"name":"synthetic-native","version":"1"},
        "instructions":"Native startup instructions"
    }});
    fw.write_all(format!("{initialized}\n").as_bytes())
        .await
        .unwrap();
    let mut client = BufReader::new(client_io);
    line.clear();
    timeout_read_line(&mut client, &mut line).await;
    assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), initialized);

    let list = json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}});
    client
        .get_mut()
        .write_all(format!("{list}\n").as_bytes())
        .await
        .unwrap();
    line.clear();
    timeout_read_line(&mut fixture, &mut line).await;
    assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), list);
    let catalog = json!({"jsonrpc":"2.0","id":2,"result":{"tools":[{
        "name":"js","description":"Native JS instructions","inputSchema":{"type":"object"},
        "nativeTool":{"keep":true},"annotations":{"nativeHint":"required"}
    }]}});
    fw.write_all(format!("{catalog}\n").as_bytes())
        .await
        .unwrap();
    line.clear();
    timeout_read_line(&mut client, &mut line).await;
    assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), catalog);

    let request = json!({"jsonrpc":"2.0","id":"external","method":"tools/call",
        "nativeEnvelope":{"required":true},
        "params":{"name":"js","arguments":{"code":"synthetic"},
            "nativeTimeoutMs":5000}});
    client
        .get_mut()
        .write_all(format!("{request}\n").as_bytes())
        .await
        .unwrap();
    line.clear();
    timeout_read_line(&mut fixture, &mut line).await;
    let forwarded: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(forwarded["params"]["nativeTimeoutMs"], 5000);
    assert_eq!(forwarded["nativeEnvelope"], request["nativeEnvelope"]);
    let result = json!({"jsonrpc":"2.0","id":"external","result":{
        "content":[{"type":"text","text":"Native per-session instructions and result"}],
        "_meta":{"nativeExtension":true}
    }});
    fw.write_all(format!("{result}\n").as_bytes())
        .await
        .unwrap();
    line.clear();
    timeout_read_line(&mut client, &mut line).await;
    assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), result);
    task.abort();
    let _ = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap();
}

#[tokio::test]
async fn relay_accepts_a_leading_bom_on_the_first_host_frame() {
    let (host_io, mut client_io) = tokio::io::duplex(32768);
    let (bridge_io, fixture_io) = tokio::io::duplex(32768);
    let (hr, hw) = tokio::io::split(host_io);
    let (nr, nw) = tokio::io::split(bridge_io);
    let task = tokio::spawn(async move {
        relay(
            &mut JsonTransport::new(hr, hw),
            &mut JsonTransport::new(nr, nw),
            std::future::pending(),
            &ToolPolicy::default(),
        )
        .await
    });
    let (fr, mut fw) = tokio::io::split(fixture_io);
    let mut fixture = BufReader::new(fr);
    let ping = json!({"jsonrpc":"2.0","id":1,"method":"ping"});
    client_io
        .write_all(format!("\u{feff}{ping}\n").as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    timeout_read_line(&mut fixture, &mut line).await;
    assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), ping);
    let pong = json!({"jsonrpc":"2.0","id":1,"result":{}});
    fw.write_all(format!("{pong}\n").as_bytes()).await.unwrap();
    let mut client = BufReader::new(client_io);
    line.clear();
    timeout_read_line(&mut client, &mut line).await;
    assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), pong);
    task.abort();
    let _ = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap();
}

#[tokio::test]
async fn reader_strips_a_leading_bom_from_the_first_frame_only() {
    let input = b"\xef\xbb\xbf\n\xef\xbb\xbf{\"id\":1}\n\xef\xbb\xbf{\"id\":2}\n";
    let mut transport = JsonTransport::for_side(&input[..], tokio::io::sink(), "client");
    // A BOM-only first line is blank, and the first frame may carry a BOM.
    assert_eq!(transport.receive().await.unwrap(), Some(json!({"id":1})));
    assert!(transport.receive().await.is_err());
}

#[tokio::test]
async fn reader_accepts_a_frame_at_the_limit_and_rejects_one_over_it() {
    const LIMIT: usize = 64 * 1024 * 1024;
    // A blank line of exactly 64 MiB including its newline is within the limit.
    let mut at_limit = vec![b' '; LIMIT - 1];
    at_limit.push(b'\n');
    let mut transport = JsonTransport::for_side(&at_limit[..], tokio::io::sink(), "native");
    assert_eq!(transport.receive().await.unwrap(), None);
    drop(transport);

    let over_limit = vec![b' '; LIMIT + 1];
    let mut transport = JsonTransport::for_side(&over_limit[..], tokio::io::sink(), "native");
    let error = transport.receive().await.unwrap_err();
    assert!(error.to_string().contains("64 MiB"), "{error:#}");
}

#[tokio::test]
async fn host_garbage_frame_still_cancels_and_ends_open_turns() {
    let (host_io, mut client_io) = tokio::io::duplex(32768);
    let (bridge_io, fixture_io) = tokio::io::duplex(32768);
    let (hr, hw) = tokio::io::split(host_io);
    let (nr, nw) = tokio::io::split(bridge_io);
    let task = tokio::spawn(async move {
        relay(
            &mut JsonTransport::new(hr, hw),
            &mut JsonTransport::new(nr, nw),
            std::future::pending(),
            &ToolPolicy::default(),
        )
        .await
    });
    let (fr, mut fw) = tokio::io::split(fixture_io);
    let mut fixture = BufReader::new(fr);
    // An open js execution, dispatched to the worker.
    client_io
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"js\",\"arguments\":{\"code\":\"x\"}}}\n")
        .await
        .unwrap();
    let mut line = String::new();
    timeout_read_line(&mut fixture, &mut line).await;
    assert_eq!(
        serde_json::from_str::<Value>(&line).unwrap()["method"],
        "tools/call"
    );

    // The host then writes a frame that is not JSON.
    client_io.write_all(b"not json\n").await.unwrap();
    line.clear();
    timeout_read_line(&mut fixture, &mut line).await;
    let cancel: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(cancel["method"], "notifications/cancelled");
    assert_eq!(cancel["params"]["requestId"], 1);
    line.clear();
    timeout_read_line(&mut fixture, &mut line).await;
    let hook: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(hook["method"], "tools/call");
    assert_eq!(hook["params"]["name"], "turn_ended");
    assert_eq!(hook["params"]["arguments"]["hook_event_name"], "Interrupt");
    fw.write_all(
        format!(
            "{}\n",
            json!({"jsonrpc":"2.0","id":hook["id"],"result":{"isError":false}})
        )
        .as_bytes(),
    )
    .await
    .unwrap();

    let result = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert!(result.is_err(), "a malformed host frame is an error");
}

#[tokio::test]
async fn relay_rejects_bad_call_metadata_without_closing_the_session() {
    let (host_io, client_io) = tokio::io::duplex(32768);
    let (native_io, fixture_io) = tokio::io::duplex(32768);
    let (hr, hw) = tokio::io::split(host_io);
    let (nr, nw) = tokio::io::split(native_io);
    let task = tokio::spawn(async move {
        relay(
            &mut JsonTransport::new(hr, hw),
            &mut JsonTransport::new(nr, nw),
            std::future::pending(),
            &ToolPolicy::default(),
        )
        .await
    });
    let (cr, cw) = tokio::io::split(client_io);
    let (fr, fw) = tokio::io::split(fixture_io);
    let mut client = JsonTransport::new(cr, cw);
    let mut fixture = JsonTransport::new(fr, fw);
    for meta in [
        json!([]),
        json!({"callId":null}),
        json!({"sessionId":0}),
        json!({"threadId":" "}),
        json!({"x-codex-turn-metadata":{"session_id":"s","turn_id":"t","thread_id":false}}),
        json!({"x-codex-turn-metadata":{"session_id":"s"}}),
    ] {
        send(
            &mut client,
            json!({"jsonrpc":"2.0","id":7,"method":"tools/call",
            "params":{"name":"js","arguments":{},"_meta":meta}}),
        )
        .await;
        let error = receive(&mut client).await;
        assert_eq!(error["id"], 7);
        assert_eq!(error["error"]["code"], -32602);
    }
    let ping = json!({"jsonrpc":"2.0","id":8,"method":"ping","params":{}});
    send(&mut client, ping.clone()).await;
    assert_eq!(receive(&mut fixture).await, ping);
    drop(client);
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn relay_filters_catalog_and_rejects_disabled_tool_calls() {
    let (host_io, client_io) = tokio::io::duplex(32768);
    let (native_io, fixture_io) = tokio::io::duplex(32768);
    let (hr, hw) = tokio::io::split(host_io);
    let (nr, nw) = tokio::io::split(native_io);
    let policy = ToolPolicy {
        enabled: Some(BTreeSet::from([
            "js".to_string(),
            "js_add_node_module_dir".to_string(),
            "js_reset".to_string(),
            "turn_ended".to_string(),
        ])),
        disabled: BTreeSet::from(["js_reset".to_string(), "turn_ended".to_string()]),
    };
    let task = tokio::spawn(async move {
        relay(
            &mut JsonTransport::new(hr, hw),
            &mut JsonTransport::new(nr, nw),
            std::future::pending(),
            &policy,
        )
        .await
    });
    let (cr, cw) = tokio::io::split(client_io);
    let (fr, fw) = tokio::io::split(fixture_io);
    let mut client = JsonTransport::new(cr, cw);
    let mut fixture = JsonTransport::new(fr, fw);

    let list = json!({"jsonrpc":"2.0","id":4,"method":"tools/list","params":{}});
    send(&mut client, list.clone()).await;
    assert_eq!(receive(&mut fixture).await, list);
    send(
        &mut fixture,
        json!({"jsonrpc":"2.0","id":4,"result":{"tools":[
            {"name":"js","inputSchema":{"type":"object"}},
            {"name":"js_reset","inputSchema":{"type":"object"}},
            {"name":"turn_ended","inputSchema":{"type":"object"}}
        ]}}),
    )
    .await;
    assert_eq!(
        receive(&mut client).await,
        json!({"jsonrpc":"2.0","id":4,"result":{"tools":[
            {"name":"js","inputSchema":{"type":"object"}}
        ]}})
    );

    send(
        &mut client,
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call",
            "params":{"name":"js_reset","arguments":{}}}),
    )
    .await;
    let error = receive(&mut client).await;
    assert_eq!(error["id"], 5);
    assert_eq!(error["error"]["code"], -32602);
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains("disabled"));

    send(
        &mut client,
        json!({"jsonrpc":"2.0","method":"tools/call","params":{"name":"js_reset"}}),
    )
    .await;
    send(
        &mut client,
        json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":false}}),
    )
    .await;
    let malformed = receive(&mut client).await;
    assert_eq!(malformed["id"], 6);
    assert_eq!(malformed["error"]["code"], -32602);

    send(
        &mut client,
        json!({"jsonrpc":"2.0","id":"call-2","method":"tools/call",
        "params":{"name":"js_add_node_module_dir","arguments":{"path":"/tmp"},
            "_meta":{"x-codex-turn-metadata":{
                "session_id":"session","thread_id":"thread","turn_id":"turn"
            }}}}),
    )
    .await;
    let forwarded = receive(&mut fixture).await;
    assert_eq!(forwarded["params"]["name"], "js_add_node_module_dir");
    Uuid::parse_str(forwarded["params"]["_meta"]["callId"].as_str().unwrap()).unwrap();
    assert_eq!(forwarded["params"]["_meta"]["sessionId"], "session");
    assert_eq!(forwarded["params"]["_meta"]["threadId"], "thread");
    send(
        &mut fixture,
        json!({"jsonrpc":"2.0","id":"call-2","result":{"content":[]}}),
    )
    .await;
    assert_eq!(receive(&mut client).await["id"], "call-2");

    drop(client);
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn relay_skips_disabled_turn_ended_cleanup() {
    let (host_io, client_io) = tokio::io::duplex(32768);
    let (native_io, fixture_io) = tokio::io::duplex(32768);
    let (hr, hw) = tokio::io::split(host_io);
    let (nr, nw) = tokio::io::split(native_io);
    let policy = ToolPolicy {
        enabled: Some(BTreeSet::from(["js".to_string(), "turn_ended".to_string()])),
        disabled: BTreeSet::from(["turn_ended".to_string()]),
    };
    let task = tokio::spawn(async move {
        relay(
            &mut JsonTransport::new(hr, hw),
            &mut JsonTransport::new(nr, nw),
            std::future::pending(),
            &policy,
        )
        .await
    });
    let (cr, cw) = tokio::io::split(client_io);
    let (fr, fw) = tokio::io::split(fixture_io);
    let mut client = JsonTransport::new(cr, cw);
    let mut fixture = JsonTransport::new(fr, fw);
    send(
        &mut client,
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":"js","arguments":{"code":"synthetic"},
            "_meta":{"x-codex-turn-metadata":{
                "session_id":"session","turn_id":"turn"
            }}}}),
    )
    .await;
    assert_eq!(receive(&mut fixture).await["params"]["name"], "js");
    send(
        &mut fixture,
        json!({"jsonrpc":"2.0","id":1,"result":{"content":[]}}),
    )
    .await;
    assert_eq!(receive(&mut client).await["id"], 1);

    drop(client);
    let row = tokio::time::timeout(Duration::from_secs(2), fixture.receive())
        .await
        .unwrap()
        .unwrap();
    assert!(
        row.is_none(),
        "disabled turn_ended cleanup was forwarded to native"
    );
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn relay_keeps_a_partial_input_line_while_forwarding_native_events() {
    let (host_io, mut client_io) = tokio::io::duplex(32768);
    let (native_io, fixture_io) = tokio::io::duplex(32768);
    let (hr, hw) = tokio::io::split(host_io);
    let (nr, nw) = tokio::io::split(native_io);
    let task = tokio::spawn(async move {
        relay(
            &mut JsonTransport::new(hr, hw),
            &mut JsonTransport::new(nr, nw),
            std::future::pending(),
            &ToolPolicy::default(),
        )
        .await
    });
    let (fr, fw) = tokio::io::split(fixture_io);
    let mut fixture = JsonTransport::new(fr, fw);
    client_io.write_all(b"{\"jsonrpc\":\"2.0\",").await.unwrap();
    let event =
        json!({"jsonrpc":"2.0","method":"notifications/native-event","params":{"keep":true}});
    send(&mut fixture, event.clone()).await;
    let mut client = BufReader::new(client_io);
    let mut line = String::new();
    timeout_read_line(&mut client, &mut line).await;
    assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), event);
    client
        .get_mut()
        .write_all(b"\"id\":3,\"method\":\"ping\"}\n")
        .await
        .unwrap();
    assert_eq!(
        receive(&mut fixture).await,
        json!({"jsonrpc":"2.0","id":3,"method":"ping"})
    );
    drop(client);
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn relay_reports_interruption_of_a_partial_client_write_as_an_error() {
    let (host_io, _client_io) = tokio::io::duplex(8);
    let (native_io, fixture_io) = tokio::io::duplex(32768);
    let (hr, hw) = tokio::io::split(host_io);
    let (nr, nw) = tokio::io::split(native_io);
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        relay(
            &mut JsonTransport::new(hr, hw),
            &mut JsonTransport::new(nr, nw),
            async {
                let _ = stop_rx.await;
            },
            &ToolPolicy::default(),
        )
        .await
    });
    let (fr, fw) = tokio::io::split(fixture_io);
    let mut fixture = JsonTransport::new(fr, fw);
    send(
        &mut fixture,
        json!({"jsonrpc":"2.0","id":1,"result":{"native": "x".repeat(4096)}}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    stop_tx.send(()).unwrap();
    let error = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("client stream may be truncated"));
}

async fn timeout_read_line<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    line: &mut String,
) {
    tokio::time::timeout(Duration::from_secs(2), reader.read_line(line))
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn relay_keeps_approval_progress_extensions_and_execution_context() {
    for action in ["accept", "decline", "cancel"] {
        let (host_io, client_io) = tokio::io::duplex(32768);
        let (bridge_io, fixture_io) = tokio::io::duplex(32768);
        let (hr, hw) = tokio::io::split(host_io);
        let (nr, nw) = tokio::io::split(bridge_io);
        let task = tokio::spawn(async move {
            relay(
                &mut JsonTransport::new(hr, hw),
                &mut JsonTransport::new(nr, nw),
                std::future::pending(),
                &ToolPolicy::default(),
            )
            .await
        });
        let (cr, cw) = tokio::io::split(client_io);
        let (fr, fw) = tokio::io::split(fixture_io);
        let mut client = JsonTransport::new(cr, cw);
        let mut fixture = JsonTransport::new(fr, fw);
        let meta = json!({"sessionId":"external-session","threadId":"external-thread",
            "windowId":"external-window","callId":"external-call","progressToken":"host-progress",
            "x-codex-turn-metadata":{"session_id":"actual-session","turn_id":"actual-turn"},
            "native_extension":{"opaque":true}});
        let call = json!({"jsonrpc":"2.0","id":"host-request","method":"tools/call",
            "params":{"name":"js","arguments":{"code":"synthetic"},"_meta":meta}});
        send(&mut client, call.clone()).await;
        assert_eq!(receive(&mut fixture).await, call);
        let progress = json!({"jsonrpc":"2.0","method":"notifications/progress",
            "params":{"progressToken":"host-progress","progress":1.0,"total":2.0,
            "_meta":{"native_event":"preserved"}}});
        send(&mut fixture, progress.clone()).await;
        assert_eq!(receive(&mut client).await, progress);
        let approval = json!({"jsonrpc":"2.0","id":"native-request","method":"elicitation/create",
            "params":{"mode":"form","message":"Synthetic approval",
            "requestedSchema":{"type":"object","properties":{}},
            "_meta":{"persist":["session","always"],"connector_id":"computer-use"}}});
        send(&mut fixture, approval.clone()).await;
        assert_eq!(receive(&mut client).await, approval);
        let decision = json!({"jsonrpc":"2.0","id":"native-request",
            "result":{"action":action,"content":{},"_meta":{"persist":"session"}}});
        send(&mut client, decision.clone()).await;
        assert_eq!(receive(&mut fixture).await, decision);
        let event = json!({"jsonrpc":"2.0","method":"notifications/native-event",
            "params":{"payload":[1,2],"_meta":{"sequence":12}}});
        send(&mut fixture, event.clone()).await;
        assert_eq!(receive(&mut client).await, event);
        send(&mut client, event.clone()).await;
        assert_eq!(receive(&mut fixture).await, event);
        let result = json!({"jsonrpc":"2.0","id":"host-request","result":{
            "content":[{"type":"image","mimeType":"image/png","data":"aGVsbG8=",
            "_meta":{"screenshotId":"native-region"}}],"_meta":{"result":"native"}}});
        send(&mut fixture, result.clone()).await;
        assert_eq!(receive(&mut client).await, result);
        let catalog = json!({"jsonrpc":"2.0","id":4,"method":"tools/list","params":{}});
        send(&mut client, catalog.clone()).await;
        assert_eq!(receive(&mut fixture).await, catalog);
        drop(client);
        let pending_catalog = receive(&mut fixture).await;
        assert_eq!(pending_catalog["method"], "notifications/cancelled");
        assert_eq!(pending_catalog["params"]["requestId"], 4);
        let cleanup = receive(&mut fixture).await;
        assert_eq!(cleanup["params"]["name"], "turn_ended");
        assert_eq!(
            cleanup["params"]["arguments"],
            json!({"hook_event_name":"Stop","session_id":"actual-session","turn_id":"actual-turn"})
        );
        assert_cleanup_metadata(&cleanup["params"]["_meta"], &meta);
        send(
            &mut fixture,
            json!({"jsonrpc":"2.0","id":cleanup["id"],"result":{"content":[]}}),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn relay_eof_after_host_cancel_interrupts_an_unanswered_call_without_recancelling() {
    let (host_io, client_io) = tokio::io::duplex(32768);
    let (native_io, fixture_io) = tokio::io::duplex(32768);
    let (hr, hw) = tokio::io::split(host_io);
    let (nr, nw) = tokio::io::split(native_io);
    let task = tokio::spawn(async move {
        relay(
            &mut JsonTransport::new(hr, hw),
            &mut JsonTransport::new(nr, nw),
            std::future::pending(),
            &ToolPolicy::default(),
        )
        .await
    });
    let (cr, cw) = tokio::io::split(client_io);
    let (fr, fw) = tokio::io::split(fixture_io);
    let mut client = JsonTransport::new(cr, cw);
    let mut fixture = JsonTransport::new(fr, fw);
    send(
        &mut client,
        json!({"jsonrpc":"2.0","id":42,"method":"tools/call",
        "params":{"name":"js","arguments":{}}}),
    )
    .await;
    let call = receive(&mut fixture).await;
    let cancel = json!({"jsonrpc":"2.0","method":"notifications/cancelled",
        "params":{"requestId":42,"reason":"host stopped","_meta":{"native":"context"}}});
    send(&mut client, cancel.clone()).await;
    assert_eq!(receive(&mut fixture).await, cancel);
    drop(client);
    let cleanup = receive(&mut fixture).await;
    assert_eq!(cleanup["params"]["name"], "turn_ended");
    // docs/native-computer-use.md requires Interrupt until the tool call has a response.
    assert_eq!(
        cleanup["params"]["arguments"]["hook_event_name"],
        "Interrupt"
    );
    assert_cleanup_metadata(&cleanup["params"]["_meta"], &call["params"]["_meta"]);
    send(
        &mut fixture,
        json!({"jsonrpc":"2.0","id":cleanup["id"],"result":{"content":[]}}),
    )
    .await;
    let error = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(error
        .to_string()
        .contains("native action interrupted; outcome unknown and not replayed"));
}

#[tokio::test]
async fn relay_treats_eof_with_pending_tool_as_interrupt() {
    let (host_io, client_io) = tokio::io::duplex(32768);
    let (native_io, fixture_io) = tokio::io::duplex(32768);
    let (hr, hw) = tokio::io::split(host_io);
    let (nr, nw) = tokio::io::split(native_io);
    let task = tokio::spawn(async move {
        relay(
            &mut JsonTransport::new(hr, hw),
            &mut JsonTransport::new(nr, nw),
            std::future::pending(),
            &ToolPolicy::default(),
        )
        .await
    });
    let (cr, cw) = tokio::io::split(client_io);
    let (fr, fw) = tokio::io::split(fixture_io);
    let mut client = JsonTransport::new(cr, cw);
    let mut fixture = JsonTransport::new(fr, fw);
    send(
        &mut client,
        json!({"jsonrpc":"2.0","id":42,"method":"tools/call","params":{"name":"js"}}),
    )
    .await;
    assert_eq!(receive(&mut fixture).await["id"], 42);
    drop(client);
    let cancel = receive(&mut fixture).await;
    assert_eq!(cancel["params"]["requestId"], 42);
    let cleanup = receive(&mut fixture).await;
    assert_eq!(
        cleanup["params"]["arguments"]["hook_event_name"],
        "Interrupt"
    );
    send(
        &mut fixture,
        json!({"jsonrpc":"2.0","id":"ping","method":"ping"}),
    )
    .await;
    assert_eq!(receive(&mut fixture).await["result"], json!({}));
    send(
        &mut fixture,
        json!({"jsonrpc":"2.0","id":cleanup["id"],"result":{"content":[]}}),
    )
    .await;
    let error = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(error
        .to_string()
        .contains("outcome unknown and not replayed"));
}

#[tokio::test]
async fn relay_interrupts_a_backpressured_write_and_retires_the_stream() {
    let (host_io, client_io) = tokio::io::duplex(32768);
    let (native_io, _fixture_io) = tokio::io::duplex(8);
    let (hr, hw) = tokio::io::split(host_io);
    let (nr, nw) = tokio::io::split(native_io);
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        relay(
            &mut JsonTransport::new(hr, hw),
            &mut JsonTransport::new(nr, nw),
            async {
                let _ = stop_rx.await;
            },
            &ToolPolicy::default(),
        )
        .await
    });
    let (cr, cw) = tokio::io::split(client_io);
    let mut client = JsonTransport::new(cr, cw);
    send(
        &mut client,
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":"js","arguments":{"code":"x".repeat(16000)}}}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    stop_tx.send(()).unwrap();
    let error = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("unknown and not replayed"));
}

#[tokio::test]
async fn relay_forwards_opposite_direction_while_one_write_is_backpressured() {
    let (host_io, client_io) = tokio::io::duplex(16384);
    let (native_io, fixture_io) = tokio::io::duplex(32768);
    let (hr, hw) = tokio::io::split(host_io);
    let (nr, nw) = tokio::io::split(native_io);
    let task = tokio::spawn(async move {
        relay(
            &mut JsonTransport::new(hr, hw),
            &mut JsonTransport::new(nr, nw),
            std::future::pending(),
            &ToolPolicy::default(),
        )
        .await
    });
    let (cr, cw) = tokio::io::split(client_io);
    let (fr, fw) = tokio::io::split(fixture_io);
    let mut client = JsonTransport::new(cr, cw);
    let mut fixture = JsonTransport::new(fr, fw);

    let approval_request = json!({"id":"approval","method":"elicitation/create"});
    send(&mut fixture, approval_request.clone()).await;
    assert_eq!(receive(&mut client).await, approval_request);
    let large_event = json!({"jsonrpc":"2.0", "id":99,"result":{"content":[{"type":"image", "mimeType":"image/png","data":"A".repeat(MAX_RELAY_OUTBOUND_BYTES)}]}});
    send(&mut fixture, large_event.clone()).await;
    // The first bytes have reached the host, but the full image exceeds the queue budget.
    assert!(
        !tokio::time::timeout(Duration::from_secs(2), client.reader.reader.fill_buf())
            .await
            .unwrap()
            .unwrap()
            .is_empty()
    );

    // While host write is backpressured, client -> native frames must still flow immediately.
    let cancel = json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": {"requestId": 99, "reason": "user cancelled"}
    });
    send(&mut client, cancel.clone()).await;
    assert_eq!(receive(&mut fixture).await, cancel);

    let approval = json!({"id":"approval","result":{"action":"accept"}});
    send(&mut client, approval.clone()).await;
    assert_eq!(receive(&mut fixture).await, approval);
    // A local error waits for host queue space while the worker exits.
    send(
        &mut client,
        json!({"id":100,"method":"tools/call","params":{}}),
    )
    .await;
    fixture.close().await.unwrap();
    assert_eq!(receive(&mut client).await, large_event);
    let error = receive(&mut client).await;
    assert_eq!(error["id"], 100);
    assert_eq!(error["error"]["code"], -32602);
    let disconnected = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(disconnected
        .to_string()
        .contains("native service closed connection"));
}

#[tokio::test]
async fn noninteractive_client_never_accepts_native_application_approval() {
    let (native_io, client_io) = tokio::io::duplex(32768);
    let count = Arc::new(AtomicUsize::new(0));
    let fixture_count = count.clone();
    let fixture = tokio::spawn(async move {
        let (fr, fw) = tokio::io::split(native_io);
        let mut transport = JsonTransport::new(fr, fw);
        let init = receive(&mut transport).await;
        assert_eq!(init["method"], "initialize");
        send(
            &mut transport,
            json!({
                "jsonrpc": "2.0",
                "id": init["id"],
                "result": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "synthetic", "version": "1"}
                }
            }),
        )
        .await;
        let initialized = receive(&mut transport).await;
        assert_eq!(initialized["method"], "notifications/initialized");

        let call = receive(&mut transport).await;
        assert_eq!(call["method"], "tools/call");
        fixture_count.fetch_add(1, Ordering::SeqCst);

        send(
            &mut transport,
            json!({
                "jsonrpc": "2.0",
                "id": "approval-1",
                "method": "elicitation/create",
                "params": {
                    "mode": "form",
                    "message": "Synthetic app approval",
                    "requestedSchema": {"type": "object", "properties": {}},
                    "_meta": {"persist": ["session"], "connector_id": "computer-use"}
                }
            }),
        )
        .await;
        let decision = receive(&mut transport).await;
        assert_eq!(decision["id"], "approval-1");
        assert_eq!(decision["result"]["action"], "cancel");

        send(
            &mut transport,
            json!({
                "jsonrpc": "2.0",
                "id": call["id"],
                "error": {
                    "code": -32603,
                    "message": "elicitation cancelled by non-interactive client"
                }
            }),
        )
        .await;
    });

    let (cr, cw) = tokio::io::split(client_io);
    let mut worker = Worker::from_transport(
        JsonTransport::new(cr, cw),
        None,
        ToolPolicy::default(),
        DEFAULT_START_TIMEOUT,
        DEFAULT_TOOL_TIMEOUT,
    );
    worker.initialize("synthetic-cli").await.unwrap();
    let err = worker
        .tool("js", json!({"code": "await cua.listWindows();"}), None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("elicitation cancelled"));
    assert_eq!(count.load(Ordering::SeqCst), 1);
    tokio::time::timeout(Duration::from_secs(2), fixture)
        .await
        .unwrap()
        .unwrap();
}

#[test]
fn save_images_preserves_order_and_metadata() {
    let directory = tempfile::tempdir().unwrap();
    let value = json!({"content":[
        {"type":"text","text":"before"},
        {"type":"image","mimeType":"image/png","data":"aGVsbG8=","_meta":{"screenshotId":"first"}},
        {"type":"image","mimeType":"image/webp","data":"d29ybGQ=","_meta":{"screenshotId":"second"}}
    ]});
    let artifacts = save_images(&value, directory.path()).unwrap();
    assert_eq!(artifacts.len(), 2);
    assert_eq!(artifacts[0]["content_index"], 1);
    assert_eq!(artifacts[0]["_meta"]["screenshotId"], "first");
    assert_eq!(artifacts[1]["content_index"], 2);
    assert_eq!(artifacts[1]["_meta"]["screenshotId"], "second");
    let first = PathBuf::from(artifacts[0]["path"].as_str().unwrap());
    let second = PathBuf::from(artifacts[1]["path"].as_str().unwrap());
    assert_eq!(std::fs::read(first).unwrap(), b"hello");
    assert_eq!(std::fs::read(second).unwrap(), b"world");
}

#[tokio::test]
async fn relay_filters_late_tools_list_response_after_cancellation() {
    let (host_client, host_bridge) = tokio::io::duplex(32768);
    let (native_bridge, native_server) = tokio::io::duplex(32768);
    let (hr, hw) = tokio::io::split(host_bridge);
    let (nr, nw) = tokio::io::split(native_bridge);
    let mut host_transport = JsonTransport::new(hr, hw);
    let mut native_transport = JsonTransport::new(nr, nw);
    let policy = ToolPolicy {
        enabled: Some(BTreeSet::from(["js".to_string()])),
        disabled: BTreeSet::new(),
    };
    let relay_task = tokio::spawn(async move {
        relay(
            &mut host_transport,
            &mut native_transport,
            std::future::pending::<()>(),
            &policy,
        )
        .await
    });

    let (hcr, hcw) = tokio::io::split(host_client);
    let mut client = JsonTransport::new(hcr, hcw);
    let (nsr, nsw) = tokio::io::split(native_server);
    let mut server = JsonTransport::new(nsr, nsw);

    send(
        &mut client,
        json!({"jsonrpc":"2.0","id":11,"method":"tools/list","params":{}}),
    )
    .await;
    assert_eq!(receive(&mut server).await["method"], "tools/list");
    send(
        &mut client,
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":11}}),
    )
    .await;
    assert_eq!(
        receive(&mut server).await["method"],
        "notifications/cancelled"
    );
    send(
        &mut server,
        json!({
            "jsonrpc":"2.0","id":11,
            "result":{"tools":[{"name":"js"},{"name":"turn_ended"}]}
        }),
    )
    .await;
    let reply = receive(&mut client).await;
    let names: Vec<_> = reply["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["js"]);
    drop(client);
    tokio::time::timeout(Duration::from_secs(2), relay_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn relay_skips_duplicate_turn_ended_after_explicit_host_turn_ended() {
    let (host_client, host_bridge) = tokio::io::duplex(32768);
    let (native_bridge, native_server) = tokio::io::duplex(32768);
    let (hr, hw) = tokio::io::split(host_bridge);
    let (nr, nw) = tokio::io::split(native_bridge);
    let mut host_transport = JsonTransport::new(hr, hw);
    let mut native_transport = JsonTransport::new(nr, nw);
    let policy = ToolPolicy::default();
    let relay_task = tokio::spawn(async move {
        relay(
            &mut host_transport,
            &mut native_transport,
            std::future::pending::<()>(),
            &policy,
        )
        .await
    });

    let (hcr, hcw) = tokio::io::split(host_client);
    let mut client = JsonTransport::new(hcr, hcw);
    let (nsr, nsw) = tokio::io::split(native_server);
    let mut server = JsonTransport::new(nsr, nsw);

    send(
        &mut client,
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"js","arguments":{"code":"1+1"}}}),
    )
    .await;
    let js_req = receive(&mut server).await;
    send(
        &mut server,
        json!({"jsonrpc":"2.0","id":1,"result":{"content":[]}}),
    )
    .await;
    let _ = receive(&mut client).await;

    let ctx = js_req["params"]["_meta"]["x-codex-turn-metadata"].clone();
    send(
        &mut client,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"turn_ended","arguments":{"hook_event_name":"Stop","session_id":ctx["session_id"],"turn_id":ctx["turn_id"]}}}),
    )
    .await;
    assert_eq!(receive(&mut server).await["params"]["name"], "turn_ended");
    send(
        &mut server,
        json!({"jsonrpc":"2.0","id":2,"result":{"content":[]}}),
    )
    .await;
    let _ = receive(&mut client).await;

    drop(client);
    assert!(
        tokio::time::timeout(Duration::from_millis(200), server.receive())
            .await
            .unwrap()
            .unwrap()
            .is_none(),
        "EOF must not synthesize a duplicate turn_ended"
    );
    tokio::time::timeout(Duration::from_secs(2), relay_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn cleanup_stops_after_missing_hook_and_retains_prior_failure() {
    for prior_failure in [false, true] {
        let (mut client, mut server, task) = test_relay(32768);
        if prior_failure {
            open_turn(&mut client, &mut server, "s", "failed").await;
        }
        open_turn(&mut client, &mut server, "s", "first").await;
        open_turn(&mut client, &mut server, "s", "second").await;
        drop(client);
        if prior_failure {
            let hook = receive(&mut server).await;
            send(
                &mut server,
                json!({"id":hook["id"],"result":{"isError":true}}),
            )
            .await;
        }
        let hook = receive(&mut server).await;
        assert_eq!(hook["params"]["name"], "turn_ended");
        send(
            &mut server,
            json!({"id":hook["id"],"error":{"code":-32601,"message":"unknown tool turn_ended"}}),
        )
        .await;
        assert!(
            tokio::time::timeout(Duration::from_secs(2), server.receive())
                .await
                .unwrap()
                .unwrap()
                .is_none(),
            "unexpected additional hook"
        );
        let result = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.is_err(), prior_failure);
    }
}

#[tokio::test]
async fn relay_confirms_turn_end_only_on_success_and_for_the_same_execution() {
    for (response, new_execution) in [
        (
            json!({"error":{"code":-32603,"message":"hook rejected","data":{"retryable":false}}}),
            false,
        ),
        (json!({"result":{"isError":true,"content":[]}}), false),
        (json!({"result":{"isError":"true"}}), false),
        (json!({"result":{"content":[]}}), true),
    ] {
        let (host_client, host_bridge) = tokio::io::duplex(32768);
        let (native_bridge, native_server) = tokio::io::duplex(32768);
        let (hr, hw) = tokio::io::split(host_bridge);
        let (nr, nw) = tokio::io::split(native_bridge);
        let task = tokio::spawn(async move {
            relay(
                &mut JsonTransport::new(hr, hw),
                &mut JsonTransport::new(nr, nw),
                std::future::pending(),
                &ToolPolicy::default(),
            )
            .await
        });
        let (cr, cw) = tokio::io::split(host_client);
        let mut client = JsonTransport::new(cr, cw);
        let (sr, sw) = tokio::io::split(native_server);
        let mut server = JsonTransport::new(sr, sw);
        send(&mut client, json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"js","_meta":{"callId":"same"},"arguments":{"code":"1"}}})).await;
        let first = receive(&mut server).await;
        send(
            &mut server,
            json!({"jsonrpc":"2.0","id":1,"result":{"content":[]}}),
        )
        .await;
        receive(&mut client).await;
        let context = first["params"]["_meta"]["x-codex-turn-metadata"].clone();
        send(&mut client, json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"turn_ended","arguments":{"session_id":context["session_id"],"turn_id":context["turn_id"]}}})).await;
        receive(&mut server).await;
        let execution = if new_execution {
            // A later js in the same turn must survive an older hook's ack.
            send(&mut client, json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"js","_meta":{"callId":"same"},"arguments":{"code":"2"}}})).await;
            let later = receive(&mut server).await;
            assert_eq!(later["params"]["_meta"]["x-codex-turn-metadata"], context);
            send(
                &mut server,
                json!({"jsonrpc":"2.0","id":3,"result":{"content":[]}}),
            )
            .await;
            receive(&mut client).await;
            later
        } else {
            first
        };
        let mut response = response;
        response["jsonrpc"] = json!("2.0");
        response["id"] = json!(2);
        send(&mut server, response.clone()).await;
        assert_eq!(receive(&mut client).await, response);
        drop(client);
        let cleanup = receive(&mut server).await;
        assert_eq!(cleanup["params"]["name"], "turn_ended");
        assert_eq!(
            cleanup["params"]["arguments"]["turn_id"],
            context["turn_id"]
        );
        assert_cleanup_metadata(&cleanup["params"]["_meta"], &execution["params"]["_meta"]);
        send(
            &mut server,
            json!({"jsonrpc":"2.0","id":cleanup["id"],"result":{"content":[]}}),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn relay_does_not_replay_an_unanswered_explicit_turn_end() {
    let (host_client, host_bridge) = tokio::io::duplex(32768);
    let (native_bridge, native_server) = tokio::io::duplex(32768);
    let (hr, hw) = tokio::io::split(host_bridge);
    let (nr, nw) = tokio::io::split(native_bridge);
    let task = tokio::spawn(async move {
        relay(
            &mut JsonTransport::new(hr, hw),
            &mut JsonTransport::new(nr, nw),
            std::future::pending(),
            &ToolPolicy::default(),
        )
        .await
    });
    let (cr, cw) = tokio::io::split(host_client);
    let mut client = JsonTransport::new(cr, cw);
    let (sr, sw) = tokio::io::split(native_server);
    let mut server = JsonTransport::new(sr, sw);
    send(
        &mut client,
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"js","arguments":{}}}),
    )
    .await;
    receive(&mut server).await;
    send(
        &mut server,
        json!({"jsonrpc":"2.0","id":1,"result":{"content":[]}}),
    )
    .await;
    receive(&mut client).await;
    send(&mut client, json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"turn_ended","arguments":{}}})).await;
    receive(&mut server).await;
    send(&mut client, json!({"jsonrpc":"2.0","id":2,"method":"ping"})).await;
    assert_eq!(receive(&mut client).await["error"]["code"], -32600);
    // The older hook cannot discharge a later execution with the same turn key.
    send(
        &mut client,
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"js","arguments":{}}}),
    )
    .await;
    let later = receive(&mut server).await;
    send(
        &mut server,
        json!({"jsonrpc":"2.0","id":3,"result":{"content":[]}}),
    )
    .await;
    receive(&mut client).await;
    drop(client);
    let cancel = receive(&mut server).await;
    assert_eq!(cancel["method"], "notifications/cancelled");
    assert_eq!(cancel["params"]["requestId"], 2);
    let cleanup = receive(&mut server).await;
    assert_cleanup_metadata(&cleanup["params"]["_meta"], &later["params"]["_meta"]);
    send(&mut server, json!({"id":cleanup["id"],"result":{}})).await;
    assert!(
        tokio::time::timeout(Duration::from_secs(2), server.receive())
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    let error = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(error
        .to_string()
        .contains("turn_ended outcome unknown and not replayed"));
}

#[tokio::test]
async fn relay_rotates_default_turn_after_explicit_host_turn_ended() {
    let (host_client, host_bridge) = tokio::io::duplex(32768);
    let (native_bridge, native_server) = tokio::io::duplex(32768);
    let (hr, hw) = tokio::io::split(host_bridge);
    let (nr, nw) = tokio::io::split(native_bridge);
    let mut host_transport = JsonTransport::new(hr, hw);
    let mut native_transport = JsonTransport::new(nr, nw);
    let relay_task = tokio::spawn(async move {
        relay(
            &mut host_transport,
            &mut native_transport,
            std::future::pending::<()>(),
            &ToolPolicy::default(),
        )
        .await
    });

    let (hcr, hcw) = tokio::io::split(host_client);
    let mut client = JsonTransport::new(hcr, hcw);
    let (nsr, nsw) = tokio::io::split(native_server);
    let mut server = JsonTransport::new(nsr, nsw);

    send(
        &mut client,
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"js","arguments":{}}}),
    )
    .await;
    let first = receive(&mut server).await;
    let first_context = first["params"]["_meta"]["x-codex-turn-metadata"].clone();
    send(
        &mut server,
        json!({"jsonrpc":"2.0","id":1,"result":{"content":[]}}),
    )
    .await;
    let _ = receive(&mut client).await;

    send(
        &mut client,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"turn_ended","arguments":{"hook_event_name":"Stop","session_id":first_context["session_id"],"turn_id":first_context["turn_id"]}}}),
    )
    .await;
    assert_eq!(receive(&mut server).await["params"]["name"], "turn_ended");
    send(
        &mut server,
        json!({"jsonrpc":"2.0","id":2,"result":{"content":[]}}),
    )
    .await;
    let _ = receive(&mut client).await;

    send(
        &mut client,
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"js","arguments":{}}}),
    )
    .await;
    let second = receive(&mut server).await;
    let second_context = second["params"]["_meta"]["x-codex-turn-metadata"].clone();
    assert_eq!(second_context["session_id"], first_context["session_id"]);
    assert_ne!(second_context["turn_id"], first_context["turn_id"]);
    send(
        &mut server,
        json!({"jsonrpc":"2.0","id":3,"result":{"content":[]}}),
    )
    .await;
    let _ = receive(&mut client).await;

    drop(client);
    let cleanup = receive(&mut server).await;
    assert_eq!(cleanup["params"]["name"], "turn_ended");
    assert_eq!(
        cleanup["params"]["arguments"]["turn_id"],
        second_context["turn_id"]
    );
    send(
        &mut server,
        json!({"jsonrpc":"2.0","id":cleanup["id"],"result":{"content":[]}}),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(2), relay_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[test]
fn prepare_tool_result_omits_inline_images_but_keeps_artifacts() {
    let directory = tempfile::tempdir().unwrap();
    let mut value = json!({"content":[
        {"type":"text","text":"before"},
        {"type":"image","mimeType":"image/png","data":"aGVsbG8=","_meta":{"screenshotId":"first"}}
    ]});
    prepare_tool_result(&mut value, Some(directory.path()), true).unwrap();
    let artifacts = value["bridge_artifacts"].as_array().unwrap();
    assert_eq!(artifacts.len(), 1);
    assert_eq!(artifacts[0]["mimeType"], "image/png");
    assert_eq!(artifacts[0]["bytes"], 5);
    assert!(artifacts[0]["path"].as_str().unwrap().ends_with(".png"));
    assert!(value["content"][1].get("data").is_none());
    assert_eq!(value["content"][1]["mimeType"], "image/png");
    assert_eq!(value["content"][1]["_meta"]["screenshotId"], "first");
    assert_eq!(value["content"][0]["text"], "before");

    let mut inline = json!({"content":[{"type":"image","mimeType":"image/png","data":"aGVsbG8="}]});
    prepare_tool_result(&mut inline, None, false).unwrap();
    assert_eq!(inline["content"][0]["data"], "aGVsbG8=");
}

#[tokio::test]
async fn relay_rejects_requests_beyond_the_active_request_limit() {
    let (host_client, host_bridge) = tokio::io::duplex(1024 * 1024);
    let (native_bridge, native_server) = tokio::io::duplex(32768);
    let (hr, hw) = tokio::io::split(host_bridge);
    let (nr, nw) = tokio::io::split(native_bridge);
    let relay_task = tokio::spawn(async move {
        relay(
            &mut JsonTransport::new(hr, hw),
            &mut JsonTransport::new(nr, nw),
            std::future::pending::<()>(),
            &ToolPolicy::default(),
        )
        .await
    });
    let (nsr, nsw) = tokio::io::split(native_server);
    let mut server = JsonTransport::new(nsr, nsw);
    let drain = tokio::spawn(async move { while let Ok(Some(_)) = server.receive().await {} });

    let (hcr, hcw) = tokio::io::split(host_client);
    let mut client = JsonTransport::new(hcr, hcw);
    for id in 0..MAX_ACTIVE_REQUESTS {
        send(
            &mut client,
            json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
                "params":{"name":"js","arguments":{}}}),
        )
        .await;
    }
    send(
        &mut client,
        json!({"jsonrpc":"2.0","id":"overflow","method":"tools/call",
            "params":{"name":"js","arguments":{}}}),
    )
    .await;
    let error = tokio::time::timeout(Duration::from_secs(10), client.receive())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(error["id"], "overflow");
    assert_eq!(error["error"]["code"], -32603);
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains("active request limit"));

    relay_task.abort();
    let _ = tokio::time::timeout(Duration::from_secs(2), relay_task)
        .await
        .unwrap();
    drain.abort();
    let _ = tokio::time::timeout(Duration::from_secs(2), drain)
        .await
        .unwrap();
}

#[test]
fn direct_computer_config_accepts_bom_and_reports_source() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("direct.json");
    let config = json!({"mcpServers":{"cua_repl":{"command":std::env::current_exe().unwrap(),"env":{"NODE_REPL_JS_BANNER":"await import(\"@oai/cua/tinyskyAlt\");\r\n"}}}});
    for prefix in ["", "\u{feff}"] {
        std::fs::write(&path, format!("{prefix}{config}")).unwrap();
        let launch = Launch::discover(NativeServer::Computer, Some(&path)).unwrap();
        assert_eq!(
            launch.summary()["config_source"],
            json!({"kind":"explicit_config","path":path})
        );
    }
}

#[test]
fn file_url_preserves_platform_paths() {
    #[cfg(unix)]
    assert_eq!(path_to_file_url(Path::new("/a\\b\tc")), "file:///a%5Cb%09c");
    #[cfg(windows)]
    {
        assert_eq!(
            path_to_file_url(Path::new(r"\\?\UNC\server\share\a b")),
            "file://server/share/a%20b"
        );
        assert_eq!(
            path_to_file_url(Path::new("\\\\?\\C:\\a b\x7f")),
            "file:///C:/a%20b%7F"
        );
    }
}

type TestTransport = JsonTransport<
    tokio::io::ReadHalf<tokio::io::DuplexStream>,
    tokio::io::WriteHalf<tokio::io::DuplexStream>,
>;
fn transport_pair(capacity: usize) -> (TestTransport, TestTransport) {
    let (a, b) = tokio::io::duplex(capacity);
    let (ar, aw) = tokio::io::split(a);
    let (br, bw) = tokio::io::split(b);
    (JsonTransport::new(ar, aw), JsonTransport::new(br, bw))
}

fn test_relay(
    capacity: usize,
) -> (
    TestTransport,
    TestTransport,
    tokio::task::JoinHandle<Result<()>>,
) {
    test_relay_with_capacities(32768, capacity)
}

fn test_relay_with_capacities(
    host_capacity: usize,
    native_capacity: usize,
) -> (
    TestTransport,
    TestTransport,
    tokio::task::JoinHandle<Result<()>>,
) {
    let (client, mut host) = transport_pair(host_capacity);
    let (server, mut native) = transport_pair(native_capacity);
    let task = tokio::spawn(async move {
        relay(
            &mut host,
            &mut native,
            std::future::pending(),
            &ToolPolicy::default(),
        )
        .await
    });
    (client, server, task)
}

async fn open_turn(
    client: &mut TestTransport,
    server: &mut TestTransport,
    session: &str,
    turn: &str,
) {
    send(client, json!({"method":"tools/call","id":1,"params":{"name":"js","_meta":{"x-codex-turn-metadata":{"session_id":session,"turn_id":turn}}}})).await;
    assert_eq!(receive(server).await["params"]["name"], "js");
    send(server, json!({"id":1,"result":{}})).await;
    assert_eq!(receive(client).await["id"], 1);
}

#[tokio::test]
async fn host_eof_drains_partial_native_write_before_turn_cleanup() {
    let (mut client, mut server, task) = test_relay(128);
    open_turn(&mut client, &mut server, "s", "a").await;
    let frame = json!({"method":"notifications/message","params":{"data":"x".repeat(16384)}});
    send(&mut client, frame.clone()).await;
    assert!(
        !tokio::time::timeout(Duration::from_secs(2), server.reader.reader.fill_buf())
            .await
            .unwrap()
            .unwrap()
            .is_empty()
    );
    client.close().await.unwrap();
    assert_eq!(receive(&mut server).await, frame);
    let hook = receive(&mut server).await;
    assert_eq!(hook["params"]["name"], "turn_ended");
    assert_eq!(
        hook["params"]["arguments"],
        json!({"session_id":"s","turn_id":"a","hook_event_name":"Stop"})
    );
    send(&mut server, json!({"id":hook["id"],"result":{}})).await;
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn host_eof_stops_forwarding_worker_notifications_during_drain() {
    let (mut client, mut server, task) = test_relay_with_capacities(128, 1024);
    send(
        &mut client,
        json!({"id":1,"method":"tools/call","params":{"name":"js"}}),
    )
    .await;
    assert_eq!(receive(&mut server).await["id"], 1);
    let frame = json!({"method":"notifications/message","params":{"data":"x".repeat(8192)}});
    send(&mut client, frame.clone()).await;
    client.close().await.unwrap();
    // Hold the outbound frame in the worker pipe while EOF becomes readable.
    assert!(
        !tokio::time::timeout(Duration::from_secs(2), server.reader.reader.fill_buf())
            .await
            .unwrap()
            .unwrap()
            .is_empty()
    );
    let mut reader = server.reader;
    let mut writer = JsonTransport::new(tokio::io::empty(), server.writer.writer);
    let cleanup = async {
        assert_eq!(reader.receive().await.unwrap().unwrap(), frame);
        let cancel = reader.receive().await.unwrap().unwrap();
        assert_eq!(cancel["method"], "notifications/cancelled");
        assert_eq!(cancel["params"]["requestId"], 1);
        let hook = reader.receive().await.unwrap().unwrap();
        assert_eq!(hook["params"]["name"], "turn_ended");
        hook["id"].clone()
    };
    let (ack, mut hook_id) = tokio::sync::oneshot::channel();
    let worker = async {
        loop {
            send(
                &mut writer,
                json!({"method":"notifications/message","params":{"data":"n".repeat(512)}}),
            )
            .await;
            if let Ok(id) = hook_id.try_recv() {
                send(&mut writer, json!({"id":id,"result":{}})).await;
                break;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(worker, async {
            ack.send(cleanup.await).unwrap();
        });
        assert!(task
            .await
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("interrupted"));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn native_eof_drains_notifications_and_final_response() {
    let (mut client, mut server, task) = test_relay_with_capacities(128, 2048);
    send(&mut client, json!({"method":"tools/call","id":2})).await;
    send(&mut client, json!({"id":1,"method":"ping"})).await;
    assert_eq!(receive(&mut server).await["id"], 1);
    let mut frames: Vec<_> = (0..80).map(|i| json!({"method":"notifications/message","params":{"index":i,"data":"x".repeat(1024)}})).collect();
    frames.push(json!({"id":1,"result":{}}));
    for frame in &frames {
        send(&mut server, frame.clone()).await;
    }
    server.close().await.unwrap();
    // Let the relay observe worker EOF while its host pipe is full.
    tokio::task::yield_now().await;
    let local = receive(&mut client).await;
    assert_eq!(local["id"], 2);
    assert_eq!(local["error"]["code"], -32602);
    for frame in frames {
        assert_eq!(receive(&mut client).await, frame);
    }
    let error = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(format!("{error:#}").contains("native service closed connection"));
    assert!(
        tokio::time::timeout(Duration::from_secs(2), client.receive())
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn partial_turn_end_uses_one_matching_context_and_rejects_ambiguity() {
    let (mut client, mut server, task) = test_relay(32768);
    for (session, turn) in [("s", "a"), ("s", "b"), ("other", "b")] {
        open_turn(&mut client, &mut server, session, turn).await;
    }
    for args in [json!({"turn_id":"b"}), json!({"session_id":"s"})] {
        send(
            &mut client,
            json!({"method":"tools/call","id":2,"params":{"name":"turn_ended","arguments":args}}),
        )
        .await;
        assert_eq!(receive(&mut client).await["error"]["code"], -32602);
    }
    for (args, turn) in [
        (json!({"turn_id":"a"}), "a"),
        (json!({"session_id":"s"}), "b"),
    ] {
        send(
            &mut client,
            json!({"method":"tools/call","id":3,"params":{"name":"turn_ended","arguments":args}}),
        )
        .await;
        let call = receive(&mut server).await;
        let expected = json!({"session_id":"s","turn_id":turn});
        assert_eq!(call["params"]["_meta"]["x-codex-turn-metadata"], expected);
        for key in ["session_id", "turn_id"] {
            assert_eq!(call["params"]["arguments"][key], expected[key]);
        }
        send(&mut server, json!({"id":3,"result":{}})).await;
        receive(&mut client).await;
    }
    send(&mut client, json!({"method":"tools/call","id":4,"params":{"name":"turn_ended","arguments":{"turn_id":"unknown"}}})).await;
    let call = receive(&mut server).await;
    let context = &call["params"]["_meta"]["x-codex-turn-metadata"];
    assert_eq!(context["turn_id"], "unknown");
    assert_eq!(
        context["session_id"],
        call["params"]["arguments"]["session_id"]
    );
    assert_ne!(context["session_id"], "other");
    send(&mut server, json!({"id":4,"result":{}})).await;
    receive(&mut client).await;
    drop(client);
    let remaining = receive(&mut server).await;
    assert_eq!(remaining["params"]["arguments"]["session_id"], "other");
    send(&mut server, json!({"id":remaining["id"],"result":{}})).await;
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn cleanup_rejects_null_result_and_still_ends_remaining_turn() {
    let (mut client, mut server, task) = test_relay(32768);
    for turn in ["a", "b"] {
        open_turn(&mut client, &mut server, "s", turn).await;
    }
    drop(client);
    for (turn, result) in [("a", Value::Null), ("b", json!({}))] {
        let hook = receive(&mut server).await;
        assert_eq!(hook["params"]["arguments"]["turn_id"], turn);
        send(&mut server, json!({"id":hook["id"],"result":result})).await;
    }
    let err = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(format!("{err:#}").contains("cleanup rejected"));
}

#[tokio::test]
async fn relay_closes_all_explicit_turns() {
    let (mut client, mut server, task) = test_relay(32768);
    for t in ["a", "b"] {
        open_turn(&mut client, &mut server, "s", t).await;
    }
    drop(client);
    let mut turns = BTreeSet::new();
    for _ in 0..2 {
        let hook = receive(&mut server).await;
        turns.insert(
            hook["params"]["arguments"]["turn_id"]
                .as_str()
                .unwrap()
                .to_owned(),
        );
        send(&mut server, json!({"id":hook["id"],"result":{}})).await;
    }
    assert_eq!(turns, BTreeSet::from(["a".to_owned(), "b".to_owned()]));
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn relay_does_not_cancel_initialize() {
    let (mut client, mut server, task) = test_relay(32768);
    send(&mut client, json!({"id":1,"method":"initialize"})).await;
    receive(&mut server).await;
    drop(client);
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(server.receive().await.unwrap().is_none());
}

#[tokio::test]
async fn relay_rejects_batches_and_keeps_host_session() {
    let (mut client, mut server, task) = test_relay(32768);
    send(&mut client, json!([{"id":1,"method":"tools/call"}])).await;
    assert_eq!(receive(&mut client).await["error"]["code"], -32600);
    send(&mut client, json!({"id":2,"method":"ping"})).await;
    assert_eq!(receive(&mut server).await["id"], 2);
    send(&mut server, json!([])).await;
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
}

#[tokio::test]
async fn reader_skips_whitespace_through_eof() {
    let mut tr = JsonTransport::new(&b" \r\n\t\n{\"id\":1}\n  "[..], tokio::io::sink());
    assert_eq!(receive(&mut tr).await, json!({"id":1}));
    assert!(tr.receive().await.unwrap().is_none());
}

#[tokio::test]
async fn reader_uses_large_reads_for_large_frames() {
    struct Reads<'a> {
        bytes: &'a [u8],
        calls: usize,
    }
    impl AsyncRead for Reads<'_> {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            self.calls += 1;
            std::pin::Pin::new(&mut self.bytes).poll_read(cx, buf)
        }
    }
    let object = json!({"text":"x".repeat(128 * 1024)});
    let line = format!("{object}\n");
    let input = Reads {
        bytes: line.as_bytes(),
        calls: 0,
    };
    let mut transport = JsonTransport::new(input, tokio::io::sink());
    assert_eq!(receive(&mut transport).await, object);
    assert!(transport.reader.reader.get_ref().calls <= 3);
}

#[tokio::test]
async fn host_error_during_partial_native_write_never_appends_cleanup() {
    use tokio::io::AsyncReadExt;
    let (mut client, server, task) = test_relay(8);
    let mut reader = server.reader.reader;
    send(
        &mut client,
        json!({"id":1,"method":"ping","data":"x".repeat(1000)}),
    )
    .await;
    let mut prefix = [0; 1];
    tokio::time::timeout(Duration::from_secs(2), reader.read_exact(&mut prefix))
        .await
        .unwrap()
        .unwrap();
    client.writer.writer.write_all(b"bad\n").await.unwrap();
    let err = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(format!("{err:#}").contains("incomplete"));
    let mut tail = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), reader.read_to_end(&mut tail))
        .await
        .unwrap()
        .unwrap();
    assert!(
        !tail.contains(&b'\n'),
        "cleanup appended to truncated frame"
    );
}

#[test]
fn cleanup_errors_must_identify_missing_hook() {
    assert!(is_missing_cleanup_tool(&json!({
        "code":-32603, "message":"MCP error: tool 'turn_ended' not found"
    })));
    for (code, message) in [
        (-32601, "internal callback failed"),
        (-32603, "method not found"),
        (-32603, "unknown tool foo"),
        (-32603, "unknown tool turn_ended.extra"),
        (-32603, "cache entry for turn_ended not found"),
        (-32603, "notunknown tool turn_ended"),
        (-32603, "MCP error: subtool 'turn_ended' not found"),
        (-32601, "turn_ended: dependency not found"),
        (-32603, "turn_ended failed: unknown tool helper"),
    ] {
        assert!(!is_missing_cleanup_tool(
            &json!({"code":code,"message":message})
        ));
    }
}

#[test]
fn request_ids_match_javascript_integer_boundaries() {
    const LIMIT: i64 = (1 << 53) - 1;
    let mut pending = Pending::default();
    let mut turns = TurnTracker::new();
    let mut route = |id| {
        route_host(
            json!({"id":id, "method":"ping"}),
            &mut pending,
            &mut turns,
            &ToolPolicy::default(),
        )
    };
    for id in [json!(LIMIT + 1), json!(-LIMIT - 1), json!(u64::MAX)] {
        let Destination::Local(reply) = route(id) else {
            panic!("unsafe request id accepted")
        };
        assert_eq!(
            reply["error"],
            json!({"code":-32600, "message":"request id must be a string or safe integer"})
        );
        assert_eq!(reply["id"], Value::Null);
    }
    for id in [json!(LIMIT), json!(-LIMIT), json!(u64::MAX.to_string())] {
        assert!(matches!(route(id.clone()), Destination::Native(row) if row["id"] == id));
    }
}

#[tokio::test]
async fn cancellations_preserve_initialize_and_requests_with_ids() {
    let (mut host, mut native, task) = test_relay(32768);
    for (method, id, cancel_id) in [("initialize", 10, None), ("ping", 20, Some(21))] {
        send(&mut host, json!({"method":method,"id":id})).await;
        assert_eq!(receive(&mut native).await["id"], id);
        let mut cancel = json!({"method":"notifications/cancelled","params":{"requestId":id}});
        if let Some(cancel_id) = cancel_id {
            cancel["id"] = json!(cancel_id);
        }
        send(&mut host, cancel.clone()).await;
        assert_eq!(receive(&mut native).await, cancel);
        send(&mut host, json!({"method":"ping","id":id})).await;
        assert_eq!(receive(&mut host).await["error"]["code"], -32600);
        for completed in Some(id).into_iter().chain(cancel_id) {
            send(&mut native, json!({"id":completed,"result":{}})).await;
            assert_eq!(receive(&mut host).await["id"], completed);
        }
    }
    drop(host);
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn opposite_direction_ids_do_not_complete_catalog() {
    let (mut client, mut server, task) = test_relay(32768);
    send(&mut client, json!({"method":"tools/list","id":1})).await;
    receive(&mut server).await;
    send(&mut server, json!({"method":"elicitation/create","id":1})).await;
    receive(&mut client).await;
    send(&mut client, json!({"result":{"action":"accept"},"id":1})).await;
    assert_eq!(receive(&mut server).await["result"]["action"], "accept");
    send(&mut client, json!({"method":"ping","id":1})).await;
    assert_eq!(receive(&mut client).await["error"]["code"], -32600);
    send(&mut server, json!({"result":{"tools":[]},"id":1})).await;
    receive(&mut client).await;
    drop(client);
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn cancelled_catalog_keeps_its_id_until_response() {
    let (mut client, mut server, task) = test_relay(32768);
    send(&mut client, json!({"method":"tools/list","id":1})).await;
    receive(&mut server).await;
    send(
        &mut client,
        json!({"method":"notifications/cancelled","params":{"requestId":1}}),
    )
    .await;
    receive(&mut server).await;
    send(&mut client, json!({"method":"ping","id":1})).await;
    assert_eq!(receive(&mut client).await["error"]["code"], -32600);
    drop(client);
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(server.receive().await.unwrap().is_none());
}

#[tokio::test]
async fn duplicate_cancel_flush_preserves_queued_js_reusing_the_ping_id() {
    let (mut host, mut worker, task) = test_relay(64);
    send(&mut host, json!({"method":"ping","id":1})).await;
    assert_eq!(receive(&mut worker).await["method"], "ping");
    // Each cancellation is larger than the pipe. The local error proves both
    // were queued while the first was still waiting for the worker to read.
    let cancel = json!({"method":"notifications/cancelled","params":{"requestId":1,"reason":"x".repeat(128)}});
    for _ in 0..2 {
        send(&mut host, cancel.clone()).await;
    }
    send(&mut host, json!([])).await;
    assert_eq!(receive(&mut host).await["error"]["code"], -32600);
    assert_eq!(receive(&mut worker).await, cancel);

    send(
        &mut host,
        json!({"method":"tools/call","id":1,"params":{"name":"js"}}),
    )
    .await;
    send(&mut host, json!([])).await;
    assert_eq!(receive(&mut host).await["error"]["code"], -32600);
    assert_eq!(receive(&mut worker).await, cancel);
    let js = receive(&mut worker).await;
    assert_eq!(js["id"], 1);
    assert_eq!(js["params"]["name"], "js");
    send(&mut worker, json!({"id":1,"result":{}})).await;
    assert_eq!(receive(&mut host).await["result"], json!({}));
    drop(host);
    let hook = receive(&mut worker).await;
    assert_eq!(hook["params"]["arguments"]["hook_event_name"], "Stop");
    send(&mut worker, json!({"id":hook["id"],"result":{}})).await;
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[test]
fn environment_keys_follow_platform_case_rules() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mixed-case.json");
    let exe = std::env::current_exe().unwrap();
    let config = |repl: &Path| {
        json!({"mcpServers":{
            "cua_repl":{"command":exe,"env":{"cua_repl_node_repl_path":repl}},
            "node_repl":{"command":exe,"env":{"browser_use_access_executor_id":"fixture"}, "env_vars":["PaTh"]}
        }})
    };
    std::fs::write(&path, config(&exe).to_string()).unwrap();
    Launch::discover(NativeServer::Computer, Some(&path)).unwrap();
    let browser = Launch::discover(NativeServer::Browser, Some(&path)).unwrap();
    assert_eq!(
        browser.summary()["browser_access_env"]["executor_id"],
        cfg!(windows)
    );
    #[cfg(windows)]
    {
        let env = browser.environment().unwrap();
        assert_eq!(
            env.keys()
                .filter(|key| key.eq_ignore_ascii_case("PATH"))
                .count(),
            1
        );
    }
    std::fs::write(&path, config(Path::new("relative.exe")).to_string()).unwrap();
    let launch = Launch::discover(NativeServer::Computer, Some(&path)).unwrap();
    assert_eq!(
        launch
            .warnings
            .iter()
            .any(|warning| warning.contains("CUA_REPL_NODE_REPL_PATH")),
        cfg!(windows)
    );
}

#[test]
fn open_turn_limit_preserves_existing_executions_and_releases_capacity() {
    let mut tracker = TurnTracker::new();
    let js =
        |n| json!({"_meta":{"x-codex-turn-metadata":{"session_id":"s","turn_id":format!("t{n}")}}});
    for n in 0..64 {
        tracker.prepare_call_meta(&mut js(n), "js").unwrap();
    }
    assert!(tracker.prepare_call_meta(&mut js(64), "js").is_err());
    let mut end = json!({"arguments":{"session_id":"s","turn_id":"t0"}});
    let ending = tracker
        .prepare_call_meta(&mut end, "turn_ended")
        .unwrap()
        .unwrap();
    assert_eq!(end["_meta"]["x-codex-turn-metadata"]["turn_id"], "t0");
    tracker.confirm(&ending, &json!({}));
    tracker.prepare_call_meta(&mut js(64), "js").unwrap();
    assert_eq!(tracker.cleanup_contexts().count(), 64);
}

#[tokio::test]
async fn cancelled_catalogs_release_active_capacity_and_late_pages_remain_filtered() {
    let (mut client, mut host) = transport_pair(32768);
    let (mut server, mut native) = transport_pair(32768);
    let policy = ToolPolicy {
        enabled: None,
        disabled: BTreeSet::from(["hidden".into()]),
    };
    let task = tokio::spawn(async move {
        relay(&mut host, &mut native, std::future::pending(), &policy).await
    });
    for id in 0..=MAX_ACTIVE_REQUESTS {
        send(&mut client, json!({"method":"tools/list","id":id})).await;
        assert_eq!(receive(&mut server).await["id"], id);
        send(
            &mut client,
            json!({"method":"notifications/cancelled","params":{"requestId":id}}),
        )
        .await;
        assert_eq!(receive(&mut server).await["params"]["requestId"], id);
    }
    // Exercise both the oldest (evicted) and newest retained cancellation.
    for id in [0, MAX_ACTIVE_REQUESTS] {
        send(
            &mut server,
            json!({"id":id,"result":{"tools":[{"name":"hidden"},{"name":"js"}]}}),
        )
        .await;
        assert_eq!(
            receive(&mut client).await["result"]["tools"],
            json!([{"name":"js"}])
        );
    }
    send(&mut client, json!({"method":"ping","id":"new"})).await;
    assert_eq!(receive(&mut server).await["id"], "new");
    drop(client);
    assert_eq!(receive(&mut server).await["params"]["requestId"], "new");
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(server.receive().await.unwrap().is_none());
}

#[tokio::test]
async fn unanswered_cancelled_hook_only_suppresses_its_own_turn() {
    let (mut client, mut server, task) = test_relay(32768);
    for id in ["a", "b"] {
        send(&mut client,json!({"id":id,"method":"tools/call","params":{"name":"js","_meta":{"x-codex-turn-metadata":{"session_id":"s","turn_id":id}}}})).await;
        receive(&mut server).await;
        send(&mut server, json!({"id":id,"result":{}})).await;
        receive(&mut client).await;
    }
    send(&mut client,json!({"id":"end","method":"tools/call","params":{"name":"turn_ended","arguments":{"session_id":"s","turn_id":"a"}}})).await;
    receive(&mut server).await;
    send(
        &mut client,
        json!({"method":"notifications/cancelled","params":{"requestId":"end"}}),
    )
    .await;
    receive(&mut server).await;
    drop(client);
    let cleanup = receive(&mut server).await;
    assert_eq!(cleanup["params"]["arguments"]["turn_id"], "b");
    send(&mut server, json!({"id":cleanup["id"],"result":{}})).await;
    let err = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(err
        .to_string()
        .contains("turn_ended outcome unknown and not replayed"));
    assert!(server.receive().await.unwrap().is_none());
}

#[tokio::test]
async fn interrupt_only_cleans_up_calls_that_reached_native() {
    let (mut client, mut host) = transport_pair(32768);
    let capacity = 1024;
    let (mut server, mut native) = transport_pair(capacity);
    let (interrupt, signal) = tokio::sync::oneshot::channel();
    let (selected, stopping) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let stop = async {
            signal.await.unwrap();
            selected.send(()).unwrap();
        };
        relay(&mut host, &mut native, stop, &ToolPolicy::default()).await
    });
    open_turn(&mut client, &mut server, "s", "a").await;
    // Fill exactly one pipe. Every subsequent frame is still wholly unsent.
    let mut fill = json!({"method":"fixture/fill","data":""});
    fill["data"] = json!("x".repeat(capacity - fill.to_string().len() - 1));
    send(&mut client, fill.clone()).await;
    send(
        &mut client,
        json!({"method":"tools/call","id":2,"params":{"name":"turn_ended"}}),
    )
    .await;
    for (id, turn) in [(3, "a"), (4, "b")] {
        send(&mut client, json!({"method":"tools/call","id":id,"params":{"name":"js","_meta":{"queued":true,"x-codex-turn-metadata":{"session_id":"s","turn_id":turn}}}})).await;
    }
    send(&mut client, json!({"method":"ping","id":5})).await;
    let approval = json!({"method":"elicitation/create","id":"prompt"});
    send(&mut server, approval.clone()).await;
    assert_eq!(receive(&mut client).await, approval);
    send(
        &mut client,
        json!({"id":"prompt","result":{"action":"accept"}}),
    )
    .await;
    // The local error is a barrier proving the relay consumed all queued calls.
    send(&mut client, json!({"method":"tools/call","id":6})).await;
    assert_eq!(receive(&mut client).await["error"]["code"], -32602);
    interrupt.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), stopping)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(receive(&mut server).await, fill);
    assert_eq!(
        receive(&mut server).await,
        json!({"jsonrpc":"2.0","id":"prompt","result":{"action":"cancel"}})
    );
    let hook = receive(&mut server).await;
    assert_eq!(hook["params"]["name"], "turn_ended");
    assert_eq!(
        hook["params"]["arguments"],
        json!({"session_id":"s","turn_id":"a","hook_event_name":"Interrupt"})
    );
    assert!(hook["params"]["_meta"].get("queued").is_none());
    send(&mut server, json!({"id":hook["id"],"result":{}})).await;
    let error = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "native action interrupted; outcome unknown and not replayed"
    );
    assert!(server.receive().await.unwrap().is_none());
}

#[tokio::test]
async fn eof_settles_only_reverse_requests_without_a_delivered_host_reply() {
    let (mut client, mut server, task) = test_relay(32768);
    for (id, method) in [
        (1, "ping"),
        (2, "elicitation/create"),
        (3, "fixture/other"),
        (4, "elicitation/create"),
    ] {
        let request = json!({"id":id,"method":method});
        send(&mut server, request.clone()).await;
        assert_eq!(receive(&mut client).await, request);
    }
    let accepted = json!({"id":4,"result":{"action":"accept"}});
    send(&mut client, accepted.clone()).await;
    client.close().await.unwrap();
    assert_eq!(receive(&mut server).await, accepted);
    let mut replies = Vec::new();
    for _ in 0..3 {
        replies.push(receive(&mut server).await);
    }
    replies.sort_by_key(|r| r["id"].as_u64());
    assert_eq!(
        replies,
        [
            json!({"jsonrpc":"2.0","id":1,"result":{}}),
            json!({"jsonrpc":"2.0","id":2,"result":{"action":"cancel"}}),
            json!({"jsonrpc":"2.0","id":3,"error":{"code":-32603,"message":"client ended before native request could be presented"}})
        ]
    );
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(server.receive().await.unwrap().is_none());
}

#[tokio::test]
async fn worker_cancelled_reverse_requests_release_capacity_and_need_no_eof_reply() {
    for count in [1, MAX_ACTIVE_REQUESTS + 1] {
        let (mut host, mut worker, task) = test_relay(32768);
        for id in 1..=count {
            for row in [
                json!({"id":id,"method":"elicitation/create"}),
                json!({"method":"notifications/cancelled","params":{"requestId":id}}),
            ] {
                send(&mut worker, row.clone()).await;
                assert_eq!(receive(&mut host).await, row);
            }
        }
        drop(host);
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(worker.receive().await.unwrap().is_none());
    }
}

#[tokio::test]
async fn old_reverse_reply_cannot_settle_a_reused_worker_id() {
    let (mut host, mut worker, task) = test_relay(64);
    let request = json!({"id":1,"method":"elicitation/create"});
    send(&mut worker, request.clone()).await;
    assert_eq!(receive(&mut host).await, request);
    let reply = json!({"id":1,"result":{"action":"accept","data":"x".repeat(128)}});
    send(&mut host, reply.clone()).await;
    // Leave the reply partially written while the worker reuses the ID.
    let prefix = tokio::time::timeout(Duration::from_secs(2), worker.reader.reader.fill_buf())
        .await
        .unwrap()
        .unwrap();
    assert!(!prefix.is_empty() && !prefix.contains(&b'\n'));
    for row in [
        json!({"method":"notifications/cancelled","params":{"requestId":1}}),
        request,
    ] {
        send(&mut worker, row.clone()).await;
        assert_eq!(receive(&mut host).await, row);
    }
    assert_eq!(receive(&mut worker).await, reply);
    drop(host);
    assert_eq!(
        receive(&mut worker).await,
        json!({"jsonrpc":"2.0","id":1,"result":{"action":"cancel"}})
    );
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn cleanup_propagates_missing_cache_entry_and_attempts_remaining_hooks() {
    let (mut client, mut server, task) = test_relay(32768);
    open_turn(&mut client, &mut server, "s", "a").await;
    open_turn(&mut client, &mut server, "s", "b").await;
    drop(client);
    let first = receive(&mut server).await;
    let message = "cache entry for turn_ended not found";
    send(
        &mut server,
        json!({"id":first["id"],"error":{"code":-32603,"message":message}}),
    )
    .await;
    let second = receive(&mut server).await;
    assert_eq!(second["params"]["arguments"]["turn_id"], "b");
    send(&mut server, json!({"id":second["id"],"result":{}})).await;
    let error = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(format!("{error:#}").contains(message));
}

#[test]
fn full_context_disambiguates_partial_turn_end_and_conflicts_take_precedence() {
    let mut turns = TurnTracker::new();
    for turn in ["a", "b"] {
        turns
            .prepare_call_meta(
                &mut json!({"_meta":{"x-codex-turn-metadata":{"session_id":"s","turn_id":turn}}}),
                "js",
            )
            .unwrap();
    }
    for (session, expected_error) in [("other", Some("conflict")), ("s", None)] {
        let context = json!({"session_id":session,"turn_id":"b","native":true}).to_string();
        let mut params =
            json!({"arguments":{"session_id":"s"},"_meta":{"x-codex-turn-metadata":context}});
        let ending = turns.prepare_call_meta(&mut params, "turn_ended");
        if let Some(message) = expected_error {
            assert!(ending.err().unwrap().to_string().contains(message));
        } else {
            assert_eq!(params["_meta"]["x-codex-turn-metadata"], context);
            assert_eq!(params["arguments"]["turn_id"], "b");
            turns.confirm(&ending.unwrap().unwrap(), &json!({}));
        }
    }
    assert_eq!(
        turns
            .cleanup_contexts()
            .map(|m| m["x-codex-turn-metadata"]["turn_id"].clone())
            .collect::<Vec<_>>(),
        [json!("a")]
    );
}

#[tokio::test]
async fn batch_services_worker_requests_without_losing_partial_input() {
    let (client, native) = tokio::io::duplex(1024);
    let (cr, cw) = tokio::io::split(client);
    let (nr, nw) = tokio::io::split(native);
    let mut worker = Worker::from_transport(
        JsonTransport::new(cr, cw),
        None,
        ToolPolicy::default(),
        DEFAULT_START_TIMEOUT,
        DEFAULT_TOOL_TIMEOUT,
    );
    let mut fixture = JsonTransport::new(nr, nw);
    let (input, mut writer) = tokio::io::duplex(1);
    let mut reader = BufReader::new(input);
    let mut line = Vec::new();
    let feed = async {
        writer.write_all(br#"{"name":"js""#).await.unwrap();
        send(&mut fixture, json!({"id":1,"method":"ping"})).await;
        assert_eq!(
            receive(&mut fixture).await,
            json!({"jsonrpc":"2.0","id":1,"result":{}})
        );
        send(&mut fixture, json!({"id":2,"method":"elicitation/create"})).await;
        assert_eq!(receive(&mut fixture).await["result"]["action"], "cancel");
        writer.write_all(b"}\n").await.unwrap();
    };
    let (bytes, ()) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(worker.read_batch_line(&mut reader, &mut line), feed)
    })
    .await
    .unwrap();
    assert_eq!(bytes.unwrap(), line.len());
    assert_eq!(line, b"{\"name\":\"js\"}\n");
}

#[tokio::test]
async fn cli_requires_exactly_one_response_payload_and_accepts_explicit_null() {
    for row in [
        json!({"id":1}),
        json!({"id":1,"result":{},"error":{"code":-32603}}),
        json!({"id":1,"result":null}),
    ] {
        let wire = row.to_string();
        let mut worker = Worker::from_transport(
            JsonTransport::new(wire.as_bytes(), tokio::io::sink()),
            None,
            ToolPolicy::default(),
            DEFAULT_START_TIMEOUT,
            DEFAULT_TOOL_TIMEOUT,
        );
        let result = worker.tool("js", json!({}), None).await;
        if row.get("result") == Some(&Value::Null) {
            assert_eq!(result.unwrap(), Value::Null);
        } else {
            assert!(result
                .unwrap_err()
                .to_string()
                .contains("exactly one of result or error"));
        }
    }
}

#[test]
fn save_images_rolls_back_only_artifacts_created_by_the_failing_call() {
    let directory = tempfile::tempdir().unwrap();
    let image = json!({"type":"image","mimeType":"image/png","data":"aGVsbG8="});
    let prior = save_images(&json!({"content":[image]}), directory.path()).unwrap();
    for invalid in [
        json!({"type":"image","mimeType":"image/png","data":"!"}),
        json!({"type":"image","mimeType":"unknown"}),
    ] {
        assert!(save_images(&json!({"content":[image, invalid]}), directory.path()).is_err());
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
        assert_eq!(
            std::fs::read(prior[0]["path"].as_str().unwrap()).unwrap(),
            b"hello"
        );
    }
}

#[tokio::test]
async fn cancelled_hook_history_releases_capacity_and_preserves_later_executions() {
    let (mut client, mut server, task) = test_relay(32768);
    open_turn(&mut client, &mut server, "s", "old").await;
    for id in 0..=MAX_ACTIVE_REQUESTS {
        let turn = if id == 0 { "old" } else { "later" };
        send(&mut client, json!({"method":"tools/call","id":id,"params":{"name":"turn_ended","arguments":{"session_id":"s","turn_id":turn}}})).await;
        assert_eq!(receive(&mut server).await["id"], id);
        send(
            &mut client,
            json!({"method":"notifications/cancelled","params":{"requestId":id}}),
        )
        .await;
        assert_eq!(receive(&mut server).await["params"]["requestId"], id);
    }
    // Each retained hook captured no execution for this key. The evicted hook
    // captured the old execution, which must not be replayed on shutdown.
    send(&mut client,json!({"method":"tools/call","id":"fresh","params":{"name":"js","_meta":{"x-codex-turn-metadata":{"session_id":"s","turn_id":"later"}}}})).await;
    assert_eq!(receive(&mut server).await["id"], "fresh");
    send(&mut server, json!({"id":"fresh","result":{}})).await;
    receive(&mut client).await;
    drop(client);
    let hook = receive(&mut server).await;
    assert_eq!(
        hook["params"]["arguments"],
        json!({"hook_event_name":"Interrupt","session_id":"s","turn_id":"later"})
    );
    send(&mut server, json!({"id":hook["id"],"result":{}})).await;
    let error = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("turn_ended outcome unknown"));
    assert!(server.receive().await.unwrap().is_none());
}

#[tokio::test]
async fn late_js_response_after_host_cancellation_allows_normal_stop() {
    let (mut client, mut server, task) = test_relay(32768);
    send(
        &mut client,
        json!({"method":"tools/call","id":1,"params":{"name":"js"}}),
    )
    .await;
    receive(&mut server).await;
    send(
        &mut client,
        json!({"method":"notifications/cancelled","params":{"requestId":1}}),
    )
    .await;
    assert_eq!(receive(&mut server).await["params"]["requestId"], 1);
    let settled = json!({"id":1,"error":{"code":-32603,"message":"cancelled"}});
    send(&mut server, settled.clone()).await;
    assert_eq!(receive(&mut client).await, settled);
    drop(client);
    let hook = receive(&mut server).await;
    assert_eq!(hook["params"]["arguments"]["hook_event_name"], "Stop");
    send(&mut server, json!({"id":hook["id"],"result":{}})).await;
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
