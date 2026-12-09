//! Interactive MCP roots round-trip over stdio (issue #133).
//!
//! Spawns the real `hashline mcp` binary, acts as a client that declares
//! the roots capability, answers the server's `roots/list` requests, and
//! checks that `resources/list` is scoped to the answered roots — then
//! that a `notifications/roots/list_changed` makes the server re-ask and
//! the new roots take effect. The one-shot `mcp_call` harness in
//! `scripts/e2e.sh` cannot drive a server-initiated request, so the
//! round-trip lives here; e2e.sh covers the notification and
//! response-routing paths that need no interactivity.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};

/// A `file://` URI for a path, the way a real client sends a root
/// (`file:///tmp/ws`, `file:///C:/ws` on Windows).
fn file_uri(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    // On Windows, `canonicalize` returns a verbatim `\\?\C:\...` path;
    // a real client sends `file:///C:/...`, so strip that prefix first.
    let s = s.strip_prefix("//?/").unwrap_or(&s);
    format!("file:///{}", s.trim_start_matches('/'))
}

/// Minimal scripted MCP client: lines written to the server's stdin,
/// lines read from its stdout on a pump thread so a read never blocks
/// the test forever.
struct Client {
    stdin: ChildStdin,
    lines: mpsc::Receiver<String>,
    child: Child,
}

impl Client {
    fn spawn() -> Self {
        let mut child = Command::new(assert_cmd::cargo::cargo_bin("hashline"))
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn hashline mcp");
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let (tx, rx) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if tx.send(line.trim_end().to_string()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Client {
            stdin,
            lines: rx,
            child,
        }
    }

    fn send(&mut self, value: &Value) {
        let line = serde_json::to_string(value).unwrap();
        self.stdin.write_all(line.as_bytes()).unwrap();
        self.stdin.write_all(b"\n").unwrap();
        self.stdin.flush().unwrap();
    }

    /// Next line from the server (any message), with a bound so a
    /// missing reply fails the test instead of hanging CI.
    fn next_line(&mut self) -> String {
        self.lines
            .recv_timeout(Duration::from_secs(15))
            .expect("server must answer within 15s")
    }

    /// Next response with the given `id`, skipping any other lines.
    fn next_response(&mut self, id: &Value) -> Value {
        loop {
            let line = self.next_line();
            let value: Value = serde_json::from_str(&line)
                .unwrap_or_else(|_| panic!("server wrote a non-JSON line: {line}"));
            if value.get("id") == Some(id) && value.get("method").is_none() {
                return value;
            }
        }
    }

    /// Next server-initiated request with the given method; returns its id.
    fn next_request(&mut self, method: &str) -> Value {
        loop {
            let line = self.next_line();
            let value: Value = serde_json::from_str(&line)
                .unwrap_or_else(|_| panic!("server wrote a non-JSON line: {line}"));
            if value.get("method").and_then(Value::as_str) == Some(method) {
                return value["id"].clone();
            }
        }
    }

    fn finish(mut self) {
        drop(self.stdin);
        // The server exits on stdin EOF; bound the wait so a stuck
        // server fails the test instead of hanging CI.
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    assert!(status.success(), "server must exit cleanly");
                    return;
                }
                Ok(None) => {
                    if std::time::Instant::now() > deadline {
                        let _ = self.child.kill();
                        panic!("server did not exit after stdin closed");
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => panic!("try_wait failed: {e}"),
            }
        }
    }
}

fn resource_uris(response: &Value) -> Vec<String> {
    response["result"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["uri"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn mcp_roots_scope_resources_list_and_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let out = dir.path().join("out");
    std::fs::create_dir(&ws).unwrap();
    std::fs::create_dir(&out).unwrap();
    let inside = ws.join("a.txt");
    let outside = out.join("b.txt");
    std::fs::write(&inside, "alpha\n").unwrap();
    std::fs::write(&outside, "beta\n").unwrap();
    let inside_c = std::fs::canonicalize(&inside).unwrap();
    let outside_c = std::fs::canonicalize(&outside).unwrap();

    let mut client = Client::spawn();
    // initialize with the roots capability.
    client.send(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": { "roots": { "listChanged": true } },
            "clientInfo": { "name": "mcp-roots-test", "version": "0" }
        }
    }));
    let init = client.next_response(&json!(1));
    assert!(init.get("error").is_none(), "{init}");
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05");

    // Read both files so the server has seen them (populates the cache).
    for (id, file) in [(2, &inside_c), (3, &outside_c)] {
        client.send(&json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": "read", "arguments": { "file": file.to_str().unwrap() } }
        }));
        let resp = client.next_response(&json!(id));
        assert!(resp.get("error").is_none(), "{resp}");
        assert!(resp["result"].get("isError").is_none(), "{resp}");
    }

    // First resources/list: the server must ask for roots first.
    client.send(&json!({
        "jsonrpc": "2.0", "id": 4, "method": "resources/list", "params": {}
    }));
    let first_roots_id = client.next_request("roots/list");
    client.send(&json!({
        "jsonrpc": "2.0", "id": first_roots_id,
        "result": { "roots": [{ "uri": file_uri(&ws), "name": "ws" }] }
    }));
    let listed = client.next_response(&json!(4));
    assert!(listed.get("error").is_none(), "{listed}");
    let uris = resource_uris(&listed);
    assert!(
        uris.iter().any(|u| u.contains("a.txt")),
        "in-root file must be listed: {uris:?}"
    );
    assert!(
        !uris.iter().any(|u| u.contains("b.txt")),
        "out-of-root file must not be listed: {uris:?}"
    );

    // Roots change: the server must re-ask and the new roots take effect.
    client.send(&json!({
        "jsonrpc": "2.0", "method": "notifications/roots/list_changed"
    }));
    client.send(&json!({
        "jsonrpc": "2.0", "id": 5, "method": "resources/list", "params": {}
    }));
    let second_roots_id = client.next_request("roots/list");
    assert_ne!(
        second_roots_id, first_roots_id,
        "the refresh must be a new roots/list request"
    );
    client.send(&json!({
        "jsonrpc": "2.0", "id": second_roots_id,
        "result": { "roots": [{ "uri": file_uri(&out), "name": "out" }] }
    }));
    let listed = client.next_response(&json!(5));
    assert!(listed.get("error").is_none(), "{listed}");
    let uris = resource_uris(&listed);
    assert!(
        !uris.iter().any(|u| u.contains("a.txt")),
        "old root must no longer be listed: {uris:?}"
    );
    assert!(
        uris.iter().any(|u| u.contains("b.txt")),
        "new root must be listed: {uris:?}"
    );

    client.finish();
}
