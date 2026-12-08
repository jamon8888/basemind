#![cfg(all(unix, feature = "full"))]

//! The tools advertised by the native plugin must exist and work on the exact binary selected by
//! its launcher. This release gate covers the plugin handoff, not only an in-process router.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use serde_json::{Value, json};

const SESSION_START: &str = include_str!("../plugin/hooks/session-start");
const BINARY: &str = env!("CARGO_BIN_EXE_basemind");

fn tool_names() -> Vec<&'static str> {
    let value = SESSION_START
        .lines()
        .find_map(|line| line.strip_prefix("TOOL_NAMES=\""))
        .and_then(|value| value.strip_suffix('"'))
        .expect("session-start declares TOOL_NAMES");
    value.split_whitespace().collect()
}

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct StopCommsOnDrop {
    binary: PathBuf,
    workspace: PathBuf,
    home: PathBuf,
    cache: PathBuf,
    comms: PathBuf,
}

impl Drop for StopCommsOnDrop {
    fn drop(&mut self) {
        let _ = Command::new(&self.binary)
            .args(["comms", "stop"])
            .current_dir(&self.workspace)
            .env("HOME", &self.home)
            .env("XDG_CACHE_HOME", &self.cache)
            .env("BASEMIND_COMMS_DIR", &self.comms)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn run(binary: &Path, workspace: &Path, home: &Path, cache: &Path, comms: &Path, args: &[&str]) {
    let output = Command::new(binary)
        .args(args)
        .current_dir(workspace)
        .env("HOME", home)
        .env("XDG_CACHE_HOME", cache)
        // A temp HOME under macOS TMPDIR yields a socket path past the 103-byte Unix
        // limit; the other harness tests all pin a short BASEMIND_COMMS_DIR. Do the
        // same here so the daemon can bind (and so `comms stop` reaches that daemon).
        .env("BASEMIND_COMMS_DIR", comms)
        .output()
        .expect("run pinned basemind binary");
    assert!(
        output.status.success(),
        "basemind {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn git(workspace: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(args)
        .current_dir(workspace)
        .output()
        .expect("run git for an isolated fixture repository");
    assert!(
        output.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn send(stdin: &mut impl Write, message: &Value) {
    serde_json::to_writer(&mut *stdin, message).expect("encode MCP request");
    stdin.write_all(b"\n").expect("write MCP request frame");
    stdin.flush().expect("flush MCP request frame");
}

fn response(stdout: &mut impl BufRead, id: u64, stderr_log: &Path) -> Value {
    loop {
        let mut line = String::new();
        assert_ne!(
            stdout.read_line(&mut line).expect("read MCP response"),
            0,
            "MCP server closed stdout; server stderr:\n{}",
            std::fs::read_to_string(stderr_log).unwrap_or_default()
        );
        let message: Value =
            serde_json::from_str(&line).unwrap_or_else(|error| panic!("invalid MCP JSON ({error}): {line}"));
        if message.get("id") == Some(&json!(id)) {
            return message;
        }
    }
}

#[test]
fn plugin_launcher_advertises_and_executes_each_example_tool() {
    let examples = [
        ("code", json!({"mode": "outline", "path": "src/store.rs"})),
        ("git", json!({"mode": "recent"})),
        (
            "memory",
            json!({"mode": "put", "key": "decision/release-gate", "value": "plugin example"}),
        ),
        ("admin", json!({"mode": "status"})),
        ("agents", json!({"mode": "list"})),
    ];
    let names = tool_names();
    assert_eq!(
        names.len(),
        examples.len(),
        "every advertised tool needs one example call"
    );
    for (name, _) in &examples {
        assert!(names.contains(name), "example for unadvertised tool `{name}`");
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let home = temp.path().join("home");
    let cache = temp.path().join("cache");
    let comms = temp.path().join("comms");
    std::fs::create_dir_all(workspace.join("src")).expect("create fixture workspace");
    std::fs::create_dir_all(&home).expect("create isolated home");
    std::fs::create_dir_all(&cache).expect("create isolated cache");
    std::fs::create_dir_all(&comms).expect("create isolated comms dir");
    std::fs::write(workspace.join("src/store.rs"), "pub fn plugin_skew_fixture() {}\n").expect("write fixture");

    git(&workspace, &["init", "--quiet"]);
    git(&workspace, &["config", "user.name", "Release Gate"]);
    git(&workspace, &["config", "user.email", "release-gate@example.invalid"]);
    git(&workspace, &["add", "src/store.rs"]);
    git(&workspace, &["commit", "--quiet", "-m", "seed release gate fixture"]);

    let binary = PathBuf::from(BINARY);
    run(&binary, &workspace, &home, &cache, &comms, &["scan"]);
    let _stop_comms = StopCommsOnDrop {
        binary: binary.clone(),
        workspace: workspace.clone(),
        home: home.clone(),
        cache: cache.clone(),
        comms: comms.clone(),
    };

    let plugin_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin");
    let launcher = plugin_root.join("scripts/mcp-launch.sh");
    let stderr_log = temp.path().join("mcp-server.stderr");
    let child = Command::new("bash")
        .arg(&launcher)
        .arg("serve")
        .current_dir(&workspace)
        .env("BASEMIND_BIN", &binary)
        .env("CLAUDE_PLUGIN_ROOT", &plugin_root)
        .env("HOME", &home)
        .env("XDG_CACHE_HOME", &cache)
        .env("BASEMIND_COMMS_DIR", &comms)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(std::fs::File::create(&stderr_log).expect("capture MCP stderr"))
        .spawn()
        .expect("launch the pinned binary through the plugin launcher");
    let mut child = KillOnDrop(child);
    let mut stdin = child.0.stdin.take().expect("MCP stdin");
    let mut stdout = BufReader::new(child.0.stdout.take().expect("MCP stdout"));

    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2026-07-28",
                "capabilities": {},
                "clientInfo": {"name": "plugin-skew-release-gate", "version": "0"}
            }
        }),
    );
    let initialized = response(&mut stdout, 1, &stderr_log);
    assert!(
        initialized["result"]["serverInfo"]["name"].is_string(),
        "initialize failed: {initialized}"
    );
    send(
        &mut stdin,
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}}),
    );
    send(
        &mut stdin,
        &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
    );
    let listed = response(&mut stdout, 2, &stderr_log);
    let advertised: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .expect("tools/list returns tools")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();

    for (name, args) in examples {
        assert!(
            advertised.contains(&name),
            "plugin advertises `{name}`, but launcher tools/list does not: {listed}"
        );
        let id = 100
            + names
                .iter()
                .position(|candidate| *candidate == name)
                .expect("name in hook") as u64;
        send(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {"name": name, "arguments": args}
            }),
        );
        let called = response(&mut stdout, id, &stderr_log);
        assert!(called.get("error").is_none(), "example call `{name}` failed: {called}");
        assert_ne!(
            called["result"]["isError"], true,
            "example call `{name}` returned an MCP error: {called}"
        );
    }

    drop(child);
}
