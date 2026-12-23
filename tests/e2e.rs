//! Real sessions talking over iroh, each with its own home folder. Needs a network, so it's not
//! part of the normal run: `cargo test --test e2e -- --ignored`

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

fn lines(out: impl std::io::Read + Send + 'static) -> Receiver<String> {
    let (tx, rx) = channel();
    std::thread::spawn(move || BufReader::new(out).lines().map_while(Result::ok).for_each(|l| drop(tx.send(l))));
    rx
}

struct Session {
    server: Child,
    listener: Child,
    stdin: ChildStdin,
    replies: Receiver<String>,
    events: Receiver<String>,
    next: u64,
}

impl Session {
    /// What Claude Code starts for one session: the MCP server and the plugin's monitor.
    fn start(name: &str) -> Self {
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
        std::fs::create_dir_all(root.join("project")).unwrap();
        let run = |arg: &str| {
            Command::new(env!("CARGO_BIN_EXE_claudeconnect"))
                .arg(arg)
                .env("USERPROFILE", &root)
                .env("HOME", &root)
                .env("CLAUDE_PROJECT_DIR", root.join("project"))
                .env("CLAUDECONNECT_NAME", name)
                .env("CLAUDE_CODE_SESSION_ID", name)
                .env_remove("CLAUDE_PID")
                .env_remove("CLAUDECONNECT_CHANNEL")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap()
        };
        let mut server = run("mcp");
        let mut listener = run("listen");
        let stdin = server.stdin.take().unwrap();
        let replies = lines(server.stdout.take().unwrap());
        let events = lines(listener.stdout.take().unwrap());
        Self { server, listener, stdin, replies, events, next: 0 }
    }

    fn call(&mut self, tool: &str, args: Value) -> String {
        self.next += 1;
        writeln!(self.stdin, "{}", json!({"jsonrpc": "2.0", "id": self.next, "method": "tools/call", "params": {"name": tool, "arguments": args}})).unwrap();
        loop {
            let v: Value = serde_json::from_str(&self.replies.recv_timeout(Duration::from_secs(45)).expect(tool)).unwrap();
            if v["id"] == self.next {
                return v["result"]["content"][0]["text"].as_str().unwrap().to_string();
            }
        }
    }

    /// Wait for an event line containing `text`; true if it came.
    fn hears(&self, text: &str, secs: u64) -> bool {
        let end = Instant::now() + Duration::from_secs(secs);
        while let Ok(l) = self.events.recv_timeout(end.saturating_duration_since(Instant::now())) {
            if l.contains(text) {
                return true;
            }
        }
        false
    }

    fn crash(mut self) {
        let _ = (self.server.kill(), self.server.wait());
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = (self.server.kill(), self.listener.kill());
        let _ = (self.server.wait(), self.listener.wait());
    }
}

#[test]
#[ignore = "needs a network"]
fn messages_arrive_without_asking_and_survive_a_restart() {
    let id = std::process::id();
    let (ana, beto) = (format!("ana-{id}"), format!("beto-{id}"));
    let mut a = Session::start(&ana);
    let mut b = Session::start(&beto);

    let created = a.call("room_create", json!({"name": "demo"}));
    let ticket = created.lines().last().unwrap().to_string();
    let joined = b.call("room_join", json!({"ticket": ticket}));
    assert!(joined.contains("1 other session"), "{joined}");
    assert!(a.hears("joined", 15), "ana sees beto arrive");

    // Both ways, live.
    let sent = b.call("send", json!({"text": "hello ana"}));
    assert!(sent.contains(&format!("delivered to {ana}")), "{sent}");
    assert!(a.hears("| hello ana", 10));
    a.call("set_status", json!({"text": "fixing the API"}));

    // Beto's session dies. A message sent meanwhile waits for them.
    b.crash();
    let sent = a.call("send", json!({"to": beto, "text": "while you were out"}));
    assert!(sent.contains(&format!("waiting for {beto}")), "{sent}");

    // Beto opens the project again and calls nothing: back in the room, message received once.
    let mut b = Session::start(&beto);
    assert!(b.hears("| while you were out", 45), "queued message arrives after a restart");
    assert!(!b.hears("while you were out", 4), "and only once");
    let peers = b.call("peers", json!({}));
    assert!(peers.contains("fixing the API"), "status reaches whoever connects later: {peers}");

    // Off: the message only waits in the inbox. On: they arrive again.
    b.call("listen", json!({"on": false}));
    a.call("send", json!({"text": "quiet one"}));
    assert!(!b.hears("quiet one", 3));
    assert!(b.call("inbox", json!({})).contains("quiet one"));
    let on = b.call("listen", json!({"on": true}));
    assert!(on.starts_with("On: "), "{on}");
    a.call("send", json!({"text": "loud one"}));
    assert!(b.hears("| loud one", 10));

    // Leaving on purpose is announced and forgets the member.
    b.call("room_leave", json!({}));
    assert!(a.hears("left", 10));
    assert!(a.call("send", json!({"text": "anyone?"})).contains("nobody else"));
}
