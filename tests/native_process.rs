use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Read, Seek, Write},
    path::Path,
    process::{Command, Stdio},
    sync::{mpsc, OnceLock},
    time::{Duration, Instant},
};

// File capture lets the test enforce the exit deadline even with large output.
fn run_output(command: &mut Command, input: &[u8]) -> std::process::Output {
    let mut stdout = tempfile::tempfile().unwrap();
    let mut stderr = tempfile::tempfile().unwrap();
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(stdout.try_clone().unwrap())
        .stderr(stderr.try_clone().unwrap())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let status = wait(&mut child, Duration::from_secs(25));
    fn contents(file: &mut std::fs::File) -> Vec<u8> {
        file.rewind().unwrap();
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        bytes
    }
    std::process::Output {
        status,
        stdout: contents(&mut stdout),
        stderr: contents(&mut stderr),
    }
}

fn python_executable() -> &'static str {
    static PYTHON: OnceLock<String> = OnceLock::new();
    PYTHON.get_or_init(|| {
        let python = if cfg!(windows) { "python" } else { "python3" };
        let output = run_output(
            Command::new(python).args(["-c", "import sys; print(sys.executable)"]),
            b"",
        );
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    })
}

struct Fixture {
    root: tempfile::TempDir,
    #[cfg(windows)]
    _slot: std::sync::MutexGuard<'static, ()>,
}

#[cfg(windows)]
fn fixture_slot() -> std::sync::MutexGuard<'static, ()> {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    };
    // Each fixture starts an adapter and two Python processes. Bound parallel
    // launches so Windows process startup doesn't exhaust the MCP test deadlines.
    static SLOTS: [Mutex<()>; 4] = [const { Mutex::new(()) }; 4];
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    SLOTS[NEXT.fetch_add(1, Ordering::Relaxed) % SLOTS.len()]
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Fixture {
    fn new() -> Self {
        #[cfg(windows)]
        let slot = fixture_slot();
        let root = tempfile::tempdir().unwrap();
        let python = python_executable();
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/native_mcp.py"),
            root.path().join("native_mcp.py"),
        )
        .unwrap();
        let config = json!({"mcpServers":{"cua_repl":{
            "command":if cfg!(windows){"python"}else{"python3"},
            "args":["native_mcp.py"],"cwd":root.path(),
            "startup_timeout_ms":5000,
            "env":{
                "CUA_REPL_NODE_REPL_PATH":python,
                "BRIDGE_NATIVE_FIXTURE_ROOT":root.path(),
                "BRIDGE_NATIVE_FIXTURE_LITERAL":"host-owned",
                "DISPLAY":":synthetic",
                "XAUTHORITY":"/synthetic/Xauthority",
                "WAYLAND_DISPLAY":"wayland-synthetic",
                "XDG_RUNTIME_DIR":"/synthetic/runtime",
                "DBUS_SESSION_BUS_ADDRESS":"unix:path=/synthetic/bus",
                "CUA_REPL_ENABLED_SURFACES":"browser,computer",
                "NODE_REPL_TRUSTED_SERVICES":json!({
                    "browser":"@oai/browser-desktop/service",
                    "sky":"@oai/sky/service"
                }).to_string(),
                "NODE_REPL_AUTH_TOKEN":"fixture-value"
            },
            "env_vars":[
                "BRIDGE_NATIVE_FIXTURE_FORWARDED",
                {"name":"BRIDGE_NATIVE_FIXTURE_LOCAL_FORWARDED","source":"local"},
                "BRIDGE_NATIVE_FIXTURE_HOLD_ON_EOF",
                "BRIDGE_NATIVE_FIXTURE_HANG_INITIALIZE",
                "BRIDGE_NATIVE_FIXTURE_HANG_CATALOG",
                "BRIDGE_NATIVE_FIXTURE_HANG_CLEANUP",
                "BRIDGE_NATIVE_FIXTURE_HANG_JS",
                "BRIDGE_NATIVE_FIXTURE_JS_ERROR",
                "BRIDGE_NATIVE_FIXTURE_PAGINATE_CATALOG",
                "BRIDGE_NATIVE_FIXTURE_LOOP_CATALOG",
                "BRIDGE_NATIVE_FIXTURE_IMAGE_RESULT",
                "BRIDGE_NATIVE_FIXTURE_PROTOCOL",
                "BRIDGE_NATIVE_FIXTURE_END_ERROR",
                "NODE_REPL_AUTH_TOKEN"
            ],
            "enabled_tools":["js","js_reset","turn_ended"],
            "disabled_tools":["js_reset"]
        }}});
        std::fs::write(root.path().join("config.json"), config.to_string()).unwrap();
        Self {
            root,
            #[cfg(windows)]
            _slot: slot,
        }
    }

    fn command(&self) -> Command {
        self.command_for("computer")
    }

    fn command_for(&self, surface: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_codex-browser-bridge"));
        command
            .args(["--surface", surface, "--native-config"])
            .arg(self.root.path().join("config.json"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        command
    }

    fn assert_processes_exited(&self) {
        let pids: Vec<u32> =
            serde_json::from_slice(&std::fs::read(self.root.path().join("pids.json")).unwrap())
                .unwrap();
        let end = Instant::now() + Duration::from_secs(3);
        while pids.iter().any(|pid| process_alive(*pid)) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            pids.iter().all(|pid| !process_alive(*pid)),
            "native process tree survived"
        );
    }

    fn frames(&self) -> Vec<Value> {
        std::fs::read_to_string(self.root.path().join("frames.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[cfg(unix)]
    fn wait_for_frame(&self, predicate: impl Fn(&Value) -> bool) -> Value {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(frame) = self.frames().into_iter().find(&predicate) {
                return frame;
            }
            assert!(
                Instant::now() < end,
                "native fixture did not receive request"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::write(self.root.path().join("release"), b"");
        if let Ok(bytes) = std::fs::read(self.root.path().join("pids.json")) {
            if let Ok(pids) = serde_json::from_slice::<Vec<u32>>(&bytes) {
                let end = Instant::now() + Duration::from_secs(3);
                while pids.iter().any(|pid| process_alive(*pid)) && Instant::now() < end {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }
}

#[cfg(unix)]
const POSIX_SIGTERM: i32 = 15;

#[cfg(unix)]
extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    // A reparented zombie has exited and cannot perform input.
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    if stat
        .rsplit_once(')')
        .is_some_and(|(_, tail)| tail.trim_start().starts_with('Z'))
    {
        return false;
    }
    unsafe { kill(pid as i32, 0) == 0 }
}

#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    use windows::Win32::{
        Foundation::CloseHandle,
        System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    };
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut code = 0;
        let running = GetExitCodeProcess(handle, &mut code).is_ok() && code == 259;
        let _ = CloseHandle(handle);
        running
    }
}

fn wait(child: &mut std::process::Child, timeout: Duration) -> std::process::ExitStatus {
    let end = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() >= end {
            let _ = child.kill();
            let _ = child.wait();
            panic!("adapter did not exit within {timeout:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn native_mcp_eof_keeps_actual_context_and_terminates_the_owned_tree() {
    mcp_eof("computer", false);
}

#[test]
fn native_mcp_eof_terminates_descendants_after_launcher_exit() {
    mcp_eof("computer", true);
}

#[test]
fn native_browser_uses_node_repl_catalog_policy_and_cleanup() {
    mcp_eof("native-browser", true);
}

#[test]
fn native_browser_discovers_its_own_toml_launch_row() {
    let fixture = Fixture::new();
    let config_path = fixture.root.path().join("config.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(config_path).unwrap()).unwrap();
    let computer = &mut config["mcpServers"]["cua_repl"];
    let mut browser = computer.clone();
    browser["env"]
        .as_object_mut()
        .unwrap()
        .remove("CUA_REPL_NODE_REPL_PATH");
    computer["enabled"] = json!(false);
    let path = fixture.root.path().join("config.toml");
    let write_config = |servers: Value| {
        std::fs::write(
            &path,
            toml::to_string(&json!({"mcp_servers": servers})).unwrap(),
        )
        .unwrap();
    };
    let run = || {
        run_output(
            Command::new(env!("CARGO_BIN_EXE_codex-browser-bridge"))
                .args(["--surface", "native-browser", "--mode", "doctor"])
                .env("CODEX_HOME", fixture.root.path()),
            b"",
        )
    };
    write_config(json!({"cua_repl": computer}));
    let missing = run();
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr)
        .contains("native node_repl launch configuration unavailable"));
    assert!(!fixture.root.path().join("pids.json").exists());

    write_config(json!({"cua_repl": computer, "node_repl": browser}));
    let doctor = run();
    assert!(
        doctor.status.success(),
        "{}",
        String::from_utf8_lossy(&doctor.stderr)
    );
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_eq!(report["tools"], json!(["js", "turn_ended"]));
    assert_eq!(report["cleanup_confirmed"], true);
    fixture.assert_processes_exited();
}

fn mcp_eof(surface: &str, launcher_exits: bool) {
    let fixture = Fixture::new();
    if surface == "native-browser" {
        let path = fixture.root.path().join("config.json");
        let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let mut row = config["mcpServers"]["cua_repl"].clone();
        row["env"]
            .as_object_mut()
            .unwrap()
            .remove("CUA_REPL_NODE_REPL_PATH");
        config["mcpServers"]["cua_repl"]["enabled"] = json!(false);
        config["mcpServers"]["node_repl"] = row;
        std::fs::write(path, config.to_string()).unwrap();
    }
    let mut command = fixture.command_for(surface);
    let diagnostic = fixture.root.path().join("stderr.log");
    command
        .args(["--mode", "mcp"])
        .env("RUST_LOG", "codex_browser_bridge::native=debug")
        .env("NO_COLOR", "1")
        .env("BRIDGE_NATIVE_FIXTURE_FORWARDED", "forwarded-name")
        .env("BRIDGE_NATIVE_FIXTURE_LOCAL_FORWARDED", "forwarded-local")
        .env("BRIDGE_NATIVE_FIXTURE_AMBIENT", "must-not-reach-native")
        .env("BRIDGE_NATIVE_FIXTURE_LITERAL", "ambient")
        .env("NODE_REPL_AUTH_TOKEN", format!("synthetic-{}", 1))
        .stderr(Stdio::from(std::fs::File::create(&diagnostic).unwrap()));
    if !launcher_exits {
        command.env("BRIDGE_NATIVE_FIXTURE_HOLD_ON_EOF", "1");
    }
    let mut child = command.spawn().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if tx
                .send(serde_json::from_str::<Value>(&line.unwrap()).unwrap())
                .is_err()
            {
                break;
            }
        }
    });
    let mut input = child.stdin.take().unwrap();
    let mut send = |row: Value| {
        writeln!(input, "{row}").unwrap();
        input.flush().unwrap();
    };
    send(
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-03-26","capabilities":{},
            "clientInfo":{"name":"synthetic-host","version":"1"}
        }}),
    );
    assert_eq!(rx.recv_timeout(Duration::from_secs(3)).unwrap()["id"], 1);
    send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    let meta = json!({"sessionId":"external-session","threadId":"external-thread",
        "x-codex-turn-metadata":{"session_id":"actual-session","turn_id":"actual-turn"},
        "callId":"external-call","progressToken":"external-progress","opaque":{"keep":true}});
    send(json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
        "params":{"name":"js","arguments":{"code":"synthetic"},"_meta":meta}}));
    assert_eq!(rx.recv_timeout(Duration::from_secs(3)).unwrap()["id"], 2);
    send(json!({"jsonrpc":"2.0","id":3,"method":"tools/list","params":{}}));
    let catalog = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(catalog["id"], 3);
    assert_eq!(
        catalog["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["js", "turn_ended"]
    );
    drop(input);
    assert!(wait(&mut child, Duration::from_secs(12)).success());
    reader.join().unwrap();
    fixture.assert_processes_exited();
    assert!(
        fixture.root.path().join("stdin-eof").exists(),
        "native stdin never received EOF"
    );
    let diagnostic = std::fs::read_to_string(diagnostic).unwrap();
    assert!(
        diagnostic.contains(if launcher_exits {
            "graceful=true"
        } else {
            "graceful=false"
        }),
        "launcher exit was not observed before terminating its descendant: {diagnostic}"
    );
    let frames = fixture.frames();
    let cleanup = frames.last().unwrap();
    assert_eq!(cleanup["params"]["name"], "turn_ended");
    assert_eq!(
        cleanup["params"]["_meta"]["x-codex-turn-metadata"],
        meta["x-codex-turn-metadata"]
    );
    assert_eq!(cleanup["params"]["_meta"]["opaque"], meta["opaque"]);
    assert!(cleanup["params"]["_meta"].get("progressToken").is_none());
    assert_ne!(cleanup["params"]["_meta"]["callId"], meta["callId"]);
    assert_eq!(
        cleanup["params"]["arguments"]["session_id"],
        "actual-session"
    );
    assert_eq!(cleanup["params"]["arguments"]["turn_id"], "actual-turn");
    assert_eq!(
        std::fs::read_to_string(fixture.root.path().join("cwd.txt")).unwrap(),
        fixture.root.path().to_string_lossy()
    );
    let environment: Value = serde_json::from_slice(
        &std::fs::read(fixture.root.path().join("environment.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        environment["BRIDGE_NATIVE_FIXTURE_FORWARDED"],
        "forwarded-name"
    );
    assert_eq!(
        environment["BRIDGE_NATIVE_FIXTURE_LOCAL_FORWARDED"],
        "forwarded-local"
    );
    assert_eq!(environment["BRIDGE_NATIVE_FIXTURE_LITERAL"], "host-owned");
    assert_eq!(environment["DISPLAY"], ":synthetic");
    assert_eq!(environment["XAUTHORITY"], "/synthetic/Xauthority");
    assert_eq!(environment["WAYLAND_DISPLAY"], "wayland-synthetic");
    assert_eq!(environment["XDG_RUNTIME_DIR"], "/synthetic/runtime");
    assert_eq!(
        environment["DBUS_SESSION_BUS_ADDRESS"],
        "unix:path=/synthetic/bus"
    );
    assert_eq!(environment["CUA_REPL_ENABLED_SURFACES"], "browser,computer");
    assert_eq!(
        environment["NODE_REPL_TRUSTED_SERVICES"],
        json!({
            "browser":"@oai/browser-desktop/service",
            "sky":"@oai/sky/service"
        })
        .to_string()
    );
    assert_eq!(environment["BRIDGE_NATIVE_FIXTURE_AMBIENT"], Value::Null);
    assert_eq!(environment["NODE_REPL_AUTH_TOKEN"], Value::Null);
    assert!(environment["PATH"]
        .as_str()
        .is_some_and(|value| !value.is_empty()));
    if cfg!(windows) {
        assert!(environment["PATHEXT"]
            .as_str()
            .is_some_and(|value| !value.is_empty()));
        assert!(environment["SYSTEMROOT"]
            .as_str()
            .is_some_and(|value| !value.is_empty()));
    }
}

#[test]
fn native_doctor_catalog_timeout_exits_and_terminates_the_owned_tree() {
    let fixture = Fixture::new();
    let log = fixture.root.path().join("catalog-timeout.stderr");
    let mut child = fixture
        .command()
        .args(["--mode", "doctor"])
        .env("BRIDGE_NATIVE_FIXTURE_HANG_CATALOG", "1")
        .stderr(Stdio::from(std::fs::File::create(&log).unwrap()))
        .spawn()
        .unwrap();
    assert!(!wait(&mut child, Duration::from_secs(25)).success());
    fixture.assert_processes_exited();
    assert!(fixture
        .frames()
        .iter()
        .any(|frame| frame["method"] == "tools/list"));
    let diagnostic = std::fs::read_to_string(log).unwrap();
    assert!(
        diagnostic.contains("native catalog pagination timed out"),
        "{diagnostic}"
    );
}

#[test]
fn native_doctor_rejects_repeated_catalog_cursor_and_cleans_up() {
    let fixture = Fixture::new();
    let output = run_output(
        fixture
            .command()
            .args(["--mode", "doctor"])
            .env("BRIDGE_NATIVE_FIXTURE_LOOP_CATALOG", "1"),
        b"",
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("repeated pagination cursor"), "{stderr}");
    fixture.assert_processes_exited();
}

#[test]
fn native_cli_tools_rejects_repeated_catalog_cursor_and_cleans_up() {
    let fixture = Fixture::new();
    let output = run_output(
        fixture
            .command()
            .arg("tools")
            .env("BRIDGE_NATIVE_FIXTURE_LOOP_CATALOG", "1"),
        b"",
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("repeated pagination cursor"), "{stderr}");
    fixture.assert_processes_exited();
}

#[test]
fn native_cli_rejects_disabled_tool_without_forwarding_it() {
    let fixture = Fixture::new();
    let output = run_output(fixture.command().args(["call", "js_reset", "{}"]), b"");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("disabled by launch configuration"),
        "{stderr}"
    );
    assert!(
        fixture
            .frames()
            .iter()
            .all(|frame| frame["method"] != "tools/call"),
        "disabled tool reached the native service"
    );
    fixture.assert_processes_exited();
}

#[test]
fn native_cli_skips_a_disabled_turn_ended_cleanup_call() {
    let fixture = Fixture::new();
    let config_path = fixture.root.path().join("config.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    let row = &mut config["mcpServers"]["cua_repl"];
    row["enabled_tools"] = json!(["js"]);
    row["disabled_tools"] = json!([]);
    std::fs::write(&config_path, config.to_string()).unwrap();

    let output = run_output(
        fixture
            .command()
            .args(["call", "js", r#"{"code":"synthetic response"}"#]),
        b"",
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        fixture.frames().iter().all(|frame| {
            frame["method"] != "tools/call" || frame["params"]["name"] != "turn_ended"
        }),
        "disabled turn_ended cleanup was sent to the native service"
    );
    fixture.assert_processes_exited();
}

#[test]
fn native_cli_image_dir_writes_native_image_bytes() {
    let fixture = Fixture::new();
    let image_dir = fixture.root.path().join("images");
    let output = run_output(
        fixture
            .command()
            .args(["--image-dir"])
            .arg(&image_dir)
            .args(["call", "js", r#"{"code":"synthetic image"}"#])
            .env("BRIDGE_NATIVE_FIXTURE_IMAGE_RESULT", "1"),
        b"",
    );
    assert!(output.status.success());
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["content"][0]["data"], "aGVsbG8=");
    let artifact = &result["bridge_artifacts"][0];
    assert_eq!(artifact["mimeType"], "image/png");
    assert_eq!(artifact["_meta"]["screenshotId"], "synthetic-image");
    let path = Path::new(artifact["path"].as_str().unwrap());
    assert_eq!(std::fs::read(path).unwrap(), b"hello");
    fixture.assert_processes_exited();
}

#[test]
fn native_cli_batch_preserves_structured_rpc_errors_and_stops() {
    let fixture = Fixture::new();
    let output = run_output(
        fixture.command().arg("batch"),
        b"{\"name\":\"js\"}\n{\"name\":\"js\",\"arguments\":{\"code\":\"fixture/rpc-error\"}}\n",
    );
    assert!(!output.status.success());
    let frames = fixture.frames();
    let calls: Vec<_> = frames
        .iter()
        .filter(|row| row["method"] == "tools/call")
        .collect();
    assert_eq!(calls.len(), 3);
    let rows: Vec<Value> = serde_json::Deserializer::from_slice(&output.stdout)
        .into_iter()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["content"][0]["text"], "synthetic response");
    assert_eq!(
        rows[1],
        json!({
            "jsonrpc":"2.0", "id": calls[1]["id"], "_meta":{"nativeError":true}, "error":{
            "code": -32603, "message": "synthetic\nRPC error",
            "data": {"native": ["line 1\n\tline 2", {"keep": true}]}
            }
        })
    );
    assert_eq!(calls[2]["params"]["name"], "turn_ended");
    assert_eq!(calls[2]["params"]["arguments"]["hook_event_name"], "Stop");
    fixture.assert_processes_exited();
}

#[test]
fn native_batch_accepts_initial_bom_and_stops_on_idle_input_error() {
    let fixture = Fixture::new();
    let output = run_output(
        fixture.command().arg("batch"),
        b"\xef\xbb\xbf{\"name\":\"js\"}\n\xef\xbb\xbf{}\n",
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalid batch JSON at line 2"));
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["content"][0]["text"], "synthetic response");
    let frames = fixture.frames();
    assert_eq!(
        frames.last().unwrap()["params"]["arguments"]["hook_event_name"],
        "Stop"
    );
    assert!(!frames
        .iter()
        .any(|row| row["method"] == "notifications/cancelled"));
    fixture.assert_processes_exited();
}

#[cfg(windows)]
#[test]
fn hidden_worker_has_its_own_console_and_bridge_handles_ctrl_break() {
    use std::os::windows::process::CommandExt;
    use windows::Win32::System::Threading::CREATE_NO_WINDOW;
    let fixture = Fixture::new();
    let root = fixture.root.path();
    // Run the sender in a private hidden console. CTRL_BREAK is addressed only
    // to its bridge process group, never to the test runner or its terminal.
    std::fs::write(root.join("native_mcp.py"), r#"
import ctypes, json, os, sys
pids = (ctypes.c_uint32 * 32)()
count = ctypes.windll.kernel32.GetConsoleProcessList(pids, len(pids))
private = count == 1 and pids[0] == os.getpid()
for line in sys.stdin:
    row = json.loads(line)
    with open('frames.jsonl', 'a') as log:
        log.write(line)
    if 'id' in row:
        result = {'protocolVersion':'2025-06-18'} if row['method'] == 'initialize' else {'privateConsole':private}
        print(json.dumps({'id':row['id'], 'result':result}), flush=True)
"#).unwrap();
    let driver = r#"
import json, signal, subprocess, sys
with subprocess.Popen(sys.argv[1:], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
                      creationflags=subprocess.CREATE_NEW_PROCESS_GROUP) as bridge:
    try:
        bridge.stdin.write('{"name":"js"}\n')
        bridge.stdin.flush()
        assert json.loads(bridge.stdout.readline())['privateConsole']
        bridge.send_signal(signal.CTRL_BREAK_EVENT)
        assert bridge.wait(timeout=12) == 1
    finally:
        if bridge.poll() is None:
            bridge.kill()
"#;
    let mut command = Command::new(python_executable());
    command
        .creation_flags(CREATE_NO_WINDOW.0)
        .args([
            "-c",
            driver,
            env!("CARGO_BIN_EXE_codex-browser-bridge"),
            "--surface",
            "computer",
            "--native-config",
        ])
        .arg(root.join("config.json"))
        .arg("batch");
    let output = run_output(&mut command, b"");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fixture.frames().last().unwrap()["params"]["arguments"]["hook_event_name"],
        "Interrupt"
    );
}

#[test]
fn native_cli_reports_untested_protocol_versions_without_refusing_them() {
    // `true` marks a version inside the tested set; unknown non-empty
    // versions continue with a warning, malformed ones are still refused.
    for (version, tested, accepted) in [
        ("2024-11-05", true, true),
        ("2025-03-26", true, true),
        ("2025-06-18", true, true),
        ("2025-11-25", true, true),
        ("2026-07-28", false, true),
        ("2099-01-01", false, true),
        ("", false, false),
        (" ", false, false),
        ("\t", false, false),
        ("<missing>", false, false),
    ] {
        let fixture = Fixture::new();
        let output = run_output(
            fixture
                .command()
                .args(["--mode", "doctor"])
                .env("BRIDGE_NATIVE_FIXTURE_PROTOCOL", version),
            b"",
        );
        assert_eq!(
            output.status.success(),
            accepted,
            "{version}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let frames = fixture.frames();
        assert_eq!(
            frames
                .iter()
                .any(|frame| frame["method"] == "notifications/initialized"),
            accepted
        );
        assert_eq!(
            frames.iter().any(|frame| frame["method"] == "tools/list"),
            accepted
        );
        assert_eq!(
            frames[0]["params"]["capabilities"]["elicitation"],
            json!({"form":{}})
        );
        if accepted {
            let report: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(report["protocol_untested"], !tested, "{version}: {report}");
            assert_eq!(
                report["warnings"]
                    .as_array()
                    .is_some_and(|warnings| warnings.iter().any(|warning| warning
                        .as_str()
                        .is_some_and(|warning| warning.contains("outside the tested set")))),
                !tested,
                "{version}: {report}"
            );
        }
        fixture.assert_processes_exited();
    }
}

#[test]
fn native_cli_batch_confirms_explicit_turn_end_and_rotates_the_next_turn() {
    let fixture = Fixture::new();
    let output = run_output(fixture
        .command()
        .arg("batch"), b"{\"name\":\"js\",\"arguments\":{\"code\":\"1\"}}\n{\"name\":\"turn_ended\",\"arguments\":{}}\n{\"name\":\"js\",\"arguments\":{\"code\":\"2\"}}\n");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let frames = fixture.frames();
    let calls: Vec<_> = frames
        .iter()
        .filter(|frame| frame["method"] == "tools/call")
        .collect();
    assert_eq!(calls.len(), 4);
    let first = &calls[0]["params"]["_meta"]["x-codex-turn-metadata"];
    let second = &calls[2]["params"]["_meta"]["x-codex-turn-metadata"];
    assert_eq!(first["session_id"], second["session_id"]);
    assert_ne!(first["turn_id"], second["turn_id"]);
    assert_eq!(
        calls[3]["params"]["arguments"]["turn_id"],
        second["turn_id"]
    );
    fixture.assert_processes_exited();
}

#[test]
fn native_cli_does_not_replay_a_timed_out_explicit_turn_end() {
    let fixture = Fixture::new();
    let path = fixture.root.path().join("config.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    config["mcpServers"]["cua_repl"]["tool_timeout_sec"] = json!(0.1);
    std::fs::write(&path, config.to_string()).unwrap();
    let output = run_output(fixture
        .command()
        .arg("batch")
        .env("BRIDGE_NATIVE_FIXTURE_HANG_CLEANUP", "1"), b"{\"name\":\"js\",\"arguments\":{\"code\":\"1\"}}\n{\"name\":\"turn_ended\",\"arguments\":{}}\n");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("turn_ended outcome unknown and not replayed"));
    let frames = fixture.frames();
    assert_eq!(
        frames
            .iter()
            .filter(|frame| frame["params"]["name"] == "turn_ended")
            .count(),
        1
    );
    assert!(frames
        .iter()
        .any(|frame| frame["method"] == "notifications/cancelled"));
    fixture.assert_processes_exited();
}

#[test]
fn native_cli_retains_rejected_explicit_turns_for_exit_cleanup() {
    for mode in ["rpc", "tool"] {
        let fixture = Fixture::new();
        let output = run_output(fixture
            .command()
            .arg("batch")
            .env("BRIDGE_NATIVE_FIXTURE_END_ERROR", mode), b"{\"name\":\"js\",\"arguments\":{\"code\":\"1\"}}\n{\"name\":\"turn_ended\",\"arguments\":{}}\n");
        assert!(!output.status.success());
        let frames = fixture.frames();
        let endings: Vec<_> = frames
            .iter()
            .filter(|frame| frame["params"]["name"] == "turn_ended")
            .collect();
        assert_eq!(endings.len(), 2);
        assert_eq!(
            endings[0]["params"]["arguments"]["turn_id"],
            endings[1]["params"]["arguments"]["turn_id"]
        );
        let rows: Vec<Value> = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows.len(), 2);
        if mode == "rpc" {
            assert_eq!(rows[1]["error"]["data"], json!({"keep":true}));
        } else {
            assert_eq!(rows[1]["isError"], true);
        }
        fixture.assert_processes_exited();
    }
}

#[test]
fn native_cli_batch_image_dir_writes_native_image_bytes() {
    let fixture = Fixture::new();
    let image_dir = fixture.root.path().join("batch-images");
    let output = run_output(
        fixture
            .command()
            .args(["--image-dir"])
            .arg(&image_dir)
            .arg("batch")
            .env("BRIDGE_NATIVE_FIXTURE_IMAGE_RESULT", "1"),
        b"{\"name\":\"js\",\"arguments\":{\"code\":\"synthetic image\"}}\n",
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let results = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(results.len(), 1);
    let result = &results[0];
    assert_eq!(result["content"][0]["data"], "aGVsbG8=");
    let artifact = &result["bridge_artifacts"][0];
    assert_eq!(artifact["content_index"], 0);
    assert_eq!(artifact["mimeType"], "image/png");
    assert_eq!(artifact["_meta"]["screenshotId"], "synthetic-image");
    let path = Path::new(artifact["path"].as_str().unwrap());
    assert_eq!(std::fs::read(path).unwrap(), b"hello");
    fixture.assert_processes_exited();
}

#[test]
fn native_ca_environment_paths_are_absolute_and_non_inheritable_values_are_scrubbed() {
    let fixture = Fixture::new();
    let output = run_output(
        fixture
            .command()
            .args(["--mode", "doctor"])
            .current_dir(fixture.root.path())
            .env("SSL_CERT_FILE", "relative-ca.pem"),
        b"",
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let environment: Value = serde_json::from_slice(
        &std::fs::read(fixture.root.path().join("environment.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        environment["SSL_CERT_FILE"],
        fixture
            .root
            .path()
            .join("relative-ca.pem")
            .to_string_lossy()
            .as_ref()
    );
    assert_eq!(environment["NODE_REPL_AUTH_TOKEN"], Value::Null);
    fixture.assert_processes_exited();
}

#[test]
fn native_cli_and_doctor_apply_host_catalog_filters() {
    let fixture = Fixture::new();
    let tools = run_output(
        fixture
            .command()
            .arg("tools")
            .env("BRIDGE_NATIVE_FIXTURE_PAGINATE_CATALOG", "1"),
        b"",
    );
    assert!(tools.status.success());
    let tools: Value = serde_json::from_slice(&tools.stdout).unwrap();
    assert_eq!(
        tools
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["js", "turn_ended"]
    );
    assert!(fixture
        .frames()
        .iter()
        .any(|frame| { frame["method"] == "tools/list" && frame["params"]["cursor"] == "page-2" }));

    let before_doctor = fixture.frames().len();
    let doctor = run_output(
        fixture
            .command()
            .args(["--mode", "doctor"])
            .env("BRIDGE_NATIVE_FIXTURE_PAGINATE_CATALOG", "1"),
        b"",
    );
    assert!(doctor.status.success());
    let doctor: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_eq!(doctor["tools"], json!(["js", "turn_ended"]));
    assert!(fixture
        .frames()
        .into_iter()
        .skip(before_doctor)
        .any(|frame| { frame["method"] == "tools/list" && frame["params"]["cursor"] == "page-2" }));
    fixture.assert_processes_exited();
    let initialize_versions = fixture
        .frames()
        .into_iter()
        .filter(|frame| frame["method"] == "initialize")
        .map(|frame| frame["params"]["protocolVersion"].clone())
        .collect::<Vec<_>>();
    assert_eq!(
        initialize_versions,
        [json!("2025-06-18"), json!("2025-06-18")]
    );
}

#[test]
fn native_cli_reports_both_tool_error_and_unconfirmed_cleanup() {
    let fixture = Fixture::new();
    let log = fixture.root.path().join("stderr.log");
    let mut child = fixture
        .command()
        .args(["call", "js", r#"{"code":"synthetic error"}"#])
        .env("BRIDGE_NATIVE_FIXTURE_JS_ERROR", "1")
        .env("BRIDGE_NATIVE_FIXTURE_HANG_CLEANUP", "1")
        .stderr(Stdio::from(std::fs::File::create(&log).unwrap()))
        .spawn()
        .unwrap();
    assert!(!wait(&mut child, Duration::from_secs(24)).success());
    fixture.assert_processes_exited();
    let diagnostic = std::fs::read_to_string(log).unwrap();
    assert!(diagnostic.contains("native tool failed"), "{diagnostic}");
    assert!(
        diagnostic.contains("native cleanup was not confirmed"),
        "{diagnostic}"
    );
}

#[cfg(unix)]
#[test]
fn native_cli_sigterm_cancels_active_call_before_interrupt_cleanup() {
    let fixture = Fixture::new();
    let mut child = fixture
        .command()
        .args(["call", "js", r#"{"code":"synthetic pending input"}"#])
        .env("BRIDGE_NATIVE_FIXTURE_HANG_JS", "1")
        .spawn()
        .unwrap();
    let call = fixture
        .wait_for_frame(|row| row["method"] == "tools/call" && row["params"]["name"] == "js");
    assert_eq!(unsafe { kill(child.id() as i32, POSIX_SIGTERM) }, 0);
    assert!(!wait(&mut child, Duration::from_secs(15)).success());
    fixture.assert_processes_exited();
    let frames = fixture.frames();
    let cancel_index = frames
        .iter()
        .position(|row| row["method"] == "notifications/cancelled")
        .expect("matching cancellation missing");
    assert_eq!(frames[cancel_index]["params"]["requestId"], call["id"]);
    let cleanup = &frames[cancel_index + 1];
    assert_eq!(cleanup["params"]["name"], "turn_ended");
    assert_eq!(
        cleanup["params"]["arguments"]["hook_event_name"],
        "Interrupt"
    );
    assert_eq!(
        cleanup["params"]["_meta"]["x-codex-turn-metadata"],
        call["params"]["_meta"]["x-codex-turn-metadata"]
    );
    assert_ne!(
        cleanup["params"]["_meta"]["callId"],
        call["params"]["_meta"]["callId"]
    );
    assert_eq!(
        frames
            .iter()
            .filter(|row| row["method"] == "tools/call" && row["params"]["name"] == "js")
            .count(),
        1,
        "interrupted input was replayed"
    );
}

#[test]
fn native_rejects_browser_options_and_mode_command_conflicts_before_startup() {
    let fixture = Fixture::new();
    for arguments in [
        vec!["--mode", "doctor", "tools"],
        vec!["--pipe", "unused"],
        vec!["--profile", "full"],
        vec!["--browser-family", "chrome"],
        vec!["--max-text-bytes", "1234"],
        vec!["--max-output-bytes", "16384"],
        vec!["--network-policy", "{}"],
        vec!["--finalize", "call", "js", "{}"],
        vec!["--session-file", "session.json", "call", "js", "{}"],
        vec!["--keep-turn", "call", "js", "{}"],
        vec!["--upload-base", ".", "--mode", "discover"],
        vec!["--browser-instance", "inst-1", "--mode", "discover"],
        vec!["--max-image-bytes", "2048", "--mode", "discover"],
        vec!["--image-dir", "captures", "--mode", "mcp"],
        vec!["--image-dir", "captures", "--mode", "doctor"],
        vec!["--image-dir", "captures", "tools"],
        vec!["--omit-inline-images", "call", "js", "{}"],
    ] {
        let output = run_output(fixture.command().args(arguments), b"");
        assert!(!output.status.success());
        assert!(!fixture.root.path().join("pids.json").exists());
    }
}

#[test]
fn malformed_codex_config_toml_redacts_source_line() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("config.toml"),
        "secret_token = \"private-secret-value\"\n[broken\n",
    )
    .unwrap();
    let output = run_output(
        Command::new(env!("CARGO_BIN_EXE_codex-browser-bridge"))
            .args(["--surface", "native-browser", "--mode", "discover"])
            .env("CODEX_HOME", dir.path()),
        b"",
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("invalid Codex configuration TOML at line"),
        "{stderr}"
    );
    assert!(!stderr.contains("private-secret-value"), "{stderr}");
    assert!(!stderr.contains("[broken"), "{stderr}");
}

#[test]
fn native_cli_rejects_invalid_local_arguments_before_worker_start() {
    let mut started = Vec::new();
    for (name, arguments, expected) in [
        (" ", "{}", "native call requires a nonempty tool name"),
        ("js", "{", "invalid arguments JSON"),
        ("js", "[]", "arguments must be a JSON object"),
    ] {
        let fixture = Fixture::new();
        let output = run_output(fixture.command().args(["call", name, arguments]), b"");
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains(expected));
        if fixture.root.path().join("pids.json").exists() {
            fixture.assert_processes_exited();
            started.push(expected);
        }
    }
    assert!(
        started.is_empty(),
        "started a worker for invalid input: {started:?}"
    );
}

#[test]
fn native_cli_default_arguments_still_run() {
    let fixture = Fixture::new();
    let output = run_output(fixture.command().args(["call", "js"]), b"");
    assert!(output.status.success());
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["content"][0]["text"], "synthetic response");
    let calls: Vec<_> = fixture
        .frames()
        .into_iter()
        .filter(|row| row["method"] == "tools/call")
        .collect();
    assert_eq!(calls[0]["params"]["arguments"], json!({}));
    fixture.assert_processes_exited();
}

#[test]
fn discovery_requires_a_home_or_explicit_config() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("profile");
    let config_dir = profile.join(".codex");
    std::fs::create_dir_all(&config_dir).unwrap();
    let row = "[mcp_servers.node_repl]\ncommand='worker'\n";
    std::fs::write(config_dir.join("config.toml"), row).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_codex-browser-bridge"));
    command
        .args(["--mode", "discover"])
        .current_dir(&profile)
        .env_remove("HOME")
        .env_remove("USERPROFILE");
    for codex_home in [Some(""), Some(" \t"), None] {
        if let Some(value) = codex_home {
            command.env("CODEX_HOME", value);
        } else {
            command.env_remove("CODEX_HOME");
        }
        let output = run_output(&mut command, b"");
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("cannot locate Codex home"));
    }
    let read_source = |command: &mut Command| {
        let output = run_output(command, b"");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["config_source"]["path"].clone()
    };
    assert_eq!(
        read_source(command.env("CODEX_HOME", ".codex")),
        json!(config_dir.join("config.toml"))
    );
    command.env("CODEX_HOME", " ").env("HOME", &profile);
    #[cfg(unix)]
    command.env("USERPROFILE", dir.path());
    #[cfg(windows)]
    command.env("USERPROFILE", " ");
    assert_eq!(
        read_source(&mut command),
        json!(config_dir.join("config.toml"))
    );
    #[cfg(windows)]
    assert_eq!(
        read_source(command.env("USERPROFILE", &profile).env("HOME", dir.path())),
        json!(config_dir.join("config.toml"))
    );
    let explicit = dir.path().join("explicit.json");
    std::fs::write(
        &explicit,
        r#"{"mcpServers":{"node_repl":{"command":"worker"}}}"#,
    )
    .unwrap();
    assert_eq!(
        read_source(
            command
                .env_remove("HOME")
                .env_remove("USERPROFILE")
                .arg("--native-config")
                .arg(&explicit)
        ),
        json!(explicit)
    );
}

#[test]
fn toml_discovery_rejects_nonfinite_timeouts() {
    let dir = tempfile::tempdir().unwrap();
    for field in ["startup_timeout_sec", "tool_timeout_sec"] {
        for value in ["nan", "inf", "-inf"] {
            std::fs::write(
                dir.path().join("config.toml"),
                format!("[mcp_servers.node_repl]\ncommand='worker'\n{field}={value}\n"),
            )
            .unwrap();
            let output = run_output(
                Command::new(env!("CARGO_BIN_EXE_codex-browser-bridge"))
                    .args(["--mode", "discover"])
                    .env("CODEX_HOME", dir.path()),
                b"",
            );
            assert!(!output.status.success());
            assert!(String::from_utf8_lossy(&output.stderr).contains(field));
        }
    }
}

#[test]
fn native_surfaces_ignore_invalid_browser_toml_in_cwd() {
    let fixture = Fixture::new();
    std::fs::write(
        fixture.root.path().join(".codex-browser-bridge.toml"),
        "not_valid_toml = [\n",
    )
    .unwrap();
    let output = run_output(
        fixture
            .command()
            .current_dir(fixture.root.path())
            .args(["--mode", "discover"]),
        b"",
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn removed_legacy_cli_mode_and_browser_surface_are_rejected_before_discovery() {
    let empty_home = tempfile::tempdir().unwrap();
    for args in [
        vec!["--surface", "native-browser", "--mode", "cli"],
        vec!["--surface", "browser", "--mode", "discover"],
    ] {
        let out = run_output(
            Command::new(env!("CARGO_BIN_EXE_codex-browser-bridge"))
                .args(args)
                .env("CODEX_HOME", empty_home.path()),
            b"",
        );
        assert!(!out.status.success());
    }
}

#[test]
fn native_image_dir_conflict_error_identifies_the_required_command() {
    let fixture = Fixture::new();
    let output = run_output(
        fixture.command().args(["--image-dir", "captures", "tools"]),
        b"",
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--image-dir requires a native call or batch command"),
        "{stderr}"
    );
    assert!(!fixture.root.path().join("pids.json").exists());
}

#[test]
fn native_omit_inline_images_requires_an_image_directory() {
    let fixture = Fixture::new();
    let output = run_output(
        fixture
            .command()
            .args(["--omit-inline-images", "call", "js", "{}"]),
        b"",
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--omit-inline-images requires --image-dir"),
        "{stderr}"
    );
    assert!(!fixture.root.path().join("pids.json").exists());
}

#[cfg(windows)]
#[test]
fn native_launch_resolves_command_from_launch_row_path_and_preserves_pathext() {
    let fixture = Fixture::new();
    let config_path = fixture.root.path().join("config.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    let row = &mut config["mcpServers"]["cua_repl"];
    let python = row["env"]["CUA_REPL_NODE_REPL_PATH"]
        .as_str()
        .unwrap()
        .to_string();
    let wrapper = fixture.root.path().join("native-probe.cmd");
    std::fs::write(
        &wrapper,
        format!("@echo off\r\n\"{python}\" \"%~dp0native_mcp.py\" %*\r\n"),
    )
    .unwrap();
    row["command"] = json!("native-probe");
    row["env"]["PATH"] = json!(fixture.root.path());
    row["env"]["PATHEXT"] = json!(".SYNTHETIC;.CMD");
    std::fs::write(&config_path, config.to_string()).unwrap();

    let output = run_output(fixture.command().args(["--mode", "doctor"]), b"");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let environment: Value = serde_json::from_slice(
        &std::fs::read(fixture.root.path().join("environment.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        environment["PATH"],
        fixture.root.path().to_string_lossy().as_ref()
    );
    assert_eq!(environment["PATHEXT"], ".SYNTHETIC;.CMD");
    fixture.assert_processes_exited();
}

#[cfg(unix)]
#[test]
fn native_cli_sigterm_during_startup_terminates_tree_without_inventing_a_turn() {
    let fixture = Fixture::new();
    let mut child = fixture
        .command()
        .args(["tools"])
        .env("BRIDGE_NATIVE_FIXTURE_HANG_INITIALIZE", "1")
        .spawn()
        .unwrap();
    fixture.wait_for_frame(|row| row["method"] == "initialize");
    assert_eq!(unsafe { kill(child.id() as i32, POSIX_SIGTERM) }, 0);
    assert!(!wait(&mut child, Duration::from_secs(15)).success());
    fixture.assert_processes_exited();
    assert!(
        fixture
            .frames()
            .iter()
            .all(|row| row["method"] != "tools/call"),
        "startup interruption invented an executing turn"
    );
}

#[test]
fn native_batch_worker_exit_with_input_open_reaps_tree() {
    let fixture = Fixture::new();
    let mut child = fixture
        .command()
        .arg("batch")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut held_open = child.stdin.take().unwrap();
    writeln!(
        held_open,
        "{}",
        json!({"name":"js","arguments":{"code":"fixture/exit-after-reply"}})
    )
    .unwrap();
    assert!(!wait(&mut child, Duration::from_secs(7)).success());
    let output = child.wait_with_output().unwrap();
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["content"][0]["text"], "synthetic response");
    assert!(String::from_utf8_lossy(&output.stderr).contains("native service closed connection"));
    fixture.assert_processes_exited();
    drop(held_open);
}

#[test]
fn native_worker_exit_with_host_stdin_open_reaps_tree() {
    let fixture = Fixture::new();
    let mut child = fixture.command().spawn().unwrap();
    let mut held_open = child.stdin.take().unwrap();
    writeln!(held_open, "{}", json!({"id":1,"method":"fixture/exit"})).unwrap();
    assert!(!wait(&mut child, Duration::from_secs(5)).success());
    fixture.assert_processes_exited();
    drop(held_open);
}

#[test]
fn discovery_prefers_numeric_cache_versions_and_reports_provenance() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let cache = root.join("plugins/cache/openai-bundled");
    for plugin in ["unified-computer-use", "browser"] {
        for (i, v) in ["26.10", "26.9", "latest"].into_iter().enumerate() {
            let dir = cache.join(plugin).join(v);
            std::fs::create_dir_all(dir.join("scripts")).unwrap();
            let file = if plugin == "browser" {
                dir.join("scripts/browser-client.mjs")
            } else {
                dir.join(".mcp.json")
            };
            std::fs::copy(root.join("config.json"), &file).unwrap();
            std::fs::File::options()
                .write(true)
                .open(file)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000 + i as u64))
                .unwrap();
        }
    }
    let discover = |surface| {
        let out = run_output(
            Command::new(env!("CARGO_BIN_EXE_codex-browser-bridge"))
                .env("CODEX_HOME", root)
                .args(["--mode", "discover", "--surface", surface]),
            b"",
        );
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let report = discover("computer");
    let source = &report["config_source"];
    assert_eq!(source["kind"], "bundled_plugin_cache");
    assert_eq!(source["version"], "26.10");
    assert_eq!(
        Path::new(source["path"].as_str().unwrap()),
        cache.join("unified-computer-use/26.10/.mcp.json")
    );
    std::fs::write(
        root.join("config.toml"),
        "[mcp_servers.node_repl]\ncommand='node_repl'\n",
    )
    .unwrap();
    let browser = discover("native-browser");
    assert_eq!(
        browser["config_source"],
        json!({"kind":"codex_config_toml","path":root.join("config.toml")})
    );
    assert_eq!(browser["browser_plugins"]["browser"], "26.10");
}

#[test]
fn native_cli_batch_can_end_one_of_two_explicit_turns() {
    let fixture = Fixture::new();
    let inputs = [
        json!({"name":"js","_meta":{"x-codex-turn-metadata":{"session_id":"s","turn_id":"a"}}}),
        json!({"name":"js","_meta":{"x-codex-turn-metadata":{"session_id":"s","turn_id":"b"}}}),
        json!({"name":"turn_ended","arguments":{"session_id":"s","turn_id":"a"}}),
        json!({"name":"js"}),
    ];
    let batch = inputs
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    let output = run_output(fixture.command().arg("batch"), batch.as_bytes());
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let frames = fixture.frames();
    let calls: Vec<_> = frames
        .iter()
        .filter(|f| f["method"] == "tools/call")
        .map(|f| {
            (
                f["params"]["name"].as_str().unwrap(),
                f["params"]["_meta"]["x-codex-turn-metadata"]["turn_id"]
                    .as_str()
                    .unwrap(),
            )
        })
        .collect();
    assert_eq!(
        calls,
        [
            ("js", "a"),
            ("js", "b"),
            ("turn_ended", "a"),
            ("js", "b"),
            ("turn_ended", "b")
        ]
    );
    fixture.assert_processes_exited();
}

#[test]
fn native_cli_stalled_stdout_times_out_and_reaps_the_worker() {
    stalled_cli_stdout("fixture/large-result", "Interrupt");
}

#[test]
fn native_cli_stalled_rpc_error_output_times_out() {
    stalled_cli_stdout("fixture/large-error", "Stop");
}

fn stalled_cli_stdout(code: &str, expected_event: &str) {
    let fixture = Fixture::new();
    let mut child = fixture
        .command()
        .args(["call", "js", &json!({"code": code}).to_string()])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Keep the read end open without consuming it, as a stalled caller would.
    let held_stdout = child.stdout.take().unwrap();
    assert!(!wait(&mut child, Duration::from_secs(18)).success());
    let output = child.wait_with_output().unwrap();
    drop(held_stdout);
    assert!(String::from_utf8_lossy(&output.stderr).contains("CLI output write timed out"));
    let calls: Vec<_> = fixture
        .frames()
        .into_iter()
        .filter(|row| row["method"] == "tools/call")
        .collect();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["params"]["arguments"]["code"], code);
    assert_eq!(calls[1]["params"]["name"], "turn_ended");
    assert_eq!(
        calls[1]["params"]["arguments"]["hook_event_name"],
        expected_event
    );
    fixture.assert_processes_exited();
}

#[test]
fn native_cli_broken_stdout_runs_interrupt_cleanup_and_reaps_the_worker() {
    let fixture = Fixture::new();
    let log = fixture.root.path().join("stderr.log");
    let mut child = fixture
        .command()
        .arg("batch")
        .stderr(std::fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    drop(child.stdout.take().unwrap());
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"{\"name\":\"js\"}\n")
        .unwrap();
    let status = wait(&mut child, Duration::from_secs(15));
    let diagnostic = std::fs::read_to_string(log).unwrap();
    assert_eq!(status.code(), Some(1), "{diagnostic}");
    let frames = fixture.frames();
    let calls: Vec<_> = frames
        .iter()
        .filter(|row| row["method"] == "tools/call")
        .collect();
    assert_eq!(calls.len(), 2, "{diagnostic}");
    assert_eq!(calls[0]["params"]["name"], "js");
    assert_eq!(calls[1]["params"]["name"], "turn_ended");
    assert_eq!(
        calls[1]["params"]["arguments"]["hook_event_name"],
        "Interrupt"
    );
    assert_eq!(
        calls[0]["params"]["_meta"]["x-codex-turn-metadata"],
        calls[1]["params"]["_meta"]["x-codex-turn-metadata"]
    );
    fixture.assert_processes_exited();
}

#[test]
fn native_mcp_replies_to_forwarded_worker_ping_when_host_closes_stdin() {
    let fixture = Fixture::new();
    std::fs::write(
        fixture.root.path().join("native_mcp.py"),
        r#"
import json, pathlib, sys
print(json.dumps({"id":"probe","method":"ping"}), flush=True)
pathlib.Path("frames.jsonl").write_text(sys.stdin.read())
"#,
    )
    .unwrap();
    let mut child = fixture.command().spawn().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(BufReader::new(stdout).lines().next());
    });
    let line = rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&line).unwrap(),
        json!({"id":"probe","method":"ping"})
    );
    drop(child.stdin.take());
    assert!(wait(&mut child, Duration::from_secs(15)).success());
    assert_eq!(
        fixture.frames(),
        [json!({"jsonrpc":"2.0","id":"probe","result":{}})]
    );
}

#[test]
fn native_cli_malformed_is_error_exits_nonzero_and_interrupts_the_turn() {
    let fixture = Fixture::new();
    std::fs::write(
        fixture.root.path().join("native_mcp.py"),
        r#"
import json, sys
for line in sys.stdin:
    row = json.loads(line)
    with open("frames.jsonl", "a") as log:
        log.write(line)
    if "id" not in row:
        continue
    if row["method"] == "initialize":
        result = {"protocolVersion":"2025-06-18"}
    elif row["params"]["name"] == "js":
        result = {"isError":"true"}
    else:
        result = {}
    print(json.dumps({"id":row["id"],"result":result}), flush=True)
"#,
    )
    .unwrap();
    let output = run_output(fixture.command().args(["call", "js", "{}"]), b"");
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("isError must be a boolean"));
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!({"isError":"true"})
    );
    assert_eq!(
        fixture.frames().last().unwrap()["params"]["arguments"]["hook_event_name"],
        "Interrupt"
    );
}

#[test]
fn native_cli_tools_exits_cleanly_when_catalog_output_pipe_is_closed() {
    let fixture = Fixture::new();
    let (read, write) = std::io::pipe().unwrap();
    drop(read);
    let mut child = fixture
        .command()
        .arg("tools")
        .stdout(write)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    assert_eq!(wait(&mut child, Duration::from_secs(15)).code(), Some(1));
    assert!(fixture
        .frames()
        .iter()
        .any(|row| row["method"] == "tools/list"));
    assert!(fixture.root.path().join("stdin-eof").exists());
    fixture.assert_processes_exited();
}
