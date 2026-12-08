//! Release gate for the MCP surface advertised by the native plugin.
//!
//! This intentionally starts the server through the same plugin launcher users run,
//! with an isolated home/cache/data root and a temporary git workspace.

#![cfg(all(feature = "full", unix))]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

struct McpChild {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    stderr_log: PathBuf,
}

impl McpChild {
    fn spawn(root: &Path, home: &Path, data: &Path, cache: &Path, comms: &Path) -> Self {
        let plugin = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("plugin");
        let launcher = plugin.join("scripts/mcp-launch.sh");
        let stderr_log = home.join("mcp-server.stderr");
        let mut child = Command::new(&launcher)
            .arg("serve")
            .current_dir(root)
            .env("BASEMIND_BIN", env!("CARGO_BIN_EXE_basemind"))
            .env("BASEMIND_DATA_HOME", data)
            // The daemon's socket is derived from HOME when this is unset. A temp HOME on
            // macOS produces a path past the 103-byte Unix socket limit, so pin a short
            // comms dir explicitly (the same isolation every other harness test uses).
            .env("BASEMIND_COMMS_DIR", comms)
            .env("CLAUDE_PLUGIN_ROOT", &plugin)
            .env("HOME", home)
            .env("XDG_CACHE_HOME", cache)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&stderr_log).expect("capture MCP stderr"))
            .spawn()
            .expect("start MCP through plugin launcher");

        let stdin = child.stdin.take().expect("launcher stdin");
        let stdout = child.stdout.take().expect("launcher stdout");
        let (send, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                match line {
                    Ok(line) => {
                        if send.send(line).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            child,
            stdin,
            lines,
            stderr_log,
        }
    }

    fn notify(&mut self, method: &str) {
        writeln!(self.stdin, "{}", json!({"jsonrpc":"2.0", "method":method})).expect("write MCP notification");
        self.stdin.flush().expect("flush MCP notification");
    }

    fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
        writeln!(
            self.stdin,
            "{}",
            json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params})
        )
        .expect("write MCP request");
        self.stdin.flush().expect("flush MCP request");

        loop {
            let line = self
                .lines
                .recv_timeout(Duration::from_secs(120))
                .unwrap_or_else(|error| {
                    let stderr = std::fs::read_to_string(&self.stderr_log).unwrap_or_default();
                    panic!("waiting for MCP {method} response: {error}; server stderr:\n{stderr}");
                });
            let message: Value = serde_json::from_str(&line)
                .unwrap_or_else(|error| panic!("MCP emitted non-JSON stdout `{line}`: {error}"));
            if message.get("id") == Some(&json!(id)) {
                assert!(message.get("error").is_none(), "MCP {method} failed: {message}");
                return message["result"].clone();
            }
        }
    }
}

impl Drop for McpChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn git(root: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(root)
        .env("GIT_AUTHOR_NAME", "plugin-skew")
        .env("GIT_AUTHOR_EMAIL", "plugin-skew@example.invalid")
        .env("GIT_COMMITTER_NAME", "plugin-skew")
        .env("GIT_COMMITTER_EMAIL", "plugin-skew@example.invalid")
        .status()
        .expect("git must be installed for the launcher integration test");
    assert!(status.success(), "git {args:?} failed");
}

fn hook_tools_and_routing() -> (Vec<String>, String) {
    let hook = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin/hooks/session-start"))
        .expect("read plugin session-start hook");
    let names = hook
        .lines()
        .find_map(|line| line.strip_prefix("TOOL_NAMES=\""))
        .and_then(|line| line.strip_suffix('"'))
        .expect("session-start must declare a literal TOOL_NAMES list");
    let routing = hook
        .lines()
        .find_map(|line| line.strip_prefix("ROUTING=\""))
        .and_then(|line| line.strip_suffix('"'))
        .expect("session-start must declare literal tool routing examples")
        .replace("\\\"", "\"");
    (names.split_whitespace().map(str::to_owned).collect(), routing)
}

#[test]
fn plugin_advertised_tools_exist_and_their_examples_work_through_the_launcher() {
    let temp = tempfile::tempdir().expect("temporary gate root");
    let workspace = temp.path().join("workspace");
    let home = temp.path().join("home");
    let data = temp.path().join("data");
    let cache = temp.path().join("cache");
    let comms = temp.path().join("comms");
    for dir in [&workspace, &home, &data, &cache, &comms] {
        std::fs::create_dir_all(dir).expect("create isolated gate directory");
    }

    git(&workspace, &["init", "-q"]);
    git(&workspace, &["config", "commit.gpgsign", "false"]);
    std::fs::create_dir_all(workspace.join("src")).expect("create source fixture");
    std::fs::write(workspace.join("src/store.rs"), "pub fn plugin_skew_gate() {}\n").expect("write source fixture");
    std::fs::write(
        workspace.join("README.md"),
        "Release versions are synchronized across the shipped manifests.\n",
    )
    .expect("write document fixture");
    git(&workspace, &["add", "src/store.rs", "README.md"]);
    git(&workspace, &["commit", "-qm", "plugin skew fixture"]);

    let mut mcp = McpChild::spawn(&workspace, &home, &data, &cache, &comms);
    let initialized = mcp.request(
        1,
        "initialize",
        json!({
            "protocolVersion":"2025-03-26",
            "capabilities":{},
            "clientInfo":{"name":"basemind-plugin-skew-gate","version":"1"}
        }),
    );
    assert_eq!(
        initialized["protocolVersion"], "2025-03-26",
        "initialize: {initialized}"
    );
    mcp.notify("notifications/initialized");

    let (names, routing) = hook_tools_and_routing();
    let listed = mcp.request(2, "tools/list", json!({}));
    let served: Vec<String> = listed["tools"]
        .as_array()
        .expect("tools/list result must include tools")
        .iter()
        .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
        .collect();
    for name in &names {
        assert!(
            served.contains(name),
            "plugin advertises `{name}`, launcher binary serves {served:?}"
        );
    }

    // Seed both code and document indexes before the hook's rescan example.
    let seeded = mcp.request(3, "tools/call", json!({"name":"admin", "arguments":{"mode":"rescan"}}));
    assert_ne!(seeded["isError"], true, "initial admin rescan failed: {seeded}");

    let examples = [
        ("code", json!({"mode":"outline", "path":"src/store.rs"})),
        ("git", json!({"mode":"recent"})),
        (
            "memory",
            json!({"mode":"documents", "query":"how releases are versioned"}),
        ),
        ("admin", json!({"mode":"rescan"})),
        ("agents", json!({"mode":"list"})),
    ];
    for (name, args) in &examples {
        let snippet = format!("{name} {}", serde_json::to_string(args).expect("serialize example"));
        assert!(
            routing.contains(&snippet),
            "gate example for `{name}` must match its plugin hook example: `{snippet}`"
        );
    }
    let examples_by_name: std::collections::BTreeMap<_, _> = examples.into_iter().collect();
    assert_eq!(
        names.iter().cloned().collect::<std::collections::BTreeSet<_>>(),
        examples_by_name.keys().map(|name| (*name).to_owned()).collect(),
        "every plugin-advertised tool needs one example call in this gate"
    );

    // Rescan first so the subsequent code outline exercises a real indexed file.
    let order = ["admin", "code", "git", "memory", "agents"];
    for (offset, name) in order.iter().enumerate() {
        let result = mcp.request(
            4 + offset as u64,
            "tools/call",
            json!({"name":name, "arguments":examples_by_name[*name]}),
        );
        assert_ne!(result["isError"], true, "example call for `{name}` failed: {result}");
    }
}
