use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use sourcemap::SourceMapBuilder;

use dbgjs::connection::transport::local_rpc::{
    LocalServiceAddress, persistent_state_file, read_endpoint, startup_error_file,
};

#[test]
fn cli_idle_timeout_preserves_default_human_output_and_shows_nondefault_policies() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let state_file = root.join("service.json");
    let cli = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs"));
    let service = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs-service"));
    let _cleanup = ServiceCleanup::new(cli.clone(), service.clone(), state_file.clone());
    let human = |arguments: &[&str]| {
        let (status, stdout, stderr) = run_in_with_format(
            &cli, &service, &state_file, root, arguments, false,
        );
        assert_success(arguments, status, &stdout, &stderr);
        String::from_utf8(stdout).unwrap()
    };
    assert_eq!(
        human(&["context", "create", ":human", "--set"]).trim(),
        "Context human  rev 1\n  Name: human\n  Connections: none",
    );
    assert!(human(&["context", "configure", "--idle-timeout", "2h"])
        .contains("  Idle timeout: 2h"));
    assert!(human(&[
        "connection", "add", "ws://127.0.0.1:9", "--connection", "browser",
        "--idle-timeout", "inf",
    ]).contains("Idle timeout: inf (override)"));
    assert!(human(&[
        "connection", "configure", "--connection", "browser", "--idle-timeout", "inherit",
    ]).contains("Idle timeout: 2h (inherited)"));
    run_json_in(&cli, &service, &state_file, root, &["service", "stop"]);
    wait_until_removed(&state_file);
}

#[test]
fn cli_idle_timeout_disconnects_independently_and_defers_coverage_recordings() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let state_file = root.join("service.json");
    let cli = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs"));
    let service = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs-service"));
    let _cleanup = ServiceCleanup::new(cli.clone(), service.clone(), state_file.clone());
    let program = root.join("app.cjs");
    fs::write(&program, "setInterval(() => Math.random(), 100);\n").unwrap();
    let created = run_json_in(&cli, &service, &state_file, root, &[
        "context", "create", ":idle", "--idle-timeout", "inf", "--set",
    ]);
    assert_eq!(created["idleTimeout"]["kind"], "infinite");
    let program = program.to_str().unwrap();
    let first = run_json_in(&cli, &service, &state_file, root, &[
        "connection", "add", "--node", program, "--connection", "first", "--connect",
    ]);
    assert_eq!(first["connections"][0]["idleTimeout"], Value::Null);
    assert_eq!(first["connections"][0]["effectiveIdleTimeout"]["kind"], "infinite");
    run_json_in(&cli, &service, &state_file, root, &[
        "target", "attach", "--connection", "first", "--target", "$node-root:first", "--set",
    ]);
    run_json_in(&cli, &service, &state_file, root, &["target", "release", "--connection", "first"]);
    let (status, stdout, stderr) = run_in(&cli, &service, &state_file, root, &[
        "coverage", "start", "--connection", "first",
    ]);
    assert_success(&["coverage", "start"], status, &stdout, &stderr);
    run_json_in(&cli, &service, &state_file, root, &[
        "connection", "add", "--node", program, "--connection", "second", "--connect",
    ]);
    run_json_in(&cli, &service, &state_file, root, &[
        "connection", "add", "--node", program, "--connection", "third", "--idle-timeout", "inf", "--connect",
    ]);
    run_json_in(&cli, &service, &state_file, root, &[
        "context", "configure", "--idle-timeout", "500ms",
    ]);
    let status = |id: &str, snapshot: &Value| {
        snapshot["connections"].as_array().unwrap().iter()
            .find(|connection| connection["id"] == id).unwrap()["status"]["kind"]
            .as_str().unwrap().to_owned()
    };
    let wait_disconnected = |id: &str| {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let snapshot = run_json_in(&cli, &service, &state_file, root, &["context", "show"]);
            if status(id, &snapshot) == "disconnected" {
                return snapshot;
            }
            assert!(Instant::now() < deadline, "{id} did not expire: {snapshot}");
            thread::sleep(Duration::from_millis(100));
        }
    };
    let snapshot = wait_disconnected("second");
    assert_eq!(status("first", &snapshot), "connected");
    assert_eq!(status("third", &snapshot), "connected");
    let capture = run_json_in(&cli, &service, &state_file, root, &[
        "coverage", "stop", "--connection", "first", "--id", "saved",
    ]);
    assert_eq!(capture["captureId"], "saved");
    wait_disconnected("first");
    let captures = run_json_in(&cli, &service, &state_file, root, &["capture", "list"]);
    assert_eq!(captures[0]["name"], "saved");
    run_json_in(&cli, &service, &state_file, root, &["coverage", "show", "saved"]);
    run_json_in(&cli, &service, &state_file, root, &[
        "connection", "configure", "--connection", "third", "--idle-timeout", "inherit",
    ]);
    let snapshot = wait_disconnected("third");
    assert_eq!(snapshot["connections"][2]["idleTimeout"], Value::Null);
    run_json_in(&cli, &service, &state_file, root, &[
        "connection", "configure", "--connection", "third", "--idle-timeout", "inf",
    ]);
    let reconnected = run_json_in(&cli, &service, &state_file, root, &[
        "connection", "connect", "--connection", "third",
    ]);
    assert_eq!(status("third", &reconnected), "connected");
    assert_eq!(reconnected["connections"][2]["generation"], 2);
    run_json_in(&cli, &service, &state_file, root, &[
        "connection", "disconnect", "--connection", "third",
    ]);
    run_json_in(&cli, &service, &state_file, root, &["service", "stop"]);
    wait_until_removed(&state_file);
}

#[test]
fn electron_bridge_recovers_from_failed_initialization_and_enforces_ownership() {
    let output = Command::new("node")
        .arg(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
                .join("tests")
                .join("electron_bridge_ownership.mjs"),
        )
        .output()
        .unwrap();
    assert_success(
        &["node", "tests/electron_bridge_ownership.mjs"],
        output.status,
        &output.stdout,
        &output.stderr,
    );
    let transcript = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        transcript,
        include_str!("../../../tests/transcripts/electron-attachment-ownership.txt")
    );
}

#[test]
fn cli_resolves_cwd_contexts_with_binding_precedence_and_ranked_listing() {
    let root = std::env::temp_dir().join(format!(
        "dbgjs-context-resolution-{}-{}",
        std::process::id(),
        unique_suffix()
    ));
    let child = root.join("packages").join("ui");
    fs::create_dir_all(&child).unwrap();
    let state_file = root.join("service.json");
    let cli = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs"));
    let service = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs-service"));
    let cleanup = ServiceCleanup::new(cli.clone(), service.clone(), state_file.clone());

    let root_context = run_json_in(
        &cli,
        &service,
        &state_file,
        &root,
        &["context", "create", ".", "Root", "--set"],
    );
    #[cfg(unix)]
    let root_id = fs::canonicalize(&root)
        .unwrap()
        .to_string_lossy()
        .to_lowercase();
    #[cfg(not(unix))]
    let root_id = root.to_string_lossy().to_lowercase();
    assert_eq!(root_context["id"], root_id.as_ref());

    let child_context = run_json_in(
        &cli,
        &service,
        &state_file,
        &child,
        &["context", "create", ".", "UI"],
    );
    #[cfg(unix)]
    let child_id = fs::canonicalize(&child)
        .unwrap()
        .to_string_lossy()
        .to_lowercase();
    #[cfg(not(unix))]
    let child_id = child.to_string_lossy().to_lowercase();
    assert_eq!(child_context["id"], child_id.as_ref());

    let inherited = run_json_in(&cli, &service, &state_file, &child, &["context", "show"]);
    assert_eq!(inherited["id"], root_id.as_ref());
    let explicit = run_json_in(
        &cli,
        &service,
        &state_file,
        &child,
        &["context", "show", "--context", "."],
    );
    assert_eq!(explicit["id"], child_id.as_ref());

    let listed = run_json_in(&cli, &service, &state_file, &child, &["context", "list"]);
    assert_eq!(listed[0]["id"], child_id.as_ref());
    assert_eq!(listed[0]["kind"], "path");
    assert_eq!(listed[0]["pathDistance"], 0);
    assert_eq!(listed[1]["id"], root_id.as_ref());
    assert_eq!(listed[1]["pathAncestor"], true);

    run_json_in(
        &cli,
        &service,
        &state_file,
        &root,
        &["context", "delete", "--context", "."],
    );
    let stale = run_in(&cli, &service, &state_file, &child, &["context", "show"]);
    assert!(!stale.0.success());
    assert!(String::from_utf8_lossy(&stale.2).contains("stale context binding"));

    run_json_in(&cli, &service, &state_file, &child, &["service", "stop"]);
    wait_until_removed(&state_file);
    cleanup_persistent_state(&state_file);
    let _ = fs::remove_dir_all(root);
    cleanup.disarm();
}

#[test]
fn cli_connects_to_a_target_over_mcp_style_stdio() {
    let root = std::env::temp_dir().join(format!(
        "dbgjs-stdio-{}-{}",
        std::process::id(),
        unique_suffix()
    ));
    fs::create_dir_all(&root).unwrap();
    let state_file = root.join("service.json");
    let cli = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs"));
    let service = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs-service"));
    let cleanup = ServiceCleanup::new(cli.clone(), service.clone(), state_file.clone());

    run_json_in(
        &cli,
        &service,
        &state_file,
        &root,
        &["context", "create", ":stdio", "Stdio", "--set"],
    );
    let connected = run_json_in(
        &cli,
        &service,
        &state_file,
        &root,
        &[
            "connection",
            "add",
            "--stdio",
            "--connection",
            "adapter",
            "--connect",
            "--",
            "node",
            "--input-type=module",
            "--eval",
            "process.stdin.resume(); process.stdin.on('end', () => process.exit(0));",
        ],
    );

    let connection = &connected["connections"][0];
    assert_eq!(connection["configuration"]["kind"], "stdio");
    assert_eq!(connection["configuration"]["command"], "node");
    assert_eq!(connection["configuration"]["topology"], "target");
    assert_eq!(connection["status"]["kind"], "connected");
    assert_eq!(connection["targets"][0]["targetType"], "runtime");
    assert_eq!(connection["targets"][0]["url"], "stdio:node");

    run_json_in(
        &cli,
        &service,
        &state_file,
        &root,
        &["connection", "disconnect", "--connection", "adapter"],
    );
    run_json_in(&cli, &service, &state_file, &root, &["service", "stop"]);
    wait_until_removed(&state_file);
    cleanup_persistent_state(&state_file);
    let _ = fs::remove_dir_all(root);
    cleanup.disarm();
}

/// A minimal CDP-over-stdio target: acknowledges every request with an empty result (enough
/// for the debugger driver's attach handshake), answers `Runtime.evaluate` for real, and emits
/// one raw `Runtime.consoleAPICalled` event right after its first response so relay tests can
/// verify raw event mirroring alongside request/response forwarding.
const FAKE_CDP_TARGET_SCRIPT: &str = r#"
let buffer = '';
process.stdin.setEncoding('utf8');
process.stdin.on('data', (chunk) => {
  buffer += chunk;
  let index;
  while ((index = buffer.indexOf('\n')) >= 0) {
    const line = buffer.slice(0, index);
    buffer = buffer.slice(index + 1);
    if (!line.trim()) continue;
    const message = JSON.parse(line);
    if (message.id === undefined) continue;
    let result = {};
    let emitEvent = false;
    if (message.method === 'Runtime.evaluate') {
      const value = eval(String(message.params.expression));
      result = { result: { type: typeof value, value } };
      // Only fire once the relay client's own probe arrives, well after the driver's
      // attach handshake (Runtime.enable/Debugger.enable/...) - a raw event emitted during
      // attach itself would be broadcast before any relay client has subscribed to it.
      emitEvent = true;
    } else if (message.method === 'Debugger.enable') {
      result = { debuggerId: 'fake-debugger-id' };
    }
    process.stdout.write(JSON.stringify({ id: message.id, result }) + '\n');
    if (emitEvent) {
      process.stdout.write(JSON.stringify({
        method: 'Runtime.consoleAPICalled',
        params: {
          type: 'log',
          args: [{ type: 'string', value: 'hello-from-fake-target' }],
          executionContextId: 1,
          timestamp: Date.now(),
        },
      }) + '\n');
    }
  }
});
process.stdin.on('end', () => process.exit(0));
"#;

#[test]
fn cli_source_grep_limits_real_minified_runtime_output() {
    let mut node = Command::new("node")
        .args(["-e", "const vm=require('node:vm');vm.runInThisContext('globalThis.wideText=\"'+ 'x'.repeat(24000)+'DBGJS_OUTPUT_BUDGET_NEEDLE'+'y'.repeat(24000)+'\";', {filename:'dbgjs-wide-source.js'});const inspector=require('node:inspector');inspector.open(0,'127.0.0.1',false);console.log(inspector.url());setInterval(()=>{},1000)"])
        .stdout(Stdio::piped()).stderr(Stdio::null())
        .spawn().expect("node inspector fixture is required");
    let mut endpoint = String::new();
    BufReader::new(node.stdout.take().unwrap()).read_line(&mut endpoint).unwrap();
    let _node = ChildCleanup(node);
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../artifacts")
        .join(format!("grep-budget-{}-{}", std::process::id(), unique_suffix()));
    fs::create_dir_all(&root).unwrap();
    let state_file = root.join("service.json");
    let cli = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs"));
    let service = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs-service"));
    let cleanup = ServiceCleanup::new(cli.clone(), service.clone(), state_file.clone());
    let command = |args: &[&str]| run_json_in(&cli, &service, &state_file, &root, args);
    command(&["context", "create", ":wide-source", "Wide", "--set"]);
    command(&["connection", "add", "--node-inspector", endpoint.trim(),
        "--connection", "node", "--connect"]);
    command(&["target", "attach", "--target", "$node-root:node"]);
    let grep = &["source", "grep", "DBGJS_OUTPUT_BUDGET_NEEDLE",
        "--path", "dbgjs-wide-source.js", "--max-results", "1", "--context-lines", "0"];
    let (status, stdout, stderr) = run_human_in(&cli, &service, &state_file, &root, grep);
    assert_success(grep, status, &stdout, &stderr);
    assert!(stdout.len() < 8192, "human output was {} bytes", stdout.len());
    let text = String::from_utf8(stdout).unwrap();
    assert!(text.contains("DBGJS_OUTPUT_BUDGET_NEEDLE"), "{text}");
    assert!(text.contains("Source excerpts truncated"), "{text}");
    let (status, json_stdout, stderr) = run_in(&cli, &service, &state_file, &root, grep);
    assert_success(grep, status, &json_stdout, &stderr);
    assert!(json_stdout.len() <= 8192, "machine output was {} bytes", json_stdout.len());
    let snapshot: Value = serde_json::from_slice(&json_stdout).unwrap();
    assert!(snapshot["outputTruncated"] == true);
    let matched = &snapshot["matches"][0];
    assert_eq!(matched["line"], 1);
    assert!(matched["column"].as_u64().unwrap() > 24000);
    assert_eq!(matched["matchLength"], "DBGJS_OUTPUT_BUDGET_NEEDLE".len());
    assert!(matched["textTruncated"] == true);
    assert!(matched["excerptStartColumn"].as_u64().unwrap() > 23000);
    command(&["connection", "disconnect", "--connection", "node"]);
    command(&["service", "stop"]);
    cleanup_persistent_state(&state_file);
    let _ = fs::remove_dir_all(root);
    cleanup.disarm();
}

#[test]
fn cli_log_reports_empty_capture_retention_and_reconnect() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
        .join("artifacts")
        .join(format!(
            "log-coverage-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
    fs::create_dir_all(&root).unwrap();
    let state_file = root.join("service.json");
    let cli = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs"));
    let service = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs-service"));
    let cleanup = ServiceCleanup::new(cli.clone(), service.clone(), state_file.clone());
    let run = |arguments: &[&str]| run_json_in(&cli, &service, &state_file, &root, arguments);
    run(&["context", "create", ":log-coverage", "Logs", "--set"]);
    let connected = run(&[
        "connection",
        "add",
        "--stdio",
        "--connection",
        "adapter",
        "--connect",
        "--",
        "node",
        "--input-type=module",
        "--eval",
        FAKE_CDP_TARGET_SCRIPT,
    ]);
    let target = connected["connections"][0]["targets"][0]["targetId"]
        .as_str()
        .unwrap();
    let scoped = |arguments: &[&str]| {
        let mut args = arguments.to_vec();
        args.extend(["--connection", "adapter", "--target", target]);
        run(&args)
    };
    let inactive = scoped(&["log"]);
    assert_eq!(inactive["capture"]["status"], "inactive");
    assert_eq!(inactive["messages"], serde_json::json!([]));
    assert!(inactive["capture"]["startedAtUnixMs"].is_null());
    assert!(inactive["capture"]["evictedCount"].is_null());

    let attached = scoped(&["target", "attach"]);
    let empty = scoped(&["log"]);
    assert_eq!(empty["capture"], attached["target"]["logCapture"]);
    assert_eq!(empty["capture"]["status"], "active");
    assert_eq!(
        empty["capture"]["collectedEvents"],
        serde_json::json!(["Runtime.consoleAPICalled"])
    );
    assert!(empty["capture"]["startedAtUnixMs"].is_u64());
    assert!(empty["capture"]["droppedCount"].is_null());
    assert_eq!(empty["messages"], serde_json::json!([]));
    let human = run_human_in(
        &cli,
        &service,
        &state_file,
        &root,
        &["log", "--connection", "adapter", "--target", target],
    );
    assert_success(&["log"], human.0, &human.1, &human.2);
    assert!(
        String::from_utf8(human.1)
            .unwrap()
            .contains("this does not mean no errors occurred")
    );

    scoped(&[
        "target",
        "cdp",
        "Runtime.evaluate",
        "--params",
        r#"{"expression":"42"}"#,
    ]);
    let deadline = Instant::now() + Duration::from_secs(5);
    let message = loop {
        let snapshot = scoped(&["log", "--after", "0"]);
        if !snapshot["messages"].as_array().unwrap().is_empty() {
            break snapshot;
        }
        assert!(Instant::now() < deadline, "console event was not captured");
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(message["messages"][0]["index"], 1);
    assert_eq!(message["messages"][0]["params"]["executionContextId"], 1);
    assert_eq!(
        message["messages"][0]["values"][0],
        "hello-from-fake-target"
    );
    assert_eq!(message["nextCursor"], 1);
    assert_eq!(scoped(&["log"])["messages"].as_array().unwrap().len(), 1);
    assert_eq!(scoped(&["log"])["messages"], serde_json::json!([]));

    run(&["connection", "disconnect", "--connection", "adapter"]);
    run(&["connection", "connect", "--connection", "adapter"]);
    scoped(&["target", "attach"]);
    let fresh = scoped(&["log"]);
    assert_eq!(fresh["capture"]["status"], "active");
    assert_ne!(fresh["capture"]["captureId"], empty["capture"]["captureId"]);
    assert_ne!(fresh["connectionGeneration"], empty["connectionGeneration"]);
    assert_eq!(fresh["nextCursor"], 0);
    assert_eq!(fresh["messages"], serde_json::json!([]));
    run(&["service", "stop"]);
    wait_until_removed(&state_file);
    cleanup_persistent_state(&state_file);
    remove_test_directory(&root, Duration::from_secs(5)).unwrap();
    cleanup.disarm();
}

#[test]
fn target_logpoint_delete_removes_live_binding_and_rejects_context_delete() {
    let mut node = Command::new("node")
        .args([
            "-e",
            "const vm=require('node:vm');vm.runInThisContext('function runProbe(){globalThis.probeHits++;return globalThis.probeHits}\\nglobalThis.probeHits=0;globalThis.runProbe=runProbe;\\n',{filename:'file:///dbgjs-test/logpoint.js'});const inspector=require('node:inspector');inspector.open(0,'127.0.0.1',false);console.log(inspector.url());setInterval(()=>{},1000)",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("Node is required for the logpoint integration test");
    let mut endpoint = String::new();
    BufReader::new(node.stdout.take().unwrap())
        .read_line(&mut endpoint)
        .unwrap();
    assert!(endpoint.starts_with("ws://"), "{endpoint}");
    let _node = ChildCleanup(node);
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
        .join("artifacts")
        .join(format!("logpoint-delete-{}-{}", std::process::id(), unique_suffix()));
    fs::create_dir_all(&root).unwrap();
    let state_file = root.join("service.json");
    let cli = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs"));
    let service = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs-service"));
    let cleanup = ServiceCleanup::new(cli.clone(), service.clone(), state_file.clone());
    let run = |args: &[&str]| run_json_in(&cli, &service, &state_file, &root, args);
    run(&["context", "create", ":logpoint-delete", "--set"]);
    run(&[
        "connection",
        "add",
        "--node-inspector",
        endpoint.trim(),
        "--connection",
        "node",
        "--connect",
    ]);
    run(&["target", "attach", "--connection", "node"]);
    let installed = run(&[
        "target",
        "logpoint",
        "probe",
        "file:///dbgjs-test/logpoint.js",
        "1",
        "22",
        "globalThis.probeHits",
        "--connection",
        "node",
    ]);
    assert_eq!(installed["breakpoints"][0]["status"]["kind"], "installed");
    let updated = run(&[
        "target", "logpoint", "probe", "file:///dbgjs-test/logpoint.js",
        "1", "22", "globalThis.probeHits+1", "--connection", "node",
    ]);
    assert_eq!(updated["breakpoints"][0]["status"]["kind"], "installed");
    assert_eq!(updated["breakpoints"][0]["applications"].as_array().unwrap().len(), 1);
    let context_collision = run_in(&cli, &service, &state_file, &root, &[
        "breakpoint", "set", "log:probe", "file:///dbgjs-test/logpoint.js",
        "1", "--column", "22",
    ]);
    assert!(!context_collision.0.success(), "context breakpoint must not replace a target logpoint");
    assert!(!run(&["context", "show"])["breakpoints"].as_array().unwrap()
        .iter().any(|breakpoint| breakpoint["id"] == "log:probe"),
        "rejected context intent must not be persisted");
    let live = run(&["target", "show", "--connection", "node"]);
    let live = live.get("target").unwrap_or(&live);
    assert_eq!(live["breakpoints"][0]["id"], "log:probe");
    let wrong_delete = run_in(
        &cli,
        &service,
        &state_file,
        &root,
        &["breakpoint", "delete", "log:probe"],
    );
    assert!(!wrong_delete.0.success(), "context deletion must not claim success");
    assert!(
        String::from_utf8_lossy(&wrong_delete.2).contains("target logpoint delete"),
        "{}",
        String::from_utf8_lossy(&wrong_delete.2)
    );
    let removed = run(&["target", "logpoint", "delete", "probe", "--connection", "node"]);
    assert_eq!(removed["existed"], true);
    assert_eq!(removed["removedBindings"], 1);
    assert!(removed["target"]["breakpoints"].as_array().unwrap().is_empty());
    let shown = run(&["target", "show", "--connection", "node"]);
    assert!(
        shown["breakpoints"].as_array().is_some_and(Vec::is_empty)
            || shown["target"]["breakpoints"].as_array().is_some_and(Vec::is_empty),
        "{shown}"
    );
    run(&["target", "eval", "runProbe()", "--connection", "node"]);
    let logs = run(&["log", "--after", "0", "--connection", "node"]);
    assert!(logs["messages"].as_array().unwrap().iter()
        .all(|entry| entry["params"]["kind"] != "logpoint"));
    let repeated = run(&["target", "logpoint", "delete", "probe", "--connection", "node"]);
    assert_eq!(repeated["existed"], false);
    assert_eq!(repeated["removedBindings"], 0);
    let partial_batch = run_in(&cli, &service, &state_file, &root, &[
        "target", "logpoints",
        "first", "file:///dbgjs-test/logpoint.js", "1", "22", "1",
        "second", "file:///dbgjs-test/logpoint.js", "1", "22", "2",
        "--connection", "node",
    ]);
    assert!(!partial_batch.0.success(), "the second physical binding must fail");
    let rolled_back = run(&["target", "show", "--connection", "node"]);
    let rolled_back = rolled_back.get("target").unwrap_or(&rolled_back);
    assert!(rolled_back["breakpoints"].as_array().unwrap().is_empty(),
        "a failed batch must remove its first installed binding: {rolled_back}");
    let stats = run(&["log", "--connection", "node"]);
    assert!(stats["capture"]["logpoints"].as_array().is_none_or(Vec::is_empty),
        "a failed batch must not register statistics: {stats}");
    run(&["target", "logpoint", "first", "file:///dbgjs-test/logpoint.js",
        "1", "22", "1", "--connection", "node"]);
    assert_eq!(run(&["target", "logpoint", "delete", "first", "--connection", "node"])["existed"], true);
    run(&["breakpoint", "set", "log:owned", "file:///dbgjs-test/logpoint.js", "1", "--column", "22"]);
    let context_owned = run(&["target", "show", "--connection", "node"]);
    assert!(context_owned.to_string().contains("\"log:owned\""));
    let collision = run(&["target", "logpoint", "delete", "owned", "--connection", "node"]);
    assert_eq!(collision["existed"], false, "context-owned breakpoint is not a target logpoint");
    assert!(collision["target"]["breakpoints"].as_array().unwrap().iter().any(|b| b["id"] == "log:owned"));
    let configured = run(&["context", "show"]);
    assert!(configured["breakpoints"].as_array().unwrap().iter().any(|b| b["id"] == "log:owned"));
    let overwrite = run_in(&cli, &service, &state_file, &root, &[
        "target", "logpoint", "owned", "file:///dbgjs-test/logpoint.js",
        "1", "22", "1", "--connection", "node",
    ]);
    assert!(!overwrite.0.success(), "target logpoint must not overwrite context-owned breakpoint");
    assert!(String::from_utf8_lossy(&overwrite.2).contains("belongs to the context"));
    let batch = run_in(&cli, &service, &state_file, &root, &[
        "target", "logpoints",
        "new", "file:///dbgjs-test/logpoint.js", "1", "22", "1",
        "owned", "file:///dbgjs-test/logpoint.js", "1", "22", "1",
        "--connection", "node",
    ]);
    assert!(!batch.0.success(), "a colliding batch must not install earlier logpoints");
    let stats = run(&["log", "--connection", "node"]);
    assert!(stats["capture"]["logpoints"].as_array().is_none_or(Vec::is_empty),
        "rejected batch must not register logpoint statistics: {stats}");
    let still_owned = run(&["target", "show", "--connection", "node"]);
    let still_owned = still_owned.get("target").unwrap_or(&still_owned);
    assert!(still_owned["breakpoints"].as_array().unwrap().iter().any(|b| b["id"] == "log:owned"));
    run(&["breakpoint", "delete", "log:owned"]);
    run(&["breakpoint", "set", "log:probe", "file:///dbgjs-test/logpoint.js", "1", "--column", "22"]);
    let reused = run(&["target", "show", "--connection", "node"]);
    let reused = reused.get("target").unwrap_or(&reused);
    assert!(reused["breakpoints"].as_array().unwrap().iter().any(|b| b["id"] == "log:probe"),
        "deleting a target logpoint must not permanently tombstone its ID");
    run(&["breakpoint", "delete", "log:probe"]);
    run(&["target", "logpoint", "transient", "file:///dbgjs-test/logpoint.js",
        "1", "22", "1", "--connection", "node"]);
    run(&["breakpoint", "set", "log:persistent", "file:///dbgjs-test/logpoint.js",
        "2", "--column", "1"]);
    run(&["connection", "disconnect", "--connection", "node"]);
    run(&["connection", "connect", "--connection", "node"]);
    run(&["target", "attach", "--connection", "node"]);
    let reconnected = run(&["target", "show", "--connection", "node"]);
    let reconnected = reconnected.get("target").unwrap_or(&reconnected);
    let ids = reconnected["breakpoints"].as_array().unwrap().iter()
        .map(|breakpoint| breakpoint["id"].as_str().unwrap()).collect::<Vec<_>>();
    assert!(ids.contains(&"log:persistent"), "context intent must replay on reconnect: {ids:?}");
    assert!(!ids.contains(&"log:transient"), "target generation instrumentation must expire: {ids:?}");
    let logs = run(&["log", "--connection", "node"]);
    assert!(logs["capture"]["logpoints"].as_array().is_none_or(Vec::is_empty),
        "expired target-generation statistics must not leak: {logs}");
    run(&["breakpoint", "delete", "log:persistent"]);
    run(&["connection", "disconnect", "--connection", "node"]);
    run(&["service", "stop"]);
    wait_until_removed(&state_file);
    cleanup_persistent_state(&state_file);
    remove_test_directory(&root, Duration::from_secs(5)).unwrap();
    cleanup.disarm();
}

#[test]
fn logpoint_records_hits_without_application_console_and_reports_expression_errors() {
    let mut node = Command::new("node")
        .args([
            "-e",
            "const vm=require('node:vm');vm.runInThisContext('function runProbe(){globalThis.probeHits++;return globalThis.probeHits}\\nglobalThis.probeHits=0;globalThis.runProbe=runProbe;\\n',{filename:'file:///dbgjs-test/logpoint.js'});const inspector=require('node:inspector');inspector.open(0,'127.0.0.1',false);console.log(inspector.url());setInterval(()=>{},1000)",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("Node is required for the logpoint integration test");
    let mut endpoint = String::new();
    BufReader::new(node.stdout.take().unwrap())
        .read_line(&mut endpoint)
        .unwrap();
    assert!(endpoint.starts_with("ws://"), "{endpoint}");
    let _node = ChildCleanup(node);
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
        .join("artifacts")
        .join(format!("logpoint-capture-{}-{}", std::process::id(), unique_suffix()));
    fs::create_dir_all(&root).unwrap();
    let state_file = root.join("service.json");
    let cli = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs"));
    let service = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs-service"));
    let cleanup = ServiceCleanup::new(cli.clone(), service.clone(), state_file.clone());
    let run = |args: &[&str]| run_json_in(&cli, &service, &state_file, &root, args);
    run(&["context", "create", ":logpoint-capture", "--set"]);
    run(&[
        "connection", "add", "--node-inspector", endpoint.trim(),
        "--connection", "node", "--connect",
    ]);
    run(&["target", "attach", "--connection", "node"]);
    let set = |expression: &str| run(&[
        "target", "logpoint", "probe", "file:///dbgjs-test/logpoint.js",
        "1", "22", expression, "--connection", "node",
    ]);
    assert_eq!(set("({hit:globalThis.probeHits})")["breakpoints"][0]["status"]["kind"], "installed");
    run(&[
        "target", "eval", "(console.log=()=>{},runProbe())", "--connection", "node",
    ]);
    let deadline = Instant::now() + Duration::from_secs(5);
    let successful = loop {
        let logs = run(&["log", "--after", "0", "--connection", "node"]);
        if logs["messages"].as_array().unwrap().iter().any(|message| {
            message["values"][0] == "probe" && message["params"]["kind"] == "logpoint"
        }) {
            break logs;
        }
        assert!(Instant::now() < deadline, "logpoint success not captured: {logs}");
        thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(successful["capture"]["logpoints"][0]["hits"], 1);
    assert_eq!(successful["capture"]["logpoints"][0]["successfulEvaluations"], 1);
    let cursor = successful["nextCursor"].as_u64().unwrap().to_string();

    assert_eq!(set("missingDbgjsVariable.value")["breakpoints"][0]["status"]["kind"], "installed");
    run(&["target", "eval", "runProbe()", "--connection", "node"]);
    let deadline = Instant::now() + Duration::from_secs(5);
    let failed = loop {
        let logs = run(&["log", "--after", &cursor, "--connection", "node"]);
        if logs["messages"].as_array().unwrap().iter().any(|message| {
            message["params"]["kind"] == "logpoint" && message["params"]["outcome"] == "evaluationError"
        }) {
            break logs;
        }
        assert!(Instant::now() < deadline, "logpoint expression failure not captured: {logs}");
        thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(failed["capture"]["logpoints"][0]["hits"], 2);
    assert_eq!(failed["capture"]["logpoints"][0]["failedEvaluations"], 1);
    let cursor = failed["nextCursor"].as_u64().unwrap().to_string();

    set("({toJSON(){throw new Error('cannot serialize')}})");
    run(&["target", "eval", "runProbe()", "--connection", "node"]);
    let deadline = Instant::now() + Duration::from_secs(5);
    let serialization = loop {
        let logs = run(&["log", "--after", &cursor, "--connection", "node"]);
        if logs["messages"].as_array().unwrap().iter().any(|message| {
            message["params"]["kind"] == "logpoint" && message["params"]["outcome"] == "serializationError"
        }) {
            break logs;
        }
        assert!(Instant::now() < deadline, "logpoint serialization failure not captured: {logs}");
        thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(serialization["capture"]["logpoints"][0]["hits"], 3);
    assert_eq!(serialization["capture"]["logpoints"][0]["failedSerializations"], 1);
    for expression in ["(o=>{o.self=o;return o})({})", "1n"] {
        set(expression);
        run(&["target", "eval", "runProbe()", "--connection", "node"]);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let logs = run(&["log", "--after", "0", "--connection", "node"]);
        if logs["capture"]["logpoints"][0]["failedSerializations"] == 3 {
            assert_eq!(logs["capture"]["logpoints"][0]["hits"], 5);
            assert_eq!(logs["capture"]["logpoints"][0]["recordedEvents"], 5);
            break;
        }
        assert!(Instant::now() < deadline, "cyclic and BigInt failures were not captured: {logs}");
        thread::sleep(Duration::from_millis(50));
    }
    set("globalThis.probeHits");
    run(&[
        "target", "eval", "Array.from({length:110},()=>runProbe()).length", "--connection", "node",
    ]);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let logs = run(&["log", "--after", "0", "--connection", "node"]);
        if logs["capture"]["logpoints"][0]["hits"] == 115 {
            assert_eq!(logs["capture"]["logpoints"][0]["recordedEvents"], 115);
            assert!(logs["capture"]["evictedCount"].as_u64().unwrap() >= 15);
            assert!(logs["messages"].as_array().unwrap().len() <= 100);
            break;
        }
        assert!(Instant::now() < deadline, "bounded logpoint retention not observed: {logs}");
        thread::sleep(Duration::from_millis(50));
    }
    run(&["target", "logpoint", "delete", "probe", "--connection", "node"]);
    assert!(run(&["log", "--connection", "node"])["capture"]["logpoints"]
        .as_array().is_none_or(Vec::is_empty), "deleted logpoint statistics must be retired");
    for index in 0..12 {
        let id = format!("cycle-{index}");
        run(&["target", "logpoint", &id, "file:///dbgjs-test/logpoint.js",
            "1", "22", "globalThis.probeHits", "--connection", "node"]);
        assert_eq!(run(&["log", "--connection", "node"])["capture"]["logpoints"]
            .as_array().unwrap().len(), 1);
        run(&["target", "logpoint", "delete", &id, "--connection", "node"]);
        assert!(run(&["log", "--connection", "node"])["capture"]["logpoints"]
            .as_array().is_none_or(Vec::is_empty), "statistics grew after cycle {index}");
    }
    run(&["connection", "disconnect", "--connection", "node"]);
    run(&["service", "stop"]);
    wait_until_removed(&state_file);
    cleanup_persistent_state(&state_file);
    remove_test_directory(&root, Duration::from_secs(5)).unwrap();
    cleanup.disarm();
}

#[test]
fn logpoint_can_require_confirmed_installation_without_discarding_pending_configuration() {
    let mut node = Command::new("node")
        .args([
            "-e",
            "const vm=require('node:vm');vm.runInThisContext('function loaded(){return 1}\\n',{filename:'file:///dbgjs-test/loaded.js'});const inspector=require('node:inspector');inspector.open(0,'127.0.0.1',false);console.log(inspector.url());setInterval(()=>{},1000)",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("Node is required for the logpoint integration test");
    let mut endpoint = String::new();
    BufReader::new(node.stdout.take().unwrap())
        .read_line(&mut endpoint)
        .unwrap();
    assert!(endpoint.starts_with("ws://"), "{endpoint}");
    let _node = ChildCleanup(node);
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
        .join("artifacts")
        .join(format!("logpoint-install-{}-{}", std::process::id(), unique_suffix()));
    fs::create_dir_all(&root).unwrap();
    let state_file = root.join("service.json");
    let cli = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs"));
    let service = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs-service"));
    let cleanup = ServiceCleanup::new(cli.clone(), service.clone(), state_file.clone());
    let run = |args: &[&str]| run_json_in(&cli, &service, &state_file, &root, args);
    run(&["context", "create", ":logpoint-install", "--set"]);
    run(&[
        "connection", "add", "--node-inspector", endpoint.trim(),
        "--connection", "node", "--connect",
    ]);
    run(&["target", "attach", "--connection", "node"]);
    let installed = run(&[
        "target", "logpoint", "loaded", "file:///dbgjs-test/loaded.js", "1", "21", "1",
        "--require-installed", "--timeout-ms", "300",
        "--connection", "node",
    ]);
    assert_eq!(installed["breakpoints"][0]["status"]["kind"], "installed");
    let missing_source = run_in(
        &cli, &service, &state_file, &root,
        &["target", "logpoint", "missing", "file:///dbgjs-test/not-loaded.js",
          "1", "1", "1", "--require-installed", "--timeout-ms", "300",
          "--connection", "node"],
    );
    assert!(!missing_source.0.success(), "unresolved source must not pass strict installation");
    let unresolved = run_in(
        &cli, &service, &state_file, &root,
        &["target", "logpoint", "future", "file:///dbgjs-test/future.js",
          "1", "21", "1", "--require-installed", "--timeout-ms", "300",
          "--connection", "node"],
    );
    assert!(!unresolved.0.success(), "require-installed must not succeed before binding");
    let pending = run(&["target", "show", "--connection", "node"]);
    let target = pending.get("target").unwrap_or(&pending);
    assert!(target["breakpoints"].as_array().unwrap().iter().any(|b| {
        b["id"] == "log:future" && b["status"]["kind"] != "installed"
    }));
    run(&[
        "target", "eval",
        "require('node:vm').runInThisContext('function future(){return 1}\\n',{filename:'file:///dbgjs-test/future.js'})",
        "--connection", "node",
    ]);
    let installed = run(&[
        "target", "wait", "breakpoint-installed", "log:future", "5000",
        "--connection", "node",
    ]);
    assert!(installed["breakpoints"].as_array().unwrap().iter().any(|b| {
        b["id"] == "log:future" && b["status"]["kind"] == "installed"
    }));
    let strict_cli = cli.clone();
    let strict_service = service.clone();
    let strict_state = state_file.clone();
    let strict_root = root.clone();
    let waiting = thread::spawn(move || run_in(
        &strict_cli, &strict_service, &strict_state, &strict_root,
        &["target", "logpoint", "later", "file:///dbgjs-test/later.js",
          "1", "21", "1", "--require-installed", "--timeout-ms", "5000",
          "--connection", "node"],
    ));
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let snapshot = run(&["target", "show", "--connection", "node"]);
        let target = snapshot.get("target").unwrap_or(&snapshot);
        if target["breakpoints"].as_array().unwrap().iter().any(|b| {
            b["id"] == "log:later" && b["status"]["kind"] == "sourceNotFound"
        }) {
            break;
        }
        assert!(Instant::now() < deadline, "later logpoint did not become unresolved");
        thread::sleep(Duration::from_millis(20));
    }
    assert!(!waiting.is_finished(), "strict command stopped waiting for late script");
    run(&[
        "target", "eval",
        "require('node:vm').runInThisContext('function later(){return 1}\\n',{filename:'file:///dbgjs-test/later.js'})",
        "--connection", "node",
    ]);
    let result = waiting.join().unwrap();
    assert_success(&["target", "logpoint", "later", "--require-installed"], result.0, &result.1, &result.2);
    let result: Value = serde_json::from_slice(&result.1).unwrap();
    assert!(result["breakpoints"].as_array().unwrap().iter().any(|b| {
        b["id"] == "log:later" && b["status"]["kind"] == "installed"
    }));
    run(&["connection", "disconnect", "--connection", "node"]);
    run(&["service", "stop"]);
    wait_until_removed(&state_file);
    cleanup_persistent_state(&state_file);
    remove_test_directory(&root, Duration::from_secs(5)).unwrap();
    cleanup.disarm();
}

#[test]
fn formatted_and_raw_runtime_logpoints_bind_to_exact_executable_position() {
    let mut node = Command::new("node")
        .args([
            "-e",
            "const vm=require('node:vm');const source='function runMapping(x){const y=x+1;globalThis.mappingRuns++;return y*2}globalThis.mappingRuns=0;globalThis.mappingHits=[];globalThis.runMapping=runMapping;\\n';vm.runInThisContext(source,{filename:'file:///dbgjs-test/mapping.min.js'});vm.runInThisContext(source.replaceAll('runMapping','runControl').replaceAll('mappingRuns','controlRuns').replaceAll('mappingHits','controlHits'),{filename:'file:///dbgjs-test/mapping.min.cjs'});const inspector=require('node:inspector');inspector.open(0,'127.0.0.1',false);console.log(inspector.url());setInterval(()=>{},1000)",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("Node is required for the minified runtime integration test");
    let mut endpoint = String::new();
    BufReader::new(node.stdout.take().unwrap())
        .read_line(&mut endpoint)
        .unwrap();
    assert!(endpoint.starts_with("ws://"), "{endpoint}");
    let _node = ChildCleanup(node);
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
        .join("artifacts")
        .join(format!("logpoint-runtime-{}-{}", std::process::id(), unique_suffix()));
    fs::create_dir_all(&root).unwrap();
    let state_file = root.join("service.json");
    let cli = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs"));
    let service = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs-service"));
    let cleanup = ServiceCleanup::new(cli.clone(), service.clone(), state_file.clone());
    let run = |args: &[&str]| run_json_in(&cli, &service, &state_file, &root, args);
    run(&["context", "create", ":runtime-logpoints", "--set"]);
    run(&["source", "formatting", "set", "on"]);
    run(&[
        "connection", "add", "--node-inspector", endpoint.trim(),
        "--connection", "node", "--connect",
    ]);
    run(&["target", "attach", "--connection", "node"]);
    let source = "file:///dbgjs-test/mapping.min.js";
    let formatted = format!("{source}?formatted");
    let _ = run(&["source", "show", source, "--view", "formatted"]);
    let sources = run(&["source", "list", "--path", "mapping.min.js"]);
    assert!(sources.as_array().unwrap().iter().any(|item| {
        item["path"] == formatted
    }), "formatted source not discoverable: {sources}");
    let installed = run(&[
        "target", "logpoint", "formatted", &formatted, "3", "2",
        "globalThis.mappingHits.push('formatted')", "--require-installed",
        "--connection", "node",
    ]);
    let binding = &installed["breakpoints"][0]["applications"][0];
    assert_eq!(binding["generatedLine"], 1);
    assert!(binding["generatedColumn"].as_u64().unwrap() >= 35, "{binding}");
    let raw_near = run(&[
        "target", "logpoint", "raw-near", source, "1", "35",
        "globalThis.mappingHits.push('raw-near')", "--require-installed",
        "--connection", "node",
    ]);
    assert_eq!(raw_near["breakpoints"].as_array().unwrap().iter()
        .find(|b| b["id"] == "log:raw-near").unwrap()["status"]["kind"], "installed");
    run(&["target", "eval", "runMapping(5)", "--connection", "node"]);
    let near_hits = run(&[
        "target", "eval", "JSON.stringify(mappingHits)", "--connection", "node",
    ]);
    let text = near_hits.as_str()
        .unwrap_or_else(|| panic!("missing evaluation result: {near_hits}"));
    assert!(text.contains("formatted") && text.contains("raw-near"), "{text}");
    let raw_exact = run(&[
        "target", "logpoint", "raw-exact", source, "1", "36",
        "globalThis.mappingHits.push('raw-exact')", "--require-installed",
        "--connection", "node",
    ]);
    assert_eq!(raw_exact["breakpoints"].as_array().unwrap().iter()
        .find(|b| b["id"] == "log:raw-exact").unwrap()["status"]["kind"], "installed");
    let control = run(&[
        "target", "logpoint", "control", "file:///dbgjs-test/mapping.min.cjs",
        "1", "35", "globalThis.controlHits.push('control')", "--require-installed",
        "--connection", "node",
    ]);
    assert_eq!(control["breakpoints"].as_array().unwrap().iter()
        .find(|b| b["id"] == "log:control").unwrap()["status"]["kind"], "installed");
    run(&["target", "eval", "(runMapping(5),runControl(5))", "--connection", "node"]);
    let hits = run(&[
        "target", "eval",
        "JSON.stringify({mappingHits,controlHits})", "--connection", "node",
    ]);
    let text = hits.as_str()
        .unwrap_or_else(|| panic!("missing evaluation result: {hits}"));
    assert!(text.contains("formatted"), "{text}");
    assert!(text.contains("raw-near"), "{text}");
    assert!(text.contains("raw-exact"), "{text}");
    assert!(text.contains("control"), "{text}");
    let removed = run(&["target", "logpoint", "delete", "raw-exact", "--connection", "node"]);
    assert_eq!(removed["removedBindings"], 1);
    run(&["target", "eval", "runMapping(7)", "--connection", "node"]);
    let after = run(&[
        "target", "eval", "JSON.stringify(mappingHits)", "--connection", "node",
    ]);
    let text = after.as_str()
        .unwrap_or_else(|| panic!("missing evaluation result: {after}"));
    assert_eq!(text.matches("raw-exact").count(), 1, "{text}");
    assert!(text.matches("formatted").count() >= 3, "{text}");
    run(&["connection", "disconnect", "--connection", "node"]);
    run(&["service", "stop"]);
    wait_until_removed(&state_file);
    cleanup_persistent_state(&state_file);
    remove_test_directory(&root, Duration::from_secs(5)).unwrap();
    cleanup.disarm();
}

#[test]
fn canonical_authored_source_from_relative_map_entry_installs_live_logpoint() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
        .join("artifacts")
        .join(format!("authored-logpoint-{}-{}", std::process::id(), unique_suffix()));
    let map_path = root.join("out").join("bundle.js.map");
    fs::create_dir_all(map_path.parent().unwrap()).unwrap();
    let mut map = SourceMapBuilder::new(Some("bundle.js"));
    let source_id = map.add_source("../../src/widget.ts");
    map.set_source_contents(
        source_id,
        Some("function mapped(){globalThis.authoredHits++;return globalThis.authoredHits}"),
    );
    map.add(0, 18, 0, 18, Some("../../src/widget.ts"), None, false);
    let mut bytes = Vec::new();
    map.into_sourcemap().to_writer(&mut bytes).unwrap();
    fs::write(&map_path, bytes).unwrap();
    let map_url = url::Url::from_file_path(&map_path).unwrap().to_string();
    let script_url = url::Url::from_file_path(root.join("out").join("bundle.js"))
        .unwrap().to_string();
    let authored_url = url::Url::parse(&map_url).unwrap()
        .join("../../src/widget.ts").unwrap().to_string();
    let source = format!(
        "function mapped(){{globalThis.authoredHits++;return globalThis.authoredHits}};globalThis.authoredHits=0;globalThis.runMapped=mapped;\n//# sourceMappingURL={map_url}"
    );
    let script = format!(
        "const vm=require('node:vm');vm.runInThisContext({},{{filename:{}}});const inspector=require('node:inspector');inspector.open(0,'127.0.0.1',false);console.log(inspector.url());setInterval(()=>{{}},1000)",
        serde_json::to_string(&source).unwrap(),
        serde_json::to_string(&script_url).unwrap(),
    );
    let mut node = Command::new("node")
        .args(["-e", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("Node is required for source-map integration");
    let mut endpoint = String::new();
    BufReader::new(node.stdout.take().unwrap())
        .read_line(&mut endpoint)
        .unwrap();
    assert!(endpoint.starts_with("ws://"), "{endpoint}");
    let _node = ChildCleanup(node);
    let state_file = root.join("service.json");
    let cli = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs"));
    let service = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs-service"));
    let cleanup = ServiceCleanup::new(cli.clone(), service.clone(), state_file.clone());
    let run = |args: &[&str]| run_json_in(&cli, &service, &state_file, &root, args);
    run(&["context", "create", ":authored-logpoint", "--set"]);
    run(&[
        "connection", "add", "--node-inspector", endpoint.trim(),
        "--connection", "node", "--connect",
    ]);
    run(&["target", "attach", "--connection", "node"]);
    let authored = run(&["source", "show", &authored_url]);
    assert!(authored.to_string().contains("authoredHits"), "{authored}");
    let mapping = run(&["source", "map", &authored_url, "1", "19"]);
    assert!(mapping.to_string().contains("bundle.js"), "{mapping}");
    let installed = run(&[
        "target", "logpoint", "authored", &authored_url, "1", "19",
        "globalThis.authoredHits", "--require-installed", "--connection", "node",
    ]);
    assert_eq!(installed["breakpoints"][0]["status"]["kind"], "installed");
    run(&["target", "eval", "runMapped()", "--connection", "node"]);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let logs = run(&["log", "--after", "0", "--connection", "node"]);
        if logs["messages"].as_array().unwrap().iter().any(|entry| {
            entry["values"][0] == "authored" && entry["params"]["kind"] == "logpoint"
        }) {
            break;
        }
        assert!(Instant::now() < deadline, "authored logpoint did not fire: {logs}");
        thread::sleep(Duration::from_millis(50));
    }
    run(&["connection", "disconnect", "--connection", "node"]);
    run(&["service", "stop"]);
    wait_until_removed(&state_file);
    cleanup_persistent_state(&state_file);
    remove_test_directory(&root, Duration::from_secs(5)).unwrap();
    cleanup.disarm();
}

#[cfg(windows)]
#[test]
fn test_directory_cleanup_waits_for_windows_locks_and_reports_timeout() {
    use std::os::windows::fs::OpenOptionsExt;

    let root = std::env::temp_dir().join(format!("dbgjs-cleanup-{}", unique_suffix()));
    fs::create_dir_all(&root).unwrap();
    let locked_file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(root.join("locked"))
        .unwrap();
    let error = remove_test_directory(&root, Duration::ZERO).unwrap_err();
    assert!(matches!(error.raw_os_error(), Some(32 | 33)));
    assert!(root.exists());

    let release = thread::spawn(move || {
        thread::sleep(Duration::from_millis(100));
        drop(locked_file);
    });
    let result = remove_test_directory(&root, Duration::from_secs(5));
    release.join().unwrap();
    result.unwrap();
    assert!(!root.exists());
}

#[test]
fn test_directory_cleanup_preserves_non_lock_errors() {
    let path = std::env::temp_dir().join(format!("dbgjs-cleanup-file-{}", unique_suffix()));
    File::create(&path).unwrap();
    let expected = fs::remove_dir_all(&path).unwrap_err();
    let actual = remove_test_directory(&path, Duration::ZERO).unwrap_err();
    fs::remove_file(&path).unwrap();
    assert_eq!(actual.raw_os_error(), expected.raw_os_error());
}

#[test]
fn cli_printed_nested_selectors_round_trip_across_operations_and_reconnect() {
    let root = std::env::current_dir()
        .unwrap()
        .join("target")
        .join(format!("selector-roundtrip-{}", unique_suffix()));
    fs::create_dir_all(&root).unwrap();
    let state_file = root.join("service.json");
    let cli = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs"));
    let service = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs-service"));
    let cleanup = ServiceCleanup::new(cli.clone(), service.clone(), state_file.clone());
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
        .join("tests")
        .join("fixtures")
        .join("selector_browser.mjs");
    let run = |args: &[&str]| run_json_in(&cli, &service, &state_file, &root, args);
    run(&["context", "create", ":selectors", "--set"]);
    for connection in ["browser", "second"] {
        let connected = run(&[
            "connection",
            "add",
            "--stdio",
            "--topology",
            "browser",
            "--connection",
            connection,
            "--connect",
            "--",
            "node",
            fixture.to_str().unwrap(),
        ]);
        let connection = connected["connections"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == connection)
            .unwrap();
        assert_eq!(
            connection["targets"].as_array().unwrap().len(),
            3,
            "{connected}"
        );
    }
    let (status, stdout, stderr) =
        run_human_in(&cli, &service, &state_file, &root, &["target", "list"]);
    assert_success(&["target", "list"], status, &stdout, &stderr);
    let printed = String::from_utf8(stdout).unwrap();
    let selector = printed
        .lines()
        .filter_map(|line| line.split_once("  ["))
        .filter_map(|(identity, _)| identity.split_whitespace().last())
        .find(|word| word.starts_with("browser/browser/renderer/target/frame@"))
        .unwrap_or_else(|| {
            panic!("listing should print a copyable nested target identity: {printed}")
        });
    assert_eq!(selector, "browser/browser/renderer/target/frame@1");
    let target_id = "browser/renderer/target/frame";
    for connection_scope in [false, true] {
        for selector in [selector, selector.strip_suffix("@1").unwrap()] {
            let scope = if connection_scope {
                vec!["--target", selector, "--connection", "browser"]
            } else {
                vec!["--target", selector]
            };
            let command = |args: &[&str]| {
                let mut args = args.to_vec();
                args.extend_from_slice(&scope);
                run(&args)
            };
            let listed = command(&["target", "list"]);
            assert_eq!(listed["targets"].as_array().unwrap().len(), 1, "{listed}");
            assert_eq!(listed["targets"][0]["targetId"], target_id, "{listed}");
            let attached = command(&["target", "attach", "--force"]);
            assert_eq!(attached["target"]["targetId"], target_id, "{attached}");
            let shown = command(&["target", "show"]);
            assert_eq!(shown["target"]["targetId"], target_id, "{shown}");
            let evaluated = command(&["target", "eval", "identity"]);
            assert!(
                evaluated
                    .as_str()
                    .unwrap()
                    .contains(target_id),
                "{evaluated}"
            );
            let raw = command(&[
                "target",
                "cdp",
                "Runtime.evaluate",
                "--params",
                r#"{"expression":"identity"}"#,
            ]);
            assert_eq!(raw["result"]["value"], target_id, "{raw}");
            let logs = command(&["log", "--after", "0"]);
            assert!(logs.to_string().contains(target_id), "{logs}");
        }
    }
    for selector in ["Duplicate title", "renderer/target/frame"] {
        let (status, _, stderr) = run_in(
            &cli,
            &service,
            &state_file,
            &root,
            &["target", "show", "--target", selector],
        );
        assert!(!status.success());
        assert!(String::from_utf8_lossy(&stderr).contains("ambiguous"));
    }
    run(&["connection", "disconnect", "--connection", "browser"]);
    run(&["connection", "connect", "--connection", "browser"]);
    for operation in [
        vec!["target", "list"],
        vec!["target", "show"],
        vec!["target", "attach"],
        vec!["target", "eval", "identity"],
        vec!["log"],
        vec![
            "target",
            "cdp",
            "Runtime.evaluate",
            "--params",
            r#"{"expression":"identity"}"#,
        ],
    ] {
        for explicit_connection in [false, true] {
            for (selector, expected_error) in [
                (selector, "stale connection generation"),
                (
                    "browser/undiscovered/frame@2",
                    "discovery may be incomplete",
                ),
            ] {
                let mut args = operation.clone();
                args.extend(["--target", selector]);
                if explicit_connection {
                    args.extend(["--connection", "browser"]);
                }
                let (status, _, stderr) = run_in(&cli, &service, &state_file, &root, &args);
                assert!(
                    !status.success(),
                    "unresolved selector unexpectedly accepted: {args:?}"
                );
                let error = String::from_utf8_lossy(&stderr);
                assert!(error.contains(expected_error), "{args:?}: {error}");
            }
        }
    }
    let fresh = selector.replace("@1", "@2");
    run(&["target", "attach", "--target", &fresh]);
    for selector in [fresh.as_str(), "browser/browser/renderer/target/frame"] {
        let shown = run(&["target", "show", "--target", selector]);
        assert_eq!(shown["target"]["targetId"], target_id, "{shown}");
    }
    run(&["service", "stop"]);
    wait_until_removed(&state_file);
    cleanup_persistent_state(&state_file);
    let _ = fs::remove_dir_all(root);
    cleanup.disarm();
}

#[test]
fn target_relay_forwards_cdp_and_enforces_exclusive_context_ownership() {
    let root = std::env::temp_dir().join(format!(
        "dbgjs-target-relay-{}-{}",
        std::process::id(),
        unique_suffix()
    ));
    fs::create_dir_all(&root).unwrap();
    let state_file = root.join("service.json");
    let cli = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs"));
    let service = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs-service"));
    let cleanup = ServiceCleanup::new(cli.clone(), service.clone(), state_file.clone());

    run_json_in(
        &cli,
        &service,
        &state_file,
        &root,
        &["context", "create", ":target-relay", "TargetRelay", "--set"],
    );
    run_json_in(
        &cli,
        &service,
        &state_file,
        &root,
        &[
            "connection",
            "add",
            "--stdio",
            "--connection",
            "adapter",
            "--connect",
            "--",
            "node",
            "--input-type=module",
            "--eval",
            FAKE_CDP_TARGET_SCRIPT,
        ],
    );

    let mut relay = spawn_stdio(
        &cli,
        &service,
        &state_file,
        &root,
        &[
            "target",
            "relay",
            "--stdio",
            "--context",
            ":target-relay",
            "--connection",
            "adapter",
        ],
    );

    relay.send(&serde_json::json!({
        "id": 1,
        "method": "Runtime.evaluate",
        "params": { "expression": "6 * 7" },
    }));

    let mut saw_response = false;
    let mut saw_event = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while (!saw_response || !saw_event) && Instant::now() < deadline {
        let message = relay.recv_line(Duration::from_secs(10));
        if message.get("id").and_then(Value::as_i64) == Some(1) {
            assert_eq!(message["result"]["result"]["value"], 42);
            saw_response = true;
        } else if message["method"] == "Runtime.consoleAPICalled" {
            assert_eq!(
                message["params"]["args"][0]["value"],
                "hello-from-fake-target"
            );
            saw_event = true;
        }
    }
    assert!(
        saw_response,
        "relay must forward the Runtime.evaluate response"
    );
    assert!(saw_event, "relay must mirror the raw console event");

    // While the relay owns the context exclusively, an ordinary local command against the
    // same already-attached target must fail clearly rather than silently racing the relay.
    let (status, _stdout, stderr) = run_in(
        &cli,
        &service,
        &state_file,
        &root,
        &[
            "target",
            "cdp",
            "Runtime.evaluate",
            "--params",
            r#"{"expression":"1 + 1"}"#,
            "--context",
            ":target-relay",
            "--connection",
            "adapter",
        ],
    );
    assert!(!status.success(), "raw cdp must fail while relayed");
    assert!(
        String::from_utf8_lossy(&stderr).contains("exclusively owned by an active relay"),
        "stderr: {}",
        String::from_utf8_lossy(&stderr)
    );

    // Ending the relay client (closing its stdin, which closes the loopback WebSocket) must
    // restore ordinary local access without restarting the underlying stdio connection or
    // disturbing the attachment the relay itself created.
    relay.shutdown();

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (status, stdout, stderr) = run_in(
            &cli,
            &service,
            &state_file,
            &root,
            &[
                "target",
                "cdp",
                "Runtime.evaluate",
                "--params",
                r#"{"expression":"1 + 1"}"#,
                "--context",
                ":target-relay",
                "--connection",
                "adapter",
            ],
        );
        if status.success() {
            let value: Value = serde_json::from_slice(&stdout).unwrap();
            assert_eq!(value["result"]["value"], 2);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "relay never released the context; stderr: {}",
            String::from_utf8_lossy(&stderr)
        );
        thread::sleep(Duration::from_millis(100));
    }

    run_json_in(
        &cli,
        &service,
        &state_file,
        &root,
        &["connection", "disconnect", "--connection", "adapter"],
    );
    run_json_in(&cli, &service, &state_file, &root, &["service", "stop"]);
    wait_until_removed(&state_file);
    cleanup_persistent_state(&state_file);
    let _ = fs::remove_dir_all(root);
    cleanup.disarm();
}

#[test]
fn context_relay_exposes_virtual_browser_root_and_enforces_exclusivity() {
    let root = std::env::temp_dir().join(format!(
        "dbgjs-context-relay-{}-{}",
        std::process::id(),
        unique_suffix()
    ));
    fs::create_dir_all(&root).unwrap();
    let state_file = root.join("service.json");
    let cli = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs"));
    let service = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs-service"));
    let cleanup = ServiceCleanup::new(cli.clone(), service.clone(), state_file.clone());

    run_json_in(
        &cli,
        &service,
        &state_file,
        &root,
        &[
            "context",
            "create",
            ":context-relay",
            "ContextRelay",
            "--set",
        ],
    );
    let connected = run_json_in(
        &cli,
        &service,
        &state_file,
        &root,
        &[
            "connection",
            "add",
            "--stdio",
            "--connection",
            "adapter",
            "--connect",
            "--",
            "node",
            "--input-type=module",
            "--eval",
            FAKE_CDP_TARGET_SCRIPT,
        ],
    );
    let canonical_target_id = connected["connections"][0]["targets"][0]["targetId"]
        .as_str()
        .unwrap()
        .to_owned();

    let mut relay = spawn_stdio(
        &cli,
        &service,
        &state_file,
        &root,
        &["context", "relay", "--stdio", "--context", ":context-relay"],
    );

    relay.send(&serde_json::json!({ "id": 1, "method": "Browser.getVersion" }));
    let version = relay.recv_line(Duration::from_secs(10));
    assert_eq!(version["id"], 1);
    assert!(version["result"]["protocolVersion"].is_string());

    relay.send(&serde_json::json!({ "id": 2, "method": "Target.getTargets" }));
    let targets = relay.recv_line(Duration::from_secs(10));
    assert_eq!(targets["id"], 2);
    let target_infos = targets["result"]["targetInfos"].as_array().unwrap();
    assert_eq!(target_infos.len(), 1);
    assert_eq!(target_infos[0]["targetId"], canonical_target_id);

    relay.send(&serde_json::json!({ "id": 0, "method": "Target.attachToTarget" }));
    let missing_target = relay.recv_line(Duration::from_secs(10));
    assert_eq!(missing_target["id"], 0);
    assert_eq!(missing_target["error"]["code"], -32602);
    assert!(
        missing_target["error"]["message"]
            .as_str()
            .unwrap()
            .contains("targetId"),
        "unexpected missing-target response: {missing_target}"
    );

    relay.send(&serde_json::json!({
        "id": 3,
        "method": "Target.attachToTarget",
        "params": { "targetId": canonical_target_id, "flatten": true },
    }));

    // Explicit attachment returns its session directly. `Target.attachedToTarget` is reserved for
    // auto-attach discovery; emitting it here would make browser clients register the page twice.
    let attached = relay.recv_line(Duration::from_secs(10));
    assert_eq!(attached["id"], 3);
    let session_id = attached["result"]["sessionId"]
        .as_str()
        .expect("Target.attachToTarget must return a sessionId")
        .to_owned();

    // Session-scoped messages carry the relay's own sessionId and forward opaquely to the
    // attached target, with the external request id preserved on the response. The response
    // and the raw event this evaluation triggers travel independent async paths (an actor
    // round trip vs. a direct broadcast forward), so their relative arrival order is not
    // guaranteed - exactly like real CDP, where clients correlate responses by id rather than
    // by position relative to unrelated events.
    relay.send(&serde_json::json!({
        "sessionId": session_id,
        "id": 4,
        "method": "Runtime.evaluate",
        "params": { "expression": "2 + 2" },
    }));
    let evaluated = loop {
        let message = relay.recv_line(Duration::from_secs(10));
        if message["id"] == 4 {
            break message;
        }
    };
    assert_eq!(
        evaluated["result"]["result"]["value"], 4,
        "unexpected evaluate response: {evaluated}"
    );
    assert_eq!(evaluated["sessionId"], session_id);
    assert_eq!(evaluated["id"], 4);

    // Exclusive relay ownership applies context-wide, even to a target the relay has not
    // itself explicitly attached through the ordinary local attach path.
    let (status, _stdout, stderr) = run_in(
        &cli,
        &service,
        &state_file,
        &root,
        &[
            "target",
            "cdp",
            "Runtime.evaluate",
            "--params",
            r#"{"expression":"1 + 1"}"#,
            "--context",
            ":context-relay",
            "--connection",
            "adapter",
        ],
    );
    assert!(!status.success(), "raw cdp must fail while context-relayed");
    assert!(
        String::from_utf8_lossy(&stderr).contains("exclusively owned by an active relay"),
        "stderr: {}",
        String::from_utf8_lossy(&stderr)
    );

    relay.shutdown();

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (status, stdout, stderr) = run_in(
            &cli,
            &service,
            &state_file,
            &root,
            &[
                "target",
                "cdp",
                "Runtime.evaluate",
                "--params",
                r#"{"expression":"1 + 1"}"#,
                "--context",
                ":context-relay",
                "--connection",
                "adapter",
            ],
        );
        if status.success() {
            let value: Value = serde_json::from_slice(&stdout).unwrap();
            assert_eq!(value["result"]["value"], 2);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "context relay never released the context; stderr: {}",
            String::from_utf8_lossy(&stderr)
        );
        thread::sleep(Duration::from_millis(100));
    }

    run_json_in(
        &cli,
        &service,
        &state_file,
        &root,
        &["connection", "disconnect", "--connection", "adapter"],
    );
    run_json_in(&cli, &service, &state_file, &root, &["service", "stop"]);
    wait_until_removed(&state_file);
    cleanup_persistent_state(&state_file);
    let _ = fs::remove_dir_all(root);
    cleanup.disarm();
}

#[test]
fn cli_spawns_service_and_manages_shared_context_state() {
    let state_file = std::env::temp_dir().join(format!(
        "dbgjs-cli-service-{}-{}.json",
        std::process::id(),
        unique_suffix()
    ));
    let cli = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs"));
    let service = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs-service"));
    let cleanup = ServiceCleanup::new(cli.clone(), service.clone(), state_file.clone());

    let created = run_json(
        &cli,
        &service,
        &state_file,
        &["context", "create", "--context", ":shop", "Shop", "--set"],
    );
    assert_eq!(created["id"], "shop");
    assert_eq!(created["revision"], 1);
    let LocalServiceAddress::Endpoint { endpoint } = read_endpoint(&state_file).unwrap().address
    else {
        panic!("the local daemon must record an endpoint URI");
    };
    assert!(
        endpoint.starts_with(if cfg!(windows) { "npipe://./pipe/dbgjs-" } else { "unix:" }),
        "{endpoint}"
    );

    run_json(
        &cli,
        &service,
        &state_file,
        &[
            "connection",
            "add",
            "ws://127.0.0.1:9229",
            "--context",
            ":shop",
            "--connection",
            "server",
        ],
    );
    run_json(
        &cli,
        &service,
        &state_file,
        &[
            "connection",
            "add",
            "ws://127.0.0.1:9222",
            "--context",
            ":shop",
            "--connection",
            "browser",
        ],
    );
    run_json(
        &cli,
        &service,
        &state_file,
        &[
            "breakpoint",
            "set",
            "shared-validation",
            "file:///workspace/shared/validation.ts",
            "41",
            "--column",
            "1",
            "--context",
            ":shop",
        ],
    );

    let snapshot = run_json(
        &cli,
        &service,
        &state_file,
        &["context", "show", "--context", ":shop"],
    );
    assert_eq!(snapshot["revision"], 4);
    assert_eq!(
        snapshot["connections"]
            .as_array()
            .unwrap()
            .iter()
            .map(|connection| connection["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["browser", "server"]
    );
    assert_eq!(
        snapshot["breakpoints"][0]["sourcePath"],
        "file:///workspace/shared/validation.ts"
    );
    assert_eq!(snapshot["breakpoints"][0]["status"], "pending");

    let current_view = run_human_in(
        &cli,
        &service,
        &state_file,
        &std::env::current_dir().unwrap(),
        &["daemon", "view"],
    );
    assert_success(
        &["daemon", "view"],
        current_view.0,
        &current_view.1,
        &current_view.2,
    );
    let current_view = String::from_utf8(current_view.1).unwrap();
    assert!(current_view.contains("dbgjs daemon view â€” context shop"));
    assert!(current_view.contains("Connection browser disconnected"));
    assert!(current_view.contains("Connection server disconnected"));

    let all_view = run_human_in(
        &cli,
        &service,
        &state_file,
        &std::env::current_dir().unwrap(),
        &["daemon", "view", "--all-contexts"],
    );
    assert_success(
        &["daemon", "view", "--all-contexts"],
        all_view.0,
        &all_view.1,
        &all_view.2,
    );
    assert!(
        String::from_utf8(all_view.1)
            .unwrap()
            .contains("dbgjs daemon view â€” all contexts")
    );

    let conflicting_scope = run_human_in(
        &cli,
        &service,
        &state_file,
        &std::env::current_dir().unwrap(),
        &["daemon", "view", "--context", ":shop", "--all-contexts"],
    );
    assert!(!conflicting_scope.0.success());
    assert!(
        String::from_utf8_lossy(&conflicting_scope.2)
            .contains("--context and --all-contexts are mutually exclusive"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&conflicting_scope.2)
    );

    let stopped = run_json(&cli, &service, &state_file, &["service", "stop"]);
    assert_eq!(stopped, Value::Bool(true));
    wait_until_removed(&state_file);
    cleanup_persistent_state(&state_file);
    cleanup.disarm();
}

#[test]
fn cli_persists_ordered_source_formatting_rules() {
    let state_file = std::env::temp_dir().join(format!(
        "dbgjs-source-formatting-{}-{}.json",
        std::process::id(),
        unique_suffix()
    ));
    let cli = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs"));
    let service = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs-service"));
    let cleanup = ServiceCleanup::new(cli.clone(), service.clone(), state_file.clone());
    run_json(
        &cli,
        &service,
        &state_file,
        &["context", "create", ":formatting", "Formatting", "--set"],
    );

    let mut transcript = String::new();
    let commands: &[(&[&str], &str)] = &[
        (
            &["source", "formatting", "get"],
            "dbgjs source formatting get",
        ),
        (
            &["source", "formatting", "set", "auto"],
            "dbgjs source formatting set auto",
        ),
        (
            &[
                "source",
                "formatting",
                "rule",
                "add",
                "--mode",
                "off",
                "--url",
                "**/vendor/**",
            ],
            "dbgjs source formatting rule add --mode off --url '**/vendor/**'",
        ),
        (
            &[
                "source",
                "formatting",
                "rule",
                "add",
                "--mode",
                "on",
                "--target",
                "page-*",
                "--url",
                "**/*.min.js",
            ],
            "dbgjs source formatting rule add --mode on --target 'page-*' --url '**/*.min.js'",
        ),
        (
            &["source", "formatting", "rule", "remove", "fmt-1"],
            "dbgjs source formatting rule remove fmt-1",
        ),
    ];
    for (arguments, rendered) in commands {
        transcript.push_str("$ ");
        transcript.push_str(rendered);
        transcript.push('\n');
        transcript.push_str(&run_human(&cli, &service, &state_file, arguments));
    }
    assert_eq!(
        transcript,
        include_str!("../../../tests/transcripts/source-formatting.txt")
    );

    run_json(&cli, &service, &state_file, &["service", "stop"]);
    wait_until_removed(&state_file);
    cleanup_persistent_state(&state_file);
    cleanup.disarm();
}

#[test]
fn process_commands_use_the_service_recorded_for_an_explicit_context() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let state_file = root.join("service.json");
    let cli = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs"));
    let service = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs-service"));
    let endpoint = format!(
        "cmd-stdio:?argv={}&argv=--stdio&argv=--service-id&argv=test%2Fremote",
        percent_encode(service.to_str().unwrap())
    );
    run_json_in(&cli, &service, &state_file, root, &[
        "context", "create", ":remote", "--service-endpoint", &endpoint,
        "--service-id", "test/remote",
    ]);

    for arguments in [
        &["process", "list", "--root", "node", "--context", ":remote"][..],
        &["--context", ":remote", "process", "list", "--vscode"],
    ] {
        assert!(run_json_in(&cli, &service, &state_file, root, arguments).is_array());
    }
    // Each command spawns a fresh stdio service, so `:remote` no longer exists there. Only the
    // recorded remote service can report that; the local daemon was never started.
    let process = format!("p:{}", std::process::id());
    let (status, stdout, stderr) = run_in(&cli, &service, &state_file, root, &[
        "process", "attach", &process, "--context", ":remote",
    ]);
    assert!(!status.success(), "{}", String::from_utf8_lossy(&stdout));
    assert!(
        String::from_utf8_lossy(&stderr).contains("context 'remote' does not exist"),
        "{}",
        String::from_utf8_lossy(&stderr)
    );
    assert!(!state_file.exists(), "the local daemon must not be started");
}

fn percent_encode(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                char::from(byte).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

#[test]
fn service_ensure_starts_the_shared_daemon() {
    let state_file = std::env::temp_dir().join(format!(
        "dbgjs-service-ensure-{}-{}.json",
        std::process::id(),
        unique_suffix()
    ));
    let cli = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs"));
    let service = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs-service"));
    let cleanup = ServiceCleanup::new(cli.clone(), service.clone(), state_file.clone());

    let status = Command::new(&service)
        .args(["--ensure", "--state-file"])
        .arg(&state_file)
        .status()
        .unwrap();
    assert!(
        status.success(),
        "dbgjs-service --ensure failed with {status}"
    );
    assert!(read_endpoint(&state_file).is_ok());

    run_json(&cli, &service, &state_file, &["service", "stop"]);
    wait_until_removed(&state_file);
    cleanup_persistent_state(&state_file);
    cleanup.disarm();
}

#[test]
fn cli_manages_lifecycle_concurrency_and_sources() {
    let state_file = std::env::temp_dir().join(format!(
        "dbgjs-cli-management-{}-{}.json",
        std::process::id(),
        unique_suffix()
    ));
    let source_file = state_file.with_extension("source.ts");
    fs::write(
        &source_file,
        "export const validationValue = 42;\nconsole.log(validationValue);\nvoid validationValue;\n",
    )
    .unwrap();
    let cli = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs"));
    let service = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs-service"));
    let cleanup = ServiceCleanup::new(cli.clone(), service.clone(), state_file.clone());

    run_json(
        &cli,
        &service,
        &state_file,
        &["context", "create", "--context", "managed"],
    );
    let source = source_file.to_string_lossy();
    let configured = run_json(
        &cli,
        &service,
        &state_file,
        &[
            "breakpoint",
            "configure",
            "conditional",
            &source,
            "1",
            "1",
            "--context",
            "managed",
            "--disabled",
            "--condition",
            "validationValue > 0",
            "--expected-revision",
            "1",
            "--request-id",
            "configure-1",
        ],
    );
    assert_eq!(configured["status"], "disabled");
    assert_eq!(configured["condition"], "validationValue > 0");
    let observed = run_json(
        &cli,
        &service,
        &state_file,
        &["events", "--after-revision", "1", "--context", "managed"],
    );
    let observed_items = observed["items"].as_array().unwrap();
    assert_eq!(observed_items.len(), 1);
    assert_eq!(observed_items[0]["snapshot"]["revision"], 2);
    assert_eq!(observed_items[0]["events"][0]["kind"], "breakpoint.updated");

    let repeated = run_json(
        &cli,
        &service,
        &state_file,
        &[
            "breakpoint",
            "configure",
            "conditional",
            &source,
            "1",
            "1",
            "--context",
            "managed",
            "--request-id",
            "configure-1",
        ],
    );
    assert_eq!(repeated, configured);
    let repeated_context = run_json(
        &cli,
        &service,
        &state_file,
        &["context", "show", "--context", "managed"],
    );
    assert_eq!(repeated_context["revision"], 2);

    let matches = run_json(
        &cli,
        &service,
        &state_file,
        &["source", "grep", "validationValue", "--context", "managed"],
    );
    assert_eq!(matches["matches"].as_array().unwrap().len(), 3);
    assert_eq!(matches["omittedMatches"], 0);
    assert_eq!(matches["searchedSources"], 1);
    assert_eq!(matches["searchedContents"], 1);
    assert_eq!(matches["matches"][0]["kind"], "intent");
    assert_eq!(matches["matches"][0]["provenance"], "local file");
    assert_eq!(matches["matches"][0]["matchLength"], 15);
    assert_eq!(
        matches["matches"][0]["contentHash"].as_str().unwrap().len(),
        64
    );
    let bounded_matches = run_json(
        &cli,
        &service,
        &state_file,
        &[
            "source",
            "grep",
            "validationValue",
            "--max-results",
            "1",
            "--context",
            "managed",
        ],
    );
    assert_eq!(bounded_matches["matches"].as_array().unwrap().len(), 1);
    assert_eq!(bounded_matches["omittedMatches"], 2);
    let transcript = run_human(
        &cli,
        &service,
        &state_file,
        &[
            "source",
            "grep",
            "VALIDATIONVALUE",
            "--ignore-case",
            "--path",
            source_file.file_name().unwrap().to_str().unwrap(),
            "--max-results",
            "1",
            "--context-lines",
            "1",
            "--timeout-ms",
            "5000",
            "--context",
            "managed",
        ],
    );
    assert_eq!(
        transcript,
        format!(
            concat!(
                "{source}:1:14\n",
                "  > 1 | export const validationValue = 42;\n",
                "    2 | console.log(validationValue);\n",
                "\n",
                "... 2 additional matches omitted; increase --max-results\n",
                "1 source(s) searched, 0 skipped\n",
            ),
            source = source,
        )
    );
    let source_graph = run_json(
        &cli,
        &service,
        &state_file,
        &["source", "map", "show", "--context", "managed"],
    );
    assert_eq!(source_graph["roots"], serde_json::json!([]));
    assert_eq!(source_graph["nodes"], serde_json::json!([]));
    assert_eq!(source_graph["edges"], serde_json::json!([]));

    let configured_revision = repeated_context["revision"].as_u64().unwrap().to_string();
    let deleted = run_json(
        &cli,
        &service,
        &state_file,
        &[
            "breakpoint",
            "delete",
            "conditional",
            "--context",
            "managed",
            "--expected-revision",
            &configured_revision,
        ],
    );
    assert!(deleted["breakpoints"].as_array().unwrap().is_empty());
    let deleted_revision = deleted["revision"].as_u64().unwrap().to_string();
    run_json(
        &cli,
        &service,
        &state_file,
        &[
            "context",
            "delete",
            "--context",
            "managed",
            "--expected-revision",
            &deleted_revision,
            "--request-id",
            "delete-managed",
        ],
    );
    let repeated_delete = run_json(
        &cli,
        &service,
        &state_file,
        &[
            "context",
            "delete",
            "--context",
            "managed",
            "--request-id",
            "delete-managed",
        ],
    );
    assert_eq!(repeated_delete, Value::Bool(true));

    run_json(&cli, &service, &state_file, &["service", "stop"]);
    wait_until_removed(&state_file);
    cleanup_persistent_state(&state_file);
    let _ = fs::remove_file(source_file);
    cleanup.disarm();
}

#[test]
fn context_intent_survives_service_restart() {
    let state_file = std::env::temp_dir().join(format!(
        "dbgjs-cli-restart-{}-{}.json",
        std::process::id(),
        unique_suffix()
    ));
    let cli = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs"));
    let service = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs-service"));
    let cleanup = ServiceCleanup::new(cli.clone(), service.clone(), state_file.clone());

    let created = run_json(
        &cli,
        &service,
        &state_file,
        &["context", "create", "--context", "shop", "Shop"],
    );
    let first_instance = created["agentInstanceId"].as_str().unwrap().to_owned();
    run_json(
        &cli,
        &service,
        &state_file,
        &[
            "connection",
            "add",
            "ws://127.0.0.1:9229",
            "--context",
            "shop",
            "--connection",
            "server",
        ],
    );
    run_json(
        &cli,
        &service,
        &state_file,
        &[
            "breakpoint",
            "set",
            "shared-validation",
            "file:///workspace/shared/validation.ts",
            "41",
            "--column",
            "1",
            "--context",
            "shop",
        ],
    );
    run_json(&cli, &service, &state_file, &["service", "stop"]);
    wait_until_removed(&state_file);

    let restored = run_json(
        &cli,
        &service,
        &state_file,
        &["context", "show", "--context", "shop"],
    );
    assert_ne!(restored["agentInstanceId"], first_instance);
    assert_eq!(restored["displayName"], "Shop");
    assert_eq!(restored["revision"], 3);
    assert_eq!(restored["connections"][0]["id"], "server");
    assert_eq!(restored["connections"][0]["status"]["kind"], "disconnected");
    assert_eq!(
        restored["breakpoints"][0]["sourcePath"],
        "file:///workspace/shared/validation.ts"
    );
    let history_gap = run_json(
        &cli,
        &service,
        &state_file,
        &["events", "--after-revision", "0", "--context", "shop"],
    );
    assert_eq!(history_gap["kind"], "historyGap");
    assert_eq!(history_gap["oldest_available_revision"], 3);
    assert_eq!(history_gap["current"]["revision"], 3);

    run_json(&cli, &service, &state_file, &["service", "stop"]);
    wait_until_removed(&state_file);
    cleanup_persistent_state(&state_file);
    cleanup.disarm();
}

#[test]
fn piped_output_ends_when_the_client_starts_the_service() {
    let state_file = std::env::temp_dir().join(format!(
        "dbgjs-cli-piped-{}-{}.json",
        std::process::id(),
        unique_suffix()
    ));
    let cli = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs"));
    let service = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs-service"));
    let cleanup = ServiceCleanup::new(cli.clone(), service.clone(), state_file.clone());

    let mut child = Command::new(&cli)
        .args(["context", "list"])
        .env("DBGJS_SERVICE_EXE", &service)
        .env("DBGJS_SERVICE_STATE", &state_file)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut output = Vec::new();
        let _ = sender.send(stdout.read_to_end(&mut output).map(|_| output));
    });
    // The reader only sees end of file once every holder of the pipe's write end exits.
    let output = receiver
        .recv_timeout(Duration::from_secs(60))
        .expect("the started service must not keep the client's stdout pipe open")
        .unwrap();
    assert!(child.wait().unwrap().success());
    assert!(String::from_utf8_lossy(&output).contains("context"));

    run_json(&cli, &service, &state_file, &["service", "stop"]);
    wait_until_removed(&state_file);
    cleanup_persistent_state(&state_file);
    cleanup.disarm();
}

#[test]
fn corrupt_persistence_reports_an_actionable_startup_error() {
    let state_file = std::env::temp_dir().join(format!(
        "dbgjs-cli-corrupt-{}-{}.json",
        std::process::id(),
        unique_suffix()
    ));
    let cli = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs"));
    let service = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs-service"));
    fs::write(persistent_state_file(&state_file), b"{not-json").unwrap();

    let output = Command::new(&cli)
        .args(["context", "list"])
        .env("DBGJS_SERVICE_EXE", &service)
        .env("DBGJS_SERVICE_STATE", &state_file)
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("service failed during startup"),
        "unexpected stderr: {stderr}"
    );
    assert!(
        startup_error_file(&state_file).exists(),
        "service should preserve its startup diagnostic"
    );
    assert!(
        !state_file.exists(),
        "a failed startup must not publish an endpoint"
    );
    cleanup_persistent_state(&state_file);
    let _ = fs::remove_file(state_file.with_extension("startup.lock"));
}

#[test]
fn cli_resolves_canonical_target_and_queries_capture_offline() {
    let Ok(mut node) = Command::new("node")
        .args([
            "-e",
            "const vm=require('node:vm');vm.runInThisContext(\"globalThis.lateSource=function(){return 'lateSourceNeedle';};\",{filename:'https://fixtures.test/late.min.js'});vm.runInThisContext(\"globalThis.formatFirst=function(){return 'formattedFirstNeedle';};\",{filename:'https://fixtures.test/format-first.min.js'});const inspector=require('node:inspector');inspector.open(0,'127.0.0.1',false);console.log(inspector.url());setInterval(()=>{},1000)",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };
    let endpoint = {
        let mut line = String::new();
        BufReader::new(node.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        line.trim().to_owned()
    };
    assert!(endpoint.starts_with("ws://"), "{endpoint}");
    let _node = ChildCleanup(node);
    let Ok(mut second_node) = Command::new("node")
        .args([
            "-e",
            "const inspector=require('node:inspector');inspector.open(0,'127.0.0.1',false);console.log(inspector.url());setInterval(()=>{},1000)",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };
    let second_endpoint = {
        let mut line = String::new();
        BufReader::new(second_node.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        line.trim().to_owned()
    };
    assert!(second_endpoint.starts_with("ws://"), "{second_endpoint}");
    let _second_node = ChildCleanup(second_node);

    let suffix = unique_suffix();
    let context_id = format!("identity-e2e-{suffix}");
    let context = format!(":{context_id}");
    let state_file = std::env::current_dir()
        .unwrap()
        .join("target")
        .join(format!("dbgjs-identity-e2e-{suffix}.json"));
    let cli = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs"));
    let service = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs-service"));
    let cleanup = ServiceCleanup::new(cli.clone(), service.clone(), state_file.clone());

    run_json(
        &cli,
        &service,
        &state_file,
        &["context", "create", "--context", &context],
    );
    let connected = run_json(
        &cli,
        &service,
        &state_file,
        &[
            "connection",
            "add",
            "--node-inspector",
            &endpoint,
            "--connection",
            "runtime-a",
            "--context",
            &context,
            "--connect",
        ],
    );
    assert_eq!(connected["connections"][0]["generation"], 1);
    assert_eq!(
        connected["connections"][0]["targets"][0]["targetId"],
        "$node-root:runtime-a"
    );
    run_json(
        &cli,
        &service,
        &state_file,
        &[
            "target",
            "attach",
            "--context",
            &context,
            "--target",
            "$node-root:runtime-a",
        ],
    );
    let connected = run_json(
        &cli,
        &service,
        &state_file,
        &[
            "connection",
            "add",
            "--node-inspector",
            &second_endpoint,
            "--connection",
            "runtime-b",
            "--context",
            &context,
            "--connect",
        ],
    );
    let targets = connected["targetForest"].as_array().unwrap();
    assert!(targets.iter().any(|target| {
        target["connectionId"] == "runtime-a"
            && target["target"]["targetId"] == "$node-root:runtime-a"
    }));
    assert!(targets.iter().any(|target| {
        target["connectionId"] == "runtime-b"
            && target["target"]["targetId"] == "$node-root:runtime-b"
    }));
    run_json(
        &cli,
        &service,
        &state_file,
        &[
            "target",
            "attach",
            "--context",
            &context,
            "--target",
            "$node-root:runtime-b",
        ],
    );
    let ambiguous = run_in(
        &cli,
        &service,
        &state_file,
        &std::env::current_dir().unwrap(),
        &["target", "show", "--context", &context, "--target", "node"],
    );
    assert!(!ambiguous.0.success());
    let ambiguity = String::from_utf8_lossy(&ambiguous.2);
    assert!(
        ambiguity.contains("runtime-a/$node-root:runtime-a@1"),
        "{ambiguity}"
    );
    assert!(
        ambiguity.contains("runtime-b/$node-root:runtime-b@1"),
        "{ambiguity}"
    );

    let sources = run_json(
        &cli,
        &service,
        &state_file,
        &[
            "source",
            "list",
            "--path",
            "late.min.js",
            "--context",
            &context,
        ],
    );
    assert!(
        sources
            .as_array()
            .is_some_and(|sources| !sources.is_empty()),
        "{sources}"
    );
    let searched = run_json(
        &cli,
        &service,
        &state_file,
        &[
            "source",
            "grep",
            "lateSourceNeedle",
            "--path",
            "late.min.js",
            "--context",
            &context,
        ],
    );
    assert!(
        searched["searchedSources"].as_u64().unwrap() > 0,
        "{searched}"
    );
    assert_eq!(searched["skippedSources"], 0);
    assert!(!searched["matches"].as_array().unwrap().is_empty());

    run_json(
        &cli,
        &service,
        &state_file,
        &["source", "formatting", "set", "on", "--context", &context],
    );
    let formatted = run_json(
        &cli,
        &service,
        &state_file,
        &[
            "source",
            "show",
            "https://fixtures.test/format-first.min.js",
            "--view",
            "formatted",
            "--context",
            &context,
        ],
    );
    assert_eq!(
        formatted["path"],
        "https://fixtures.test/format-first.min.js?formatted"
    );
    assert!(
        formatted["content"]
            .as_str()
            .unwrap()
            .contains("formattedFirstNeedle")
    );
    assert!(formatted["totalLines"].as_u64().unwrap() > 1);
    let searched = run_json(
        &cli,
        &service,
        &state_file,
        &[
            "source",
            "grep",
            "formattedFirstNeedle",
            "--path",
            "format-first.min.js",
            "--view",
            "formatted",
            "--context",
            &context,
        ],
    );
    assert!(
        searched["matches"]
            .as_array()
            .unwrap()
            .iter()
            .any(|matched| {
                matched["path"] == "https://fixtures.test/format-first.min.js?formatted"
            }),
        "{searched}"
    );

    let evaluated = run_json(
        &cli,
        &service,
        &state_file,
        &[
            "target",
            "eval",
            "6 * 7",
            "--context",
            &context,
            "--target",
            "$node-root:runtime-a",
        ],
    );
    assert_eq!(evaluated, 42);
    for selector in [
        "runtime-a/$node-root:runtime-a",
        "runtime-a/$node-root:runtime-a@1",
    ] {
        run_json(
            &cli,
            &service,
            &state_file,
            &[
                "target",
                "show",
                "--context",
                &context,
                "--target",
                selector,
            ],
        );
        let attach = run_json(
            &cli,
            &service,
            &state_file,
            &[
                "target",
                "attach",
                "--context",
                &context,
                "--target",
                selector,
            ],
        );
        assert_eq!(attach["outcome"], "reused", "{attach}");
        let result = run_json(
            &cli,
            &service,
            &state_file,
            &[
                "target",
                "eval",
                "6 * 7",
                "--context",
                &context,
                "--target",
                selector,
            ],
        );
        assert_eq!(result, 42);
    }
    for expression in [
        "'x'.repeat(4096)",
        "JSON.stringify({text:'x'.repeat(4096)})",
    ] {
        let full = run_json(
            &cli,
            &service,
            &state_file,
            &[
                "target",
                "eval",
                expression,
                "--full",
                "--context",
                &context,
                "--target",
                "runtime-a/$node-root:runtime-a@1",
            ],
        );
        let expected = if expression.starts_with("JSON") {
            serde_json::json!({"text": "x".repeat(4096)}).to_string()
        } else {
            "x".repeat(4096)
        };
        assert_eq!(full, expected);
        assert!(!contains_reference(&full));
        let bounded = run_json(
            &cli,
            &service,
            &state_file,
            &[
                "target",
                "eval",
                expression,
                "--max-preview-length",
                "200",
                "--context",
                &context,
                "--target",
                "runtime-a/$node-root:runtime-a",
            ],
        );
        assert_eq!(bounded["$dbgjs"]["truncated"], true);
    }
    let truncated = run_human_in(
        &cli,
        &service,
        &state_file,
        &std::env::current_dir().unwrap(),
        &[
            "target",
            "eval",
            "'x'.repeat(20000)",
            "--context",
            &context,
            "--target",
            "runtime-a/$node-root:runtime-a",
        ],
    );
    assert!(truncated.0.success());
    assert!(String::from_utf8_lossy(&truncated.1).contains("truncated"));
    run_json(
        &cli,
        &service,
        &state_file,
        &[
            "profile",
            "start",
            "--context",
            &context,
            "--target",
            "$node-root:runtime-a",
        ],
    );
    run_json(
        &cli,
        &service,
        &state_file,
        &[
            "target",
            "eval",
            "(()=>{const end=Date.now()+50;let value=0;while(Date.now()<end){value++}return value})()",
            "--context",
            &context,
            "--target",
            "$node-root:runtime-a",
        ],
    );
    run_json(
        &cli,
        &service,
        &state_file,
        &[
            "profile",
            "stop",
            "--id",
            "offline-profile",
            "--context",
            &context,
            "--target",
            "$node-root:runtime-a",
        ],
    );
    let coverage_started = run_human_in(
        &cli,
        &service,
        &state_file,
        &std::env::current_dir().unwrap(),
        &[
            "coverage",
            "start",
            "--context",
            &context,
            "--target",
            "$node-root:runtime-a",
        ],
    );
    assert_success(
        &["coverage", "start"],
        coverage_started.0,
        &coverage_started.1,
        &coverage_started.2,
    );
    let duplicate = run_in(
        &cli,
        &service,
        &state_file,
        &std::env::current_dir().unwrap(),
        &[
            "coverage",
            "capture",
            "--id",
            "offline-profile",
            "--context",
            &context,
            "--target",
            "$node-root:runtime-a",
        ],
    );
    assert!(!duplicate.0.success());
    assert!(
        String::from_utf8_lossy(&duplicate.2).contains("capture 'offline-profile' already exists")
    );
    run_json(
        &cli, &service, &state_file,
        &["target", "eval", "lateSource()", "--context", &context, "--target", "$node-root:runtime-a"],
    );
    let named_coverage = run_json(
        &cli, &service, &state_file,
        &["coverage", "capture", "--id", "named-coverage", "--context", &context, "--target", "$node-root:runtime-a"],
    );
    assert_eq!(named_coverage["captureId"], "named-coverage");
    assert!(named_coverage["sources"].as_array().unwrap().iter().any(|source| {
        source["generatedUrl"] == "https://fixtures.test/late.min.js"
            && source["provenance"]["url"] == source["generatedUrl"]
            && source["functions"].as_array().unwrap().iter().any(|function| {
                function["name"] == "globalThis.lateSource"
                    && function["ranges"].as_array().is_some_and(|ranges| {
                        ranges.iter().any(|range| range["count"].as_u64().is_some_and(|count| count > 0))
                    })
                    && function["effectiveRanges"].as_array().is_some_and(Vec::is_empty)
                    && function["authoredLocation"].is_null()
            })
    }), "named capture must retain raw ranges and cheap provenance: {named_coverage}");
    let named_view = run_json(
        &cli, &service, &state_file,
        &["coverage", "show", "named-coverage", "--context", &context],
    );
    assert!(named_view["sources"].as_array().unwrap().iter().any(|source| {
        source["generatedUrl"] == "https://fixtures.test/late.min.js"
            && source["functions"].as_array().unwrap().iter().any(|function| {
                function["name"] == "globalThis.lateSource"
                    && function["effectiveRanges"].as_array().is_some_and(|ranges| !ranges.is_empty())
            })
    }), "named coverage view must compute effective ranges: {named_view}");
    let coverage_stopped = run_human_in(
        &cli,
        &service,
        &state_file,
        &std::env::current_dir().unwrap(),
        &[
            "coverage",
            "stop",
            "--context",
            &context,
            "--target",
            "$node-root:runtime-a",
        ],
    );
    assert_success(
        &["coverage", "stop"],
        coverage_stopped.0,
        &coverage_stopped.1,
        &coverage_stopped.2,
    );
    let first_stopped = run_json(
        &cli, &service, &state_file,
        &["coverage", "show", ".", "--context", &context],
    );
    let first_stopped_id = first_stopped["captureId"].as_str().unwrap().to_owned();
    assert!(first_stopped_id.starts_with("cov-"), "{first_stopped_id}");
    run_human(
        &cli, &service, &state_file,
        &["coverage", "start", "--context", &context, "--target", "$node-root:runtime-b"],
    );
    run_json(
        &cli, &service, &state_file,
        &["target", "eval", "6 * 7", "--context", &context, "--target", "$node-root:runtime-b"],
    );
    let second_stopped = run_json(
        &cli, &service, &state_file,
        &["coverage", "stop", "--id", "main-final", "--context", &context, "--target", "$node-root:runtime-b"],
    );
    assert_eq!(second_stopped["captureId"], "main-final");
    run_json(
        &cli,
        &service,
        &state_file,
        &[
            "heap",
            "capture",
            "--id",
            "offline-heap",
            "--context",
            &context,
            "--target",
            "$node-root:runtime-b",
        ],
    );
    run_json(
        &cli, &service, &state_file,
        &["target", "attach", "--context", &context,
          "--target", "$node-root:runtime-b", "--set"],
    );
    let capture_directory = persistent_state_file(&state_file).with_extension("captures");
    let heap_files = heap_capture_files(&capture_directory);
    assert_eq!(heap_files.len(), 1, "{heap_files:?}");
    let payload_files = capture_payload_files(&capture_directory);
    assert_eq!(payload_files.len(), 5, "{payload_files:?}");
    assert!(payload_files.iter().any(|path| {
        path.file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(".cpuprofile.json")
    }));
    assert!(payload_files.iter().any(|path| {
        path.file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(".coverage.json")
    }));
    let persisted: serde_json::Value =
        serde_json::from_slice(&fs::read(persistent_state_file(&state_file)).unwrap()).unwrap();
    assert_eq!(persisted["schemaVersion"], 6);
    assert!(
        persisted["captures"]
            .as_array()
            .unwrap()
            .iter()
            .all(|capture| {
                capture["payload"]["path"].is_string()
                    && capture["payload"]["sha256"].is_string()
                    && capture["payload"]["byteLen"].is_number()
                    && capture["payload"].get("kind").is_none()
            })
    );
    run_json(
        &cli,
        &service,
        &state_file,
        &[
            "connection",
            "disconnect",
            "--context",
            &context,
            "--connection",
            "runtime-a",
        ],
    );
    run_json(
        &cli,
        &service,
        &state_file,
        &[
            "connection",
            "disconnect",
            "--context",
            &context,
            "--connection",
            "runtime-b",
        ],
    );
    run_json(&cli, &service, &state_file, &["service", "stop"]);
    wait_until_removed(&state_file);

    let captures = run_json(
        &cli,
        &service,
        &state_file,
        &["capture", "list", "--context", &context],
    );
    for selector in [".", ".1"] {
        let latest = run_json(
            &cli, &service, &state_file,
            &["coverage", "show", selector, "--context", &context],
        );
        assert_eq!(latest["captureId"], "main-final");
    }
    let previous = run_json(
        &cli, &service, &state_file,
        &["coverage", "show", ".2", "--context", &context],
    );
    assert_eq!(previous["captureId"], first_stopped_id);
    let target_latest = run_json(
        &cli, &service, &state_file,
        &["coverage", "show", ".", "--target", "$node-root:runtime-a", "--context", &context],
    );
    assert_eq!(target_latest["captureId"], first_stopped_id);
    let named_offline = run_json(
        &cli, &service, &state_file,
        &["coverage", "show", "named-coverage", "--path-glob", "**/late.min.js*", "--context", &context],
    );
    assert_eq!(named_offline["captureId"], "named-coverage");
    assert!(!named_offline["sources"].as_array().unwrap().is_empty(), "{named_offline}");
    for (command, capture) in [("coverage", "named-coverage"), ("profile", "offline-profile")] {
        let snapshot = run_json(
            &cli, &service, &state_file,
            &[command, "show", capture, "--context", &context],
        );
        assert!(!snapshot["projectionDiagnostics"].as_array().unwrap().is_empty(), "{snapshot}");
        let arguments = [command, "show", capture, "--max-lines", "3", "--context", &context];
        let (status, stdout, stderr) = run_human_in(
            &cli, &service, &state_file, &std::env::current_dir().unwrap(), &arguments,
        );
        assert_success(&arguments, status, &stdout, &stderr);
        let stdout = String::from_utf8(stdout).unwrap();
        let stderr = String::from_utf8(stderr).unwrap();
        assert!(stdout.lines().count() <= 3, "{stdout}");
        if command == "coverage" {
            let summary = stdout.lines().find(|line| line.contains("(hit lines)")).unwrap();
            let hit_lines = summary.find("HL (hit lines)").unwrap();
            let run_lines = summary.find("RL (run lines)").unwrap();
            assert!(hit_lines < run_lines, "{summary}");
        }
        assert!(!stdout.contains("Projection unavailable"), "{stdout}");
        assert_eq!(stderr.lines().filter(|line| line.starts_with("Projection unavailable:")).count(), 1, "{stderr}");
        assert!(stderr.contains("--json"), "{stderr}");
    }
    let profile = captures
        .as_array()
        .unwrap()
        .iter()
        .find(|capture| capture["name"] == "offline-profile")
        .unwrap();
    assert_eq!(profile["kind"], "cpuProfile");
    assert_eq!(profile["targetId"], "$node-root:runtime-a");
    assert_eq!(profile["connectionId"], "runtime-a");
    assert_eq!(profile["connectionGeneration"], 1);
    assert_eq!(profile["contextId"], context_id);
    assert!(
        profile["storageId"]
            .as_str()
            .is_some_and(|storage_id| !storage_id.is_empty())
    );
    let shown = run_json(
        &cli,
        &service,
        &state_file,
        &["capture", "show", "offline-profile", "--context", &context],
    );
    assert_eq!(shown, *profile);
    let without_analysis_timing = |text: &str| {
        text.lines()
            .filter(|line| !line.starts_with("Analysis ") && !line.starts_with("Total "))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    for (name, command, limit) in [
        ("named-coverage", ["coverage", "show"], 300),
        ("offline-profile", ["profile", "show"], 80),
        ("offline-heap", ["heap", "classes"], 300),
    ] {
        let rendered = run_human(
            &cli, &service, &state_file,
            &["capture", "show", name, "--context", &context],
        );
        let expected = run_human(
            &cli, &service, &state_file,
            &[command[0], command[1], name, "--context", &context],
        );
        assert_eq!(
            without_analysis_timing(&rendered),
            without_analysis_timing(&expected),
            "capture show must reuse the {name} renderer",
        );
        assert!(!rendered.is_empty());
        assert!(rendered.lines().count() <= limit, "{name}: {rendered}");
        assert!(!rendered.contains("storage="), "{rendered}");
        let metadata = run_json(
            &cli, &service, &state_file,
            &["capture", "show", name, "--context", &context],
        );
        assert_eq!(
            &metadata,
            captures.as_array().unwrap().iter().find(|capture| capture["name"] == name).unwrap(),
            "JSON capture show must retain the catalog metadata contract",
        );
    }
    for (selector, command, name) in [
        (".", ["heap", "classes"], "offline-heap"),
        (".1", ["heap", "classes"], "offline-heap"),
        (".2", ["coverage", "show"], "main-final"),
    ] {
        let rendered = run_human(
            &cli, &service, &state_file,
            &["capture", "show", selector, "--context", &context],
        );
        let expected = run_human(
            &cli, &service, &state_file,
            &[command[0], command[1], name, "--context", &context],
        );
        assert_eq!(
            without_analysis_timing(&rendered),
            without_analysis_timing(&expected),
            "{selector} must resolve across all capture kinds",
        );
    }
    let missing = run_human_in(
        &cli, &service, &state_file, &std::env::current_dir().unwrap(),
        &["capture", "show", "missing-capture", "--context", &context],
    );
    assert!(!missing.0.success());
    assert!(missing.1.is_empty());
    assert!(String::from_utf8_lossy(&missing.2).contains("does not exist"));
    let offline_profile = run_json(
        &cli,
        &service,
        &state_file,
        &[
            "profile",
            "show",
            "offline-profile",
            "--max-lines",
            "3",
            "--context",
            &context,
        ],
    );
    assert!(
        !offline_profile["functions"].as_array().unwrap().is_empty(),
        "{offline_profile}"
    );
    assert!(
        !offline_profile["samples"].as_array().unwrap().is_empty()
            && !offline_profile["timeDeltasMicros"].as_array().unwrap().is_empty(),
        "stored profile must retain raw samples: {offline_profile}"
    );
    assert!(
        offline_profile["functions"].as_array().unwrap().iter().any(|function| {
            function["sampleCount"].as_u64().is_some_and(|count| count > 0)
                && function["selfTimeMicros"].as_u64().is_some_and(|time| time > 0)
        }),
        "stored view must aggregate samples into timed functions: {offline_profile}"
    );
    let heap = captures
        .as_array()
        .unwrap()
        .iter()
        .find(|capture| capture["name"] == "offline-heap")
        .unwrap();
    assert_eq!(heap["targetId"], "$node-root:runtime-b");
    assert_eq!(heap["connectionId"], "runtime-b");
    let partial_scope_nodes = run_json(
        &cli, &service, &state_file,
        &[
            "heap", "select", "offline-heap", "--type", "object", "--limit", "1",
            "--context", &context,
        ],
    );
    assert_eq!(partial_scope_nodes["nodes"].as_array().unwrap().len(), 1);
    let offline_nodes = run_json(
        &cli, &service, &state_file,
        &[
            "heap", "select", "offline-heap", "--type", "object", "--limit", "1",
            "--context", &context, "--connection", "runtime-b",
            "--target", "$node-root:runtime-b",
        ],
    );
    assert_eq!(offline_nodes["nodes"].as_array().unwrap().len(), 1);
    let offline_promises = run_json(
        &cli, &service, &state_file,
        &[
            "promise", "list", "offline-heap", "--limit", "1",
            "--context", &context, "--connection", "runtime-b",
            "--target", "$node-root:runtime-b",
        ],
    );
    assert_eq!(offline_promises["captureId"], "offline-heap");
    run_json(
        &cli,
        &service,
        &state_file,
        &["capture", "delete", "offline-heap", "--context", &context],
    );
    assert!(!heap_files[0].exists());

    let transcript = "\
$ dbgjs target show --context <context> --target node
error: target selector 'node' is ambiguous: runtime-a/<node-a>@1, runtime-b/<node-b>@1
$ dbgjs target eval '6 * 7' --context <context> --target <canonical-id>
42
$ dbgjs profile stop --id offline-profile --context <context> --target <canonical-id>
capture registered context-wide; payload externalized from service state
$ dbgjs coverage capture --id offline-profile --context <context> --target <canonical-id>
error: capture 'offline-profile' already exists in context
$ dbgjs heap capture --id offline-heap --context <context> --target <node-b>
capture reserved before storage
$ dbgjs connection disconnect --context <context> --connection runtime-a
$ dbgjs connection disconnect --context <context> --connection runtime-b
$ dbgjs service stop
$ dbgjs --json capture show offline-profile --context <context>
kind=cpuProfile owner=runtime-a/<node-a>@1
$ dbgjs profile show offline-profile --context <context>
offline query succeeded
$ dbgjs capture delete offline-heap --context <context>
catalog persisted, then immutable heap storage removed
";
    print!("{transcript}");
    assert_eq!(
        transcript,
        include_str!("../../../tests/transcripts/context-global-identities.txt")
    );

    run_json(&cli, &service, &state_file, &["service", "stop"]);
    wait_until_removed(&state_file);
    cleanup_persistent_state(&state_file);
    let _ = fs::remove_dir_all(persistent_state_file(&state_file).with_extension("captures"));
    cleanup.disarm();
}

#[test]
fn cli_service_connects_to_live_cdp() {
    let Ok(endpoint) = std::env::var("CDP_WS_ENDPOINT") else {
        return;
    };
    let state_file = std::env::current_dir()
        .unwrap()
        .join("target")
        .join(format!(
            "dbgjs-cli-live-{}-{}.json",
            std::process::id(),
            unique_suffix()
        ));
    let cli = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs"));
    let service = PathBuf::from(env!("CARGO_BIN_EXE_dbgjs-service"));
    let cleanup = ServiceCleanup::new(cli.clone(), service.clone(), state_file.clone());

    run_json(
        &cli,
        &service,
        &state_file,
        &["context", "create", "--context", "live-browser"],
    );
    run_json(
        &cli,
        &service,
        &state_file,
        &[
            "connection",
            "add",
            &endpoint,
            "--context",
            "live-browser",
            "--connection",
            "browser",
        ],
    );
    let connected = run_json(
        &cli,
        &service,
        &state_file,
        &[
            "connection",
            "connect",
            "--context",
            "live-browser",
            "--connection",
            "browser",
        ],
    );

    assert_eq!(connected["connections"][0]["status"]["kind"], "connected");
    assert!(
        connected["connections"][0]["status"]["product"]
            .as_str()
            .is_some_and(|product| !product.is_empty())
    );
    assert!(
        connected["connections"][0]["status"]["protocolVersion"]
            .as_str()
            .is_some_and(|version| !version.is_empty())
    );
    assert!(
        connected["connections"][0]["targets"]
            .as_array()
            .is_some_and(|targets| targets.iter().any(|target| target["targetType"] == "page"))
    );
    let target_id = connected["connections"][0]["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|target| target["targetType"] == "page")
        .unwrap()["targetId"]
        .as_str()
        .unwrap()
        .to_owned();
    let resolved_context_id = connected["id"].as_str().unwrap().to_owned();

    let positional_eval = run_json(
        &cli,
        &service,
        &state_file,
        &[
            "target",
            "eval",
            "6 * 7",
            "--context",
            "live-browser",
            "--connection",
            "browser",
            "--target",
            &target_id,
        ],
    );
    assert_eq!(positional_eval, 42);

    let stdin_eval = run_json_with_stdin(
        &cli,
        &service,
        &state_file,
        &[
            "target",
            "eval",
            "-",
            "--context",
            "live-browser",
            "--connection",
            "browser",
            "--target",
            &target_id,
        ],
        b"40\n  + 2\n",
    );
    assert_eq!(stdin_eval, 42);

    let bounded_eval = run_json(
        &cli,
        &service,
        &state_file,
        &[
            "target",
            "eval",
            "Object.fromEntries(Array.from({ length: 50 }, (_, index) => [`p${index}`, index]))",
            "--context",
            "live-browser",
            "--connection",
            "browser",
            "--target",
            &target_id,
        ],
    );
    assert!(bounded_eval["properties"].as_array().unwrap().len() <= 20);
    assert_eq!(bounded_eval["propertiesTruncated"], true);
    assert!(!contains_reference(&bounded_eval));

    let pending_logpoint = run_json(
        &cli,
        &service,
        &state_file,
        &[
            "target",
            "logpoint",
            "view-pending",
            "file:///workspace/not-loaded.ts",
            "1",
            "1",
            "'view'",
            "--context",
            "live-browser",
            "--connection",
            "browser",
            "--target",
            &target_id,
        ],
    );
    assert_eq!(
        pending_logpoint["breakpoints"][0]["status"]["kind"],
        "waitingForScript"
    );
    let daemon_view = run_human_in(
        &cli,
        &service,
        &state_file,
        &std::env::current_dir().unwrap(),
        &["daemon", "view", "--context", "live-browser"],
    );
    assert_success(
        &["daemon", "view", "--context", "live-browser"],
        daemon_view.0,
        &daemon_view.1,
        &daemon_view.2,
    );
    let daemon_view = normalize_daemon_view(
        &String::from_utf8(daemon_view.1).unwrap(),
        &resolved_context_id,
        &target_id,
    );
    let daemon_transcript = format!("$ dbgjs daemon view --context live-browser\n{daemon_view}");
    print!("{daemon_transcript}");
    assert_eq!(
        daemon_transcript,
        include_str!("../../../tests/transcripts/daemon-view.txt")
    );

    let ambiguous = run_in(
        &cli,
        &service,
        &state_file,
        &std::env::current_dir().unwrap(),
        &[
            "target",
            "eval",
            "-",
            "6 * 7",
            "--context",
            "live-browser",
            "--connection",
            "browser",
            "--target",
            &target_id,
        ],
    );
    assert!(!ambiguous.0.success());
    assert!(String::from_utf8_lossy(&ambiguous.2).contains("use '-' alone to read from stdin"));

    let long_value = "x".repeat(140);
    let setup_expression = format!(
        "globalThis.__dbgjsConsistentValue = {{ short: 'ok', long: '{long_value}', nested: {{ answer: 42 }} }}"
    );
    let eval_json = run_json(
        &cli,
        &service,
        &state_file,
        &[
            "target",
            "eval",
            &setup_expression,
            "--context",
            "live-browser",
            "--connection",
            "browser",
            "--target",
            &target_id,
        ],
    );
    let value_json = run_json(
        &cli,
        &service,
        &state_file,
        &[
            "value",
            "globalThis.__dbgjsConsistentValue",
            "--context",
            "live-browser",
            "--connection",
            "browser",
            "--target",
            &target_id,
        ],
    );
    assert_eq!(
        value_presentation(&eval_json),
        value_presentation(&redact_references(value_json.clone()))
    );
    assert!(!contains_reference(&eval_json));
    let long_property = eval_json["properties"]
        .as_array()
        .unwrap()
        .iter()
        .find(|property| property["name"] == "long")
        .unwrap();
    assert!(
        long_property["value"]["preview"]
            .as_str()
            .unwrap()
            .chars()
            .count()
            <= 120
    );
    assert_eq!(long_property["value"]["truncated"], true);

    let eval_human = run_human_in(
        &cli,
        &service,
        &state_file,
        &std::env::current_dir().unwrap(),
        &[
            "target",
            "eval",
            "globalThis.__dbgjsConsistentValue",
            "--context",
            "live-browser",
            "--connection",
            "browser",
            "--target",
            &target_id,
        ],
    );
    assert_success(
        &["target", "eval", "globalThis.__dbgjsConsistentValue"],
        eval_human.0,
        &eval_human.1,
        &eval_human.2,
    );
    let value_human = run_human_in(
        &cli,
        &service,
        &state_file,
        &std::env::current_dir().unwrap(),
        &[
            "value",
            "globalThis.__dbgjsConsistentValue",
            "--context",
            "live-browser",
            "--connection",
            "browser",
            "--target",
            &target_id,
        ],
    );
    assert_success(
        &["value", "globalThis.__dbgjsConsistentValue"],
        value_human.0,
        &value_human.1,
        &value_human.2,
    );
    let eval_rendering = normalize_value_rendering(&String::from_utf8(eval_human.1).unwrap());
    let value_rendering = normalize_value_rendering(&String::from_utf8(value_human.1).unwrap());
    assert_eq!(eval_rendering, value_rendering);
    let transcript = format!(
        "$ dbgjs target eval globalThis.__dbgjsConsistentValue\n{eval_rendering}\
         $ dbgjs value globalThis.__dbgjsConsistentValue\n{value_rendering}\
         equivalent bounded rendering: yes\n\
         target eval raw references exposed: no\n"
    );
    print!("{transcript}");
    assert_eq!(
        transcript,
        include_str!("../../../tests/transcripts/consistent-values.txt")
    );

    let connections = run_json(
        &cli,
        &service,
        &state_file,
        &[
            "connection",
            "list",
            "--context",
            "live-browser",
            "--status",
            "connected",
            "--kind",
            "direct-cdp",
        ],
    );
    assert_eq!(connections["contextId"], connected["id"]);
    assert!(connections["revision"].as_u64().unwrap() >= connected["revision"].as_u64().unwrap());
    assert_eq!(connections["connections"][0]["id"], "browser");
    assert!(
        connections["connections"][0]["targetCount"]
            .as_u64()
            .is_some_and(|count| count >= 1)
    );
    assert_eq!(connections["connections"][0]["status"]["kind"], "connected");

    let targets = run_json(
        &cli,
        &service,
        &state_file,
        &[
            "target",
            "list",
            "--context",
            "live-browser",
            "--connection",
            "browser",
            "--type",
            "page",
        ],
    );
    let page = targets["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|target| target["targetType"] == "page")
        .expect("target discovery should include a page");
    assert_eq!(targets["contextId"], connected["id"]);
    assert_eq!(page["connectionId"], "browser");
    assert!(page["targetId"].as_str().is_some_and(|id| !id.is_empty()));
    assert!(page["url"].as_str().is_some());

    let connections_human = run_human(
        &cli,
        &service,
        &state_file,
        &[
            "connection",
            "list",
            "--context",
            "live-browser",
            "--connection",
            "browser",
        ],
    );
    assert!(connections_human.contains("Connections in context"));
    assert!(connections_human.contains("kind=direct-cdp"));
    let targets_human = run_human(
        &cli,
        &service,
        &state_file,
        &[
            "target",
            "list",
            "--context",
            "live-browser",
            "--connection",
            "browser",
            "--type",
            "page",
        ],
    );
    assert!(targets_human.contains("Targets in context"));
    assert!(targets_human.contains("[page"));

    let disconnected = run_json(
        &cli,
        &service,
        &state_file,
        &[
            "connection",
            "disconnect",
            "--context",
            "live-browser",
            "--connection",
            "browser",
        ],
    );
    assert_eq!(
        disconnected["connections"][0]["status"]["kind"],
        "disconnected"
    );
    assert_eq!(
        disconnected["connections"][0]["targets"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    let reconnected = run_json(
        &cli,
        &service,
        &state_file,
        &[
            "connection",
            "connect",
            "--context",
            "live-browser",
            "--connection",
            "browser",
        ],
    );
    assert_eq!(reconnected["connections"][0]["status"]["kind"], "connected");
    assert_eq!(reconnected["connections"][0]["generation"], 2);
    let collision = run_in(
        &cli,
        &service,
        &state_file,
        &std::env::current_dir().unwrap(),
        &[
            "connection",
            "add",
            &endpoint,
            "--context",
            "live-browser",
            "--connection",
            "observer",
            "--connect",
        ],
    );
    assert!(!collision.0.success());
    assert!(
        String::from_utf8_lossy(&collision.2).contains("canonical target ID"),
        "{}",
        String::from_utf8_lossy(&collision.2)
    );

    let deleted = run_json(
        &cli,
        &service,
        &state_file,
        &["context", "delete", "--context", "live-browser"],
    );
    assert_eq!(deleted, Value::Bool(true));

    run_json(&cli, &service, &state_file, &["service", "stop"]);
    wait_until_removed(&state_file);
    cleanup_persistent_state(&state_file);
    cleanup.disarm();
}

fn value_presentation(value: &Value) -> Value {
    serde_json::json!({
        "subtype": value["subtype"],
        "className": value["className"],
        "preview": value["preview"],
        "properties": value["properties"],
        "promise": value["promise"],
    })
}

fn redact_references(mut value: Value) -> Value {
    match &mut value {
        Value::Array(values) => {
            for value in values {
                *value = redact_references(value.take());
            }
        }
        Value::Object(fields) => {
            if fields.contains_key("reference") {
                fields.insert("reference".to_owned(), Value::Null);
            }
            for value in fields.values_mut() {
                *value = redact_references(value.take());
            }
        }
        _ => {}
    }
    value
}

fn contains_reference(value: &Value) -> bool {
    match value {
        Value::Array(values) => values.iter().any(contains_reference),
        Value::Object(fields) => {
            fields
                .get("reference")
                .is_some_and(|reference| !reference.is_null())
                || fields.values().any(contains_reference)
        }
        _ => false,
    }
}

fn normalize_value_rendering(rendering: &str) -> String {
    let mut result = String::new();
    for line in rendering.lines() {
        let line = line
            .rsplit_once(" (")
            .filter(|(_, suffix)| suffix.ends_with(')'))
            .map_or(line, |(value, _)| value);
        if line.starts_with("  long: ") {
            result.push_str("  long: <120 x characters>...\n");
        } else {
            result.push_str(line);
            result.push('\n');
        }
    }
    result
}

fn normalize_daemon_view(rendering: &str, context_id: &str, target_id: &str) -> String {
    let mut rendering = rendering.to_owned();
    for context_rendering in [
        escaped_prefix(context_id, context_id.chars().count()),
        escaped_prefix(context_id, 80),
        escaped_prefix(context_id, 60),
    ] {
        rendering = rendering.replace(&context_rendering, "live-browser");
    }
    rendering
        .replace(target_id, "<target-id>")
        .lines()
        .filter_map(|line| {
            if line.trim_start().starts_with("target=") && !line.contains("<target-id>") {
                return None;
            }
            let mut line = line.to_owned();
            if line.trim_start().starts_with("Connection ")
                && let Some(start) = line.find("targets=")
            {
                let value_start = start + "targets=".len();
                let value_end = line[value_start..]
                    .find(char::is_whitespace)
                    .map_or(line.len(), |offset| value_start + offset);
                line.replace_range(value_start..value_end, "<target-count>");
            }
            if line.contains("target=browser/<target-id>")
                && let Some(start) = line.find(" url=")
            {
                line.replace_range(start.., " url=\"<debuggee-url>\"");
            }
            let Some(start) = line.find(" rev=") else {
                return Some(line);
            };
            let value_start = start + " rev=".len();
            let value_end = line[value_start..]
                .find(char::is_whitespace)
                .map_or(line.len(), |offset| value_start + offset);
            Some(format!(
                "{}<revision>{}",
                &line[..value_start],
                &line[value_end..]
            ))
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

fn escaped_prefix(value: &str, max_chars: usize) -> String {
    let mut chars = value.chars();
    let prefix = chars.by_ref().take(max_chars).collect::<String>();
    let truncated = if chars.next().is_some() {
        format!("{prefix}â€¦")
    } else {
        prefix
    };
    truncated.chars().flat_map(char::escape_default).collect()
}

fn run_json(cli: &Path, service: &Path, state_file: &Path, arguments: &[&str]) -> Value {
    run_json_in(
        cli,
        service,
        state_file,
        &std::env::current_dir().unwrap(),
        arguments,
    )
}

fn run_json_in(
    cli: &Path,
    service: &Path,
    state_file: &Path,
    cwd: &Path,
    arguments: &[&str],
) -> Value {
    let (status, stdout, stderr) = run_in(cli, service, state_file, cwd, arguments);
    assert_success(arguments, status, &stdout, &stderr);
    serde_json::from_slice(&stdout).unwrap_or_else(|error| {
        panic!(
            "invalid JSON for {arguments:?}: {error}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&stdout),
            String::from_utf8_lossy(&stderr)
        )
    })
}

/// A long-lived interactive CLI subprocess (e.g. `target relay --stdio`), for tests that must
/// exchange multiple NDJSON messages with it instead of running it to completion.
struct StdioProcess {
    child: Child,
    stdin: Option<std::process::ChildStdin>,
    lines: mpsc::Receiver<String>,
    stderr: Arc<Mutex<String>>,
}

impl StdioProcess {
    fn send(&mut self, value: &Value) {
        let mut line = serde_json::to_string(value).unwrap();
        line.push('\n');
        self.stdin
            .as_mut()
            .expect("stdio process stdin is still open")
            .write_all(line.as_bytes())
            .unwrap();
    }

    fn recv_line(&mut self, timeout: Duration) -> Value {
        let line = self.lines.recv_timeout(timeout).unwrap_or_else(|_| {
            panic!(
                "timed out waiting for a relay message; stderr so far: {}",
                self.stderr.lock().unwrap()
            )
        });
        serde_json::from_str(&line)
            .unwrap_or_else(|error| panic!("invalid JSON line {line:?}: {error}"))
    }

    /// Closes stdin (which ends the relay's stdio bridge and its loopback WebSocket) and waits
    /// for the process to exit.
    fn shutdown(mut self) {
        drop(self.stdin.take());
        let _ = self.child.wait();
    }
}

fn spawn_stdio(
    cli: &Path,
    service: &Path,
    state_file: &Path,
    cwd: &Path,
    arguments: &[&str],
) -> StdioProcess {
    let mut child = Command::new(cli)
        .current_dir(cwd)
        .args(arguments)
        .env("DBGJS_SERVICE_EXE", service)
        .env("DBGJS_SERVICE_STATE", state_file)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdin = child.stdin.take();
    let stdout = child.stdout.take().unwrap();
    let stderr_pipe = child.stderr.take().unwrap();

    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) if sender.send(line.trim_end().to_owned()).is_err() => break,
                Ok(_) => {}
            }
        }
    });

    let stderr_buffer = Arc::new(Mutex::new(String::new()));
    let stderr_writer = stderr_buffer.clone();
    thread::spawn(move || {
        let mut reader = BufReader::new(stderr_pipe);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => stderr_writer.lock().unwrap().push_str(&line),
            }
        }
    });

    StdioProcess {
        child,
        stdin,
        lines: receiver,
        stderr: stderr_buffer,
    }
}

fn run_json_with_stdin(
    cli: &Path,
    service: &Path,
    state_file: &Path,
    arguments: &[&str],
    stdin: &[u8],
) -> Value {
    let mut child = Command::new(cli)
        .arg("--json")
        .args(arguments)
        .env("DBGJS_SERVICE_EXE", service)
        .env("DBGJS_SERVICE_STATE", state_file)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    let output = child.wait_with_output().unwrap();
    assert_success(arguments, output.status, &output.stdout, &output.stderr);
    serde_json::from_slice(&output.stdout).unwrap()
}

fn run_in(
    cli: &Path,
    service: &Path,
    state_file: &Path,
    cwd: &Path,
    arguments: &[&str],
) -> (ExitStatus, Vec<u8>, Vec<u8>) {
    run_in_with_format(cli, service, state_file, cwd, arguments, true)
}

fn run_human(cli: &Path, service: &Path, state_file: &Path, arguments: &[&str]) -> String {
    let (status, stdout, stderr) = run_in_with_format(
        cli,
        service,
        state_file,
        &std::env::current_dir().unwrap(),
        arguments,
        false,
    );
    assert_success(arguments, status, &stdout, &stderr);
    String::from_utf8(stdout).expect("human CLI output should be UTF-8")
}

fn run_human_in(
    cli: &Path,
    service: &Path,
    state_file: &Path,
    cwd: &Path,
    arguments: &[&str],
) -> (ExitStatus, Vec<u8>, Vec<u8>) {
    run_in_with_format(cli, service, state_file, cwd, arguments, false)
}

fn run_in_with_format(
    cli: &Path,
    service: &Path,
    state_file: &Path,
    cwd: &Path,
    arguments: &[&str],
    json: bool,
) -> (ExitStatus, Vec<u8>, Vec<u8>) {
    let suffix = unique_suffix();
    let stdout_path = state_file.with_extension(format!("{suffix}.stdout"));
    let stderr_path = state_file.with_extension(format!("{suffix}.stderr"));
    let mut command = Command::new(cli);
    command.current_dir(cwd);
    if json {
        command.arg("--json");
    }
    let status = command
        .args(arguments)
        .env("DBGJS_SERVICE_EXE", service)
        .env("DBGJS_SERVICE_STATE", state_file)
        .stdout(Stdio::from(File::create(&stdout_path).unwrap()))
        .stderr(Stdio::from(File::create(&stderr_path).unwrap()))
        .status()
        .unwrap();
    let stdout = fs::read(&stdout_path).unwrap();
    let stderr = fs::read(&stderr_path).unwrap();
    let _ = fs::remove_file(stdout_path);
    let _ = fs::remove_file(stderr_path);
    (status, stdout, stderr)
}

fn assert_success(arguments: &[&str], status: ExitStatus, stdout: &[u8], stderr: &[u8]) {
    assert!(
        status.success(),
        "command {arguments:?} failed with {}\nstdout: {}\nstderr: {}",
        status,
        String::from_utf8_lossy(stdout),
        String::from_utf8_lossy(stderr)
    );
}

fn wait_until_removed(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while path.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(!path.exists(), "service state file was not removed");
    let _ = fs::remove_file(path.with_extension("startup.lock"));
}

fn remove_test_directory(path: &Path, timeout: Duration) -> std::io::Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        match fs::remove_dir_all(path) {
            Ok(()) => return Ok(()),
            // Endpoint removal can precede the daemon releasing its Windows file handles.
            Err(error)
                if cfg!(windows)
                    && matches!(error.raw_os_error(), Some(32 | 33))
                    && Instant::now() < deadline =>
            {
                thread::sleep(
                    Duration::from_millis(20)
                        .min(deadline.saturating_duration_since(Instant::now())),
                );
            }
            Err(error) => return Err(error),
        }
    }
}

fn heap_capture_files(root: &Path) -> Vec<PathBuf> {
    capture_payload_files(root)
        .into_iter()
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "heapsnapshot")
        })
        .collect()
}

fn capture_payload_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![root.to_owned()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = fs::read_dir(directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if !path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with(".partial")
            {
                files.push(path);
            }
        }
    }
    files
}

fn cleanup_persistent_state(path: &Path) {
    let _ = fs::remove_file(persistent_state_file(path));
    let _ = fs::remove_file(startup_error_file(path));
}

fn unique_suffix() -> String {
    format!(
        "{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

struct ServiceCleanup {
    cli: PathBuf,
    service: PathBuf,
    state_file: PathBuf,
    armed: std::cell::Cell<bool>,
}

impl ServiceCleanup {
    fn new(cli: PathBuf, service: PathBuf, state_file: PathBuf) -> Self {
        Self {
            cli,
            service,
            state_file,
            armed: std::cell::Cell::new(true),
        }
    }

    fn disarm(&self) {
        self.armed.set(false);
    }
}

impl Drop for ServiceCleanup {
    fn drop(&mut self) {
        if !self.armed.get() || !self.state_file.exists() {
            return;
        }
        let _ = Command::new(&self.cli)
            .args(["service", "stop"])
            .env("DBGJS_SERVICE_EXE", &self.service)
            .env("DBGJS_SERVICE_STATE", &self.state_file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

struct ChildCleanup(std::process::Child);

impl Drop for ChildCleanup {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
