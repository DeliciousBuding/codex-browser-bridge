use super::{client::prepare_tool_result, launch::*, relay::*, transport::*};
use base64::{engine::general_purpose::STANDARD, Engine};
use proptest::{collection::vec, prelude::*};
use serde_json::{json, Value};
use std::{collections::BTreeMap, ffi::OsStr, future::Future, path::Path, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Clone, Copy, Debug)]
enum Step {
    Js(u8),
    End(u8, EndBy),
    Confirm(usize, u8),
    Skip(usize),
}

#[derive(Clone, Copy, Debug)]
enum EndBy {
    Full,
    Session,
    Turn,
    Latest,
    WithMeta,
    Conflict,
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    use EndBy::*;
    let by = prop_oneof![
        Just(Full),
        Just(Session),
        Just(Turn),
        Just(Latest),
        Just(WithMeta),
        Just(Conflict)
    ];
    vec(
        prop_oneof![
            4 => (0..12u8).prop_map(Step::Js),
            4 => (0..12u8, by).prop_map(|(k,b)| Step::End(k,b)),
            2 => (0..12usize, 0..5u8).prop_map(|(i,r)| Step::Confirm(i,r)),
            1 => (0..12usize).prop_map(Step::Skip),
        ],
        1..65,
    )
}

fn context(key: u8) -> Value {
    json!({"session_id":format!("s{}", key % 4), "turn_id":format!("t{}", key / 4)})
}

fn request_ids() -> impl Strategy<Value = Value> {
    prop_oneof![
        any::<i64>().prop_map(Value::from),
        any::<u64>().prop_map(Value::from),
        "[a-z]{0,8}".prop_map(Value::from),
        (-5..5i32).prop_map(Value::from),
        Just(Value::Null),
        Just(json!(0.5)),
    ]
}

fn file_name() -> impl Strategy<Value = String> {
    let byte = (1u8..128).prop_filter("valid filename byte", |b| {
        *b != b'/' && (!cfg!(windows) || (*b >= 32 && !b"<>:\"\\|?*".contains(b)))
    });
    // Fixed ends avoid reserved device names, dot segments and trailing spaces.
    vec(byte, 1..24).prop_map(|bytes| format!("x{}z", String::from_utf8(bytes).unwrap()))
}

// Model identities are dispatch indices. Reusing a key creates a new identity,
// so delayed confirmations for its predecessor cannot close it.
fn model_turns(initial: u8, actions: Vec<Step>) {
    let mut turns = TurnTracker::new();
    let mut open = Vec::<(u8, usize)>::new();
    let mut endings = Vec::<(Ending, Option<usize>)>::new();
    for (generation, step) in (0..initial).map(Step::Js).chain(actions).enumerate() {
        match step {
            Step::Js(key) => {
                let mut params =
                    json!({"_meta":{"x-codex-turn-metadata":context(key),"generation":generation}});
                let result = turns.prepare_call_meta(&mut params, "js");
                if open.len() == 64 && !open.iter().any(|(k, _)| *k == key) {
                    assert!(result.is_err());
                } else {
                    assert!(result.unwrap().is_none());
                    assert_eq!(params["_meta"]["sessionId"], context(key)["session_id"]);
                    assert_eq!(params["_meta"]["threadId"], params["_meta"]["sessionId"]);
                    open.retain(|(k, _)| *k != key);
                    open.push((key, generation));
                }
            }
            Step::End(key, by) => {
                use EndBy::*;
                let ctx = context(key);
                let args = match by {
                    Full => ctx.clone(),
                    Session | WithMeta => json!({"session_id":ctx["session_id"]}),
                    Turn => json!({"turn_id":ctx["turn_id"]}),
                    Conflict => json!({"turn_id":"conflicting"}),
                    Latest => json!({}),
                };
                let mut params = json!({"arguments":args});
                if matches!(by, WithMeta | Conflict) {
                    params["_meta"] = json!({"x-codex-turn-metadata":ctx});
                }
                let mut matches = open.iter().rev().filter(|(k, _)| match by {
                    Full | WithMeta | Conflict => *k == key,
                    Session => k % 4 == key % 4,
                    Turn => k / 4 == key / 4,
                    Latest => true,
                });
                let target = matches.next().copied();
                let result = turns.prepare_call_meta(&mut params, "turn_ended");
                if matches!(by, Conflict) || (!matches!(by, Latest) && matches.next().is_some()) {
                    assert!(result.is_err());
                } else {
                    let ending = result.unwrap().unwrap();
                    if let Some((k, _)) = target {
                        assert_eq!(params["_meta"]["x-codex-turn-metadata"], context(k));
                        assert_eq!(params["arguments"]["turn_id"], context(k)["turn_id"]);
                    }
                    endings.push((ending, target.map(|(_, g)| g)));
                }
            }
            Step::Confirm(i, _) | Step::Skip(i) if !endings.is_empty() => {
                let (ending, target) = endings.swap_remove(i % endings.len());
                let closes = if let Step::Confirm(_, r) = step {
                    let result = [
                        json!({}),
                        json!({"isError":false}),
                        json!({"isError":true}),
                        json!({"isError":0}),
                        Value::Null,
                    ];
                    turns.confirm(&ending, &result[r as usize]);
                    r < 2
                } else {
                    turns.skip_unanswered(&ending);
                    true
                };
                if closes {
                    open.retain(|(_, g)| Some(*g) != target);
                }
            }
            _ => {}
        }
    }
    let cleanup: Vec<_> = turns
        .cleanup_contexts()
        .map(|m| (m["x-codex-turn-metadata"].clone(), m["generation"].clone()))
        .collect();
    assert_eq!(
        cleanup,
        open.into_iter()
            .map(|(k, g)| (context(k), json!(g)))
            .collect::<Vec<_>>()
    );
}

// Dropping the pending future here simulates losing a select! race after any
// bytes already consumed by this poll. The next attempt uses a fresh future.
async fn poll_once<F: Future>(future: F) -> Option<F::Output> {
    tokio::select! { biased; result = future => Some(result), _ = std::future::ready(()) => None }
}

async fn roundtrip(rows: &[Value], chunks: &[usize], whitespace: &[bool]) {
    let mut sizes = chunks.iter().copied().cycle();
    let (pipe, mut wire) = tokio::io::duplex(chunks[0]);
    let mut tx = JsonTransport::new(tokio::io::empty(), pipe);
    let mut bytes = Vec::new();
    let mut dispatched = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        tx.writer
            .enqueue(row.clone(), Some(FrameTag::Request(index.to_string())))
            .unwrap();
        let mut expected = serde_json::to_vec(row).unwrap();
        expected.push(b'\n');
        let mut frame = Vec::new();
        loop {
            let done = poll_once(
                tx.writer
                    .flush_next("write", |id| dispatched.push(id.to_owned())),
            )
            .await;
            if frame.len() < expected.len() {
                let mut buf = [0; 17];
                let n = wire.read(&mut buf[..sizes.next().unwrap()]).await.unwrap();
                assert!(n > 0);
                frame.extend_from_slice(&buf[..n]);
            }
            if let Some(result) = done {
                assert!(
                    matches!(result.unwrap(), Some(FrameTag::Request(id)) if id == index.to_string())
                );
                let offset = frame.len();
                frame.resize(expected.len(), 0);
                wire.read_exact(&mut frame[offset..]).await.unwrap();
                break;
            }
        }
        assert_eq!(frame, expected);
        if whitespace[index % whitespace.len()] {
            bytes.extend_from_slice(b" \t\r\n\n");
        }
        bytes.extend(frame);
    }
    assert_eq!(
        dispatched,
        (0..rows.len()).map(|i| i.to_string()).collect::<Vec<_>>()
    );
    let (mut wire, pipe) = tokio::io::duplex(32);
    let mut rx = JsonTransport::new(pipe, tokio::io::sink());
    let mut actual = Vec::new();
    let mut rest = bytes.as_slice();
    while !rest.is_empty() {
        let (chunk, tail) = rest.split_at(rest.len().min(sizes.next().unwrap()));
        wire.write_all(chunk).await.unwrap();
        rest = tail;
        while let Some(row) = poll_once(rx.reader.receive()).await {
            actual.push(row.unwrap().unwrap());
        }
        tokio::task::yield_now().await;
    }
    drop(wire);
    while let Some(row) = rx.reader.receive().await.unwrap() {
        actual.push(row);
    }
    assert_eq!(actual, rows);
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 96, failure_persistence: None, ..ProptestConfig::default() })]

    // INV-01..06. Start some traces on the capacity boundary, others in a small colliding pool.
    #[test]
    fn turn_history(initial in prop_oneof![Just(0u8), Just(63), Just(65)], actions in steps()) {
        model_turns(initial, actions);
    }

    // INV-07/09/11/20. Validate routing and filtering against the same set predicate.
    #[test]
    fn routes_and_filters(enabled in proptest::option::of(vec(0..4u8, 0..6)), disabled in vec(0..4u8, 0..6),
        names in vec(0..4u8, 1..10), id in request_ids(),
        shape in 0..6u8, suffix in "[a-z]{1,8}") {
        let convert = |ids: &[u8]| ids.iter().map(ToString::to_string).collect();
        let policy = ToolPolicy {
            enabled: enabled.as_deref().map(convert),
            disabled: convert(&disabled),
        };
        let allowed = |n: &u8| enabled.as_ref().is_none_or(|v| v.contains(n)) && !disabled.contains(n);
        let mut catalog = json!({"tools": names.iter().map(|n|json!({"name":n.to_string(),"extra":n})).collect::<Vec<_>>(), "nextCursor":suffix});
        policy.filter_catalog(&mut catalog);
        let expected = json!({"tools":names.iter().filter(|n|allowed(n)).map(|n|json!({"name":n.to_string(),"extra":n})).collect::<Vec<_>>(),"nextCursor":suffix});
        prop_assert_eq!(&catalog, &expected);
        policy.filter_catalog(&mut catalog);
        prop_assert_eq!(catalog, expected);

        let name = names[0].to_string();
        let mut row = json!({"method":"tools/call","id":id,"params":{"name":name},"extension":suffix});
        match shape {
            0 => row = json!([row]),
            1 => row["params"]["_meta"] = json!([]),
            2 => {
                row.as_object_mut().unwrap().remove("id");
            }
            3 => row["method"] = json!("tools/list"),
            _ => {}
        }
        let mut pending = Pending::default();
        let mut turns = TurnTracker::new();
        let routed = route_host(row, &mut pending, &mut turns, &policy);
        let valid_id = id.is_string() || id.as_i64().is_some_and(|i| i.unsigned_abs() < 1 << 53);
        let rejection = match shape {
            0 => Some(-32600),
            2 => None,
            _ if !valid_id => Some(-32600),
            3 => None,
            1 => Some(-32602),
            _ if !allowed(&names[0]) => Some(-32602),
            _ => None,
        };
        if shape == 2 {
            prop_assert!(matches!(routed, Destination::Ignore));
        } else if let Some(code) = rejection {
            let Destination::Local(err) = routed else {
                panic!("expected local rejection")
            };
            prop_assert_eq!(&err["error"]["code"], &json!(code));
        } else {
            let Destination::Native(actual) = routed else {
                panic!("expected forwarded request")
            };
            prop_assert_eq!(&actual["id"], &id);
            prop_assert_eq!(&actual["extension"], &json!(suffix));
            if shape != 3 {
                let mut params = actual["params"].clone();
                turns.prepare_call_meta(&mut params, &name).unwrap();
                prop_assert_eq!(params, actual["params"].clone());
            }
        }
    }

    #[test]
    fn missing_hook_diagnostics(suffix in "[a-z]{1,8}") {
        for (msg, missing) in [
            (format!("unknown tool turn_ended.{suffix}"), false),
            (
                format!("{suffix} cache entry for turn_ended not found"),
                false,
            ),
            (format!("{suffix}: unknown tool 'turn_ended'"), true),
            (format!("{suffix}: tool 'turn_ended' not found"), true),
            (format!("unknown tool turn_ended. {suffix}"), true),
        ] {
            prop_assert_eq!(is_missing_cleanup_tool(&json!({"message":msg})), missing);
        }
    }

    // INV-13/16. Both futures may be cancelled repeatedly between bytes of a UTF-8 scalar.
    #[test]
    fn fragmented_frames(text in vec(".{0,24}", 1..8), chunks in vec(1..18usize,1..16), blanks in vec(any::<bool>(),1..8)) {
        let rows: Vec<_> = text
            .iter()
            .enumerate()
            .map(|(i, s)| json!({"id":i,"result":{"content":[s]}}))
            .collect();
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(2), roundtrip(&rows, &chunks, &blanks))
                    .await
                    .unwrap();
            });
    }

    #[test]
    fn finish_preserves_primary(value in any::<u32>(), fail in any::<bool>(), cleanup_fails in any::<bool>()) {
        let primary = if fail {
            Err(anyhow::Error::new(std::io::Error::other(value.to_string())).context("primary"))
        } else {
            Ok(value)
        };
        let cleanup = if cleanup_fails {
            Err(anyhow::anyhow!("cleanup marker"))
        } else {
            Ok(())
        };
        match finish(primary, cleanup) {
            Ok(actual) => {
                prop_assert!(!fail && !cleanup_fails);
                prop_assert_eq!(actual, value);
            }
            Err(e) => {
                let message = format!("{e:#}");
                prop_assert!(fail || cleanup_fails);
                prop_assert_eq!(message.contains("cleanup marker"), cleanup_fails);
                prop_assert_eq!(message.contains("primary"), fail);
                prop_assert_eq!(
                    e.downcast_ref::<std::io::Error>().map(ToString::to_string),
                    fail.then(|| value.to_string())
                );
            }
        }
    }

    // INV-17/19/21/22/23. No property mutates the process environment.
    #[test]
    fn launch_environment(literal in proptest::option::of("[a-z]{1,12}"), ambient in "[a-z]{1,12}", remote in any::<bool>(), mixed_case in any::<bool>()) {
        let mut launch = Launch::from_toml(
            NativeServer::Browser,
            "[mcp_servers.node_repl]\ncommand='worker'",
            "config.toml".into(),
        )
        .unwrap()
        .unwrap();
        let cwd = std::env::current_dir().unwrap().join("worker");
        launch.cwd = Some(cwd.clone());
        let ca = if cfg!(windows) && mixed_case {
            "sSl_CeRt_File"
        } else {
            "SSL_CERT_FILE"
        };
        launch.env_vars = vec![
            NativeEnvVar::Name("CURL_CA_BUNDLE".into()),
            NativeEnvVar::Config {
                name: "FORWARD".into(),
                source: Some(if remote { "remote" } else { "local" }.into()),
            },
        ];
        let restricted = [
            "CODEX_EXEC_SERVER_NOISE_AUTH_TOKEN",
            "NODE_REPL_AUTH_TOKEN",
            "CODEX_GUARDIAN_DECISIONS_API_KEY",
            "OPENAI_FEDERATION_RULE_ID",
            "OPENAI_IDENTITY_TOKEN_FILE",
            "OPENAI_WORKLOAD_IDENTITY_CONTEXT",
        ];
        for key in restricted {
            let key = if cfg!(windows) && mixed_case {
                key.to_ascii_lowercase()
            } else {
                key.to_owned()
            };
            launch.env_vars.push(NativeEnvVar::Name(key.clone()));
            launch.env.insert(key, ambient.clone());
        }
        if let Some(s) = &literal {
            launch.env.insert(ca.into(), s.clone());
            launch.env.insert("FORWARD".into(), s.clone());
        }
        let result = launch.environment_from(|k| match k {
            "SSL_CERT_FILE" | "FORWARD" | "UNLISTED" => Some(ambient.clone().into()),
            key if restricted.iter().any(|s| s.eq_ignore_ascii_case(key)) => {
                Some(ambient.clone().into())
            }
            "CURL_CA_BUNDLE" => Some(" \t".into()),
            _ => None,
        });
        let ca_path = literal
            .as_ref()
            .map(|s| cwd.join(s))
            .unwrap_or_else(|| std::env::current_dir().unwrap().join(&ambient));
        let final_ca = if literal.is_some() {
            ca
        } else {
            "SSL_CERT_FILE"
        };
        let mut expected = BTreeMap::from([(final_ca.into(), ca_path.into_os_string())]);
        // A non-local `env_vars` source is reported at discovery and skipped here;
        // a row `env` entry with the same name is still applied.
        if !remote || literal.is_some() {
            expected.insert(
                "FORWARD".into(),
                literal.as_ref().unwrap_or(&ambient).into(),
            );
        }
        prop_assert_eq!(result.unwrap(), expected);
    }

    #[test]
    fn file_urls(name in file_name()) {
        #[cfg(windows)]
        let roots = [
            (r"C:\dir\", "file:///C:/dir/"),
            (r"\\?\C:\dir\", "file:///C:/dir/"),
            (r"\\server\share\dir\", "file://server/share/dir/"),
            (r"\\?\UNC\server\share\dir\", "file://server/share/dir/"),
        ];
        #[cfg(unix)]
        let roots = [("/dir/", "file:///dir/")];
        for (root, prefix) in roots {
            let raw = format!("{root}{name}");
            prop_assert!(Path::new(&raw).is_absolute());
            let url = path_to_file_url(Path::new(&raw));
            prop_assert!(url.starts_with(prefix), "unexpected file URL {url}");
            let mut decoded = Vec::new();
            let mut it = url[prefix.len()..].bytes();
            while let Some(c) = it.next() {
                if c == b'%' {
                    let pair = [it.next().unwrap(), it.next().unwrap()];
                    decoded.push(u8::from_str_radix(std::str::from_utf8(&pair).unwrap(), 16).unwrap());
                } else {
                    prop_assert!(
                        !c.is_ascii_control() && !b"\\ #?\"<>[]^`{|}".contains(&c),
                        "unescaped byte {}",
                        c
                    );
                    decoded.push(c);
                }
            }
            prop_assert_eq!(decoded, name.as_bytes());
        }
    }

    #[test]
    fn numeric_versions(a in vec(0..1000u64,1..6), b in vec(0..1000u64,1..6)) {
        let version = |v: &[u64]| {
            v.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(".")
        };
        let key = plugin_version_key(&version(&a));
        prop_assert!(plugin_version_key("latest") < key);
        prop_assert_eq!(key.cmp(&plugin_version_key(&version(&b))), a.cmp(&b));
    }

    #[test]
    fn config_errors_and_timeouts(seconds in prop_oneof![any::<f64>(), Just(f64::NAN), Just(f64::INFINITY), Just(f64::NEG_INFINITY)], secret in "canary[A-Z0-9]{8}") {
        let parse = |text: &str| Launch::from_toml(NativeServer::Browser, text, "config.toml".into());
        for malformed in [
            format!("token='{secret}'\n[broken"),
            format!("[mcp_servers.node_repl]\ncommand='worker'\ntool_timeout_sec='{secret}'"),
        ] {
            let error = parse(&malformed).unwrap_err();
            let diagnostic = format!("{error:#}");
            prop_assert!(!diagnostic.contains(&secret));
        }
        // Debug notation retains the float type even for integral values.
        let float = format!("{seconds:?}").to_lowercase();
        let text = format!("[mcp_servers.node_repl]\ncommand='worker'\ntool_timeout_sec={float}\n");
        let result = parse(&text);
        prop_assert_eq!(result.is_ok(), Duration::try_from_secs_f64(seconds).is_ok());
    }

    // INV-26. Failed saves must roll back only files from that call.
    #[test]
    fn image_conservation(blocks in vec((0..5u8,vec(any::<u8>(),0..40)),0..10), omit in any::<bool>(), bad in 0..3u8) {
        let directory = tempfile::tempdir().unwrap();
        let mut content = vec![];
        let mut images = vec![];
        for (index, (kind, bytes)) in blocks.iter().enumerate() {
            content.push(match kind {
            0 => json!({"type":"text","text":"body","data":bytes}),
            1 => json!({"type":"extension","data":bytes}),
            _ => {
                let (mime,extension) = [("image/png","png"),("image/jpeg","jpg"),("image/webp","webp")][*kind as usize-2];
                images.push((index,mime,extension,bytes));
                json!({"type":"image","mimeType":mime,"_meta":{"i":index},"data":STANDARD.encode(bytes),"native":42})
            }
        });
        }
        let original = json!({"content":content,"_meta":{"unchanged":true}});
        let mut result = original.clone();
        prepare_tool_result(&mut result, Some(directory.path()), omit).unwrap();
        let artifacts = result
            .as_object_mut()
            .unwrap()
            .remove("bridge_artifacts")
            .unwrap();
        prop_assert_eq!(artifacts.as_array().unwrap().len(), images.len());
        let mut expected = original.clone();
        for ((i, mime, ext, bytes), file) in images.iter().zip(artifacts.as_array().unwrap()) {
            let path = Path::new(file["path"].as_str().unwrap());
            prop_assert_eq!(path.parent(), Some(directory.path()));
            prop_assert_eq!(path.extension(), Some(OsStr::new(ext)));
            prop_assert_eq!(&std::fs::read(path).unwrap(), *bytes);
            prop_assert_eq!(
                file,
                &json!({"content_index":i,"path":path,"mimeType":mime,"bytes":bytes.len(),"_meta":{"i":i}})
            );
            if omit {
                expected["content"][i]
                    .as_object_mut()
                    .unwrap()
                    .remove("data");
            }
        }
        prop_assert_eq!(result, expected);
        let files = || {
            directory
                .path()
                .read_dir()
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect::<std::collections::BTreeSet<_>>()
        };
        let before = files();
        prop_assert_eq!(before.len(), images.len());
        let mut broken = original;
        broken["content"].as_array_mut().unwrap().push(
            [
                json!({"type":"image"}),
                json!({"type":"image","mimeType":"image/png","data":"!"}),
                json!({"type":"image","mimeType":"unsupported"}),
            ][bad as usize]
                .clone(),
        );
        let unchanged = broken.clone();
        prop_assert!(prepare_tool_result(&mut broken, Some(directory.path()), omit).is_err());
        prop_assert_eq!(files(), before);
        prop_assert_eq!(broken, unchanged);
    }
}
