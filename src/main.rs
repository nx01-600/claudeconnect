mod envelope;
mod listen;
mod mcp;
mod net;
mod store;

use std::path::{Path, PathBuf};
use std::process::Command;

const HELP: &str = "claudeconnect: peer-to-peer rooms for Claude Code sessions

USAGE:
  claudeconnect install              register the MCP server and the `connect` plugin for your user
  claudeconnect uninstall            undo install (keeps your identity, peers and room history)
  claudeconnect on | off             messages arrive on their own in every session, or only in the inbox
  claudeconnect doctor               check that everything needed is in place
  claudeconnect firewall             Windows: allow direct incoming connections (asks for admin)
  claudeconnect peers                list known peers and their permissions
  claudeconnect perm <peer> k=v...   set receive=on|off trust=trusted|untrusted delegate=off|manual|auto topics=a,b
  claudeconnect rooms                room history
  claudeconnect pc-name [name]       show or set the machine name peers see
  claudeconnect claude [--name N] [claude args...]
                                     start Claude Code with another session name, or through its
                                     channels preview. Not needed to receive messages
  claudeconnect mcp | listen         run by Claude Code, not by you";

const COMMANDS: &[(&str, &str)] = &[
    ("create", "Create a claudeconnect room named \"$ARGUMENTS\" (or a default name if empty) with room_create, then show me the ticket."),
    ("join", "Join the claudeconnect room with this ticket using room_join: $ARGUMENTS"),
    ("rejoin", "Rejoin the claudeconnect room \"$ARGUMENTS\" with room_rejoin. If no name was given, list the history with rooms and ask me which one."),
    ("peers", "Show the claudeconnect peers tool output as a short table."),
    ("send", "Send this to my claudeconnect room with the send tool, exactly as written: $ARGUMENTS"),
    ("perm", "Change claudeconnect permissions with the perm tool. Request: $ARGUMENTS"),
    ("leave", "Leave the claudeconnect room \"$ARGUMENTS\" with room_leave."),
    ("on", "Turn on automatic claudeconnect messages with the listen tool (on: true)."),
    ("off", "Turn off automatic claudeconnect messages with the listen tool (on: false)."),
];

// Two threads are plenty: one of these runs in every open session.
#[tokio::main(worker_threads = 2)]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("mcp") => mcp::run().await,
        Some("claude") => launch(&args[1..]),
        Some("listen") => listen::run().await,
        Some("install") => install(),
        Some("uninstall") => uninstall(),
        Some("doctor") => doctor(),
        Some(s @ ("on" | "off")) => {
            store::set_listening(s == "on")?;
            println!("{}", if s == "on" { "On: messages arrive on their own in every session." } else { "Off: messages wait in the inbox, and new sessions don't return to their rooms on their own." });
            Ok(())
        }
        Some("firewall") => firewall(),
        Some("peers") => {
            for (id, p) in store::load_peers() {
                println!("{:<12} {:<24} receive={} trust={:?} delegate={:?} topics={}", &id[..10.min(id.len())], p.name, p.receive, p.trust, p.effective_delegate(), p.topics.join(","));
            }
            Ok(())
        }
        Some("perm") => {
            let [peer, settings @ ..] = &args[1..] else { anyhow::bail!("usage: claudeconnect perm <peer> key=value...") };
            let settings: Vec<(String, String)> = settings
                .iter()
                .map(|s| s.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())).ok_or_else(|| anyhow::anyhow!("expected key=value, got {s}")))
                .collect::<anyhow::Result<_>>()?;
            store::update_peers(|peers| {
                let id = store::find_peer(peers, peer)?;
                let p = peers.get_mut(&id).expect("found above");
                p.apply(&settings)?;
                println!("{}: receive={} trust={:?} delegate={:?}", p.name, p.receive, p.trust, p.effective_delegate());
                Ok(())
            })
        }
        Some("pc-name") => {
            if let Some(name) = args.get(1) {
                store::set_pc_name(name)?;
                println!("This machine is now shown as {name}. Restart Claude Code sessions to apply.");
            } else {
                println!("{}", store::pc_name());
            }
            Ok(())
        }
        Some("rooms") => {
            for (id, r) in store::all_rooms() {
                let names: Vec<_> = r.members.iter().map(|(m, _)| m.name.as_str()).collect();
                println!("{id}  {:<20} session={:<24} members={}", r.name, r.session, names.join(", "));
            }
            Ok(())
        }
        _ => {
            println!("{HELP}");
            Ok(())
        }
    }
}

/// Start `claude` with the development-channel flag that lets claudeconnect push messages in.
fn launch(args: &[String]) -> anyhow::Result<()> {
    let mut cmd = Command::new("claude");
    // Inherited by the MCP server, so it knows messages can be pushed into this session.
    cmd.env("CLAUDECONNECT_CHANNEL", "1");
    let mut rest = vec![];
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.strip_prefix("--name=") {
            Some(name) => {
                cmd.env("CLAUDECONNECT_NAME", name);
            }
            None if a == "--name" => {
                let name = it.next().ok_or_else(|| anyhow::anyhow!("--name needs a value"))?;
                cmd.env("CLAUDECONNECT_NAME", name);
            }
            None => rest.push(a),
        }
    }
    // Channels are a research preview: custom channels need this flag until they're allowlisted.
    let status = cmd
        .arg("--dangerously-load-development-channels")
        .arg("server:claudeconnect")
        .args(rest)
        .status()
        .map_err(|e| anyhow::anyhow!("couldn't start `claude` ({e}). Is Claude Code installed and on PATH?"))?;
    std::process::exit(status.code().unwrap_or(1));
}

const FIREWALL_RULE: &str = "claudeconnect (iroh UDP)";

fn powershell(script: &str) -> std::io::Result<std::process::Output> {
    Command::new("powershell").args(["-NoProfile", "-NonInteractive", "-Command", script]).output()
}

/// Windows: is there an inbound UDP rule for this exact exe?
fn firewall_ok(exe: &std::path::Path) -> bool {
    let q = format!("(Get-NetFirewallRule -DisplayName '{FIREWALL_RULE}' -ErrorAction SilentlyContinue | Get-NetFirewallApplicationFilter).Program");
    powershell(&q).is_ok_and(|o| String::from_utf8_lossy(&o.stdout).lines().any(|l| l.trim().eq_ignore_ascii_case(&exe.display().to_string())))
}

/// Windows: create the inbound rule through a UAC prompt. Without it, Windows silently blocks
/// incoming direct connections (Claude Code starts the server in the background, so Windows
/// never shows its own firewall prompt) and traffic falls back to the slower relays.
fn firewall() -> anyhow::Result<()> {
    if !cfg!(windows) {
        println!("Only needed on Windows.");
        return Ok(());
    }
    let exe = std::env::current_exe()?;
    if firewall_ok(&exe) {
        println!("Firewall rule already allows {}", exe.display());
        return Ok(());
    }
    let inner = format!(
        "Remove-NetFirewallRule -DisplayName '{FIREWALL_RULE}' -ErrorAction SilentlyContinue; New-NetFirewallRule -DisplayName '{FIREWALL_RULE}' -Direction Inbound -Program '{}' -Protocol UDP -Action Allow -Profile Private,Public | Out-Null",
        exe.display()
    );
    let elevate = format!("Start-Process powershell -Verb RunAs -Wait -WindowStyle Hidden -ArgumentList '-NoProfile','-Command',\"{}\"", inner.replace('"', "`\""));
    println!("Asking Windows for admin rights to add the firewall rule...");
    let _ = powershell(&elevate);
    if firewall_ok(&exe) {
        println!("Firewall rule added for {}", exe.display());
        Ok(())
    } else {
        anyhow::bail!("rule not added (was the admin prompt declined?). To add it by hand, in an admin PowerShell:\n  {inner}")
    }
}

/// Is `dir` on PATH? If not on Windows, add it to the user PATH.
fn ensure_on_path(dir: &std::path::Path) -> anyhow::Result<()> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let same = |p: &std::path::Path| if cfg!(windows) { p.to_string_lossy().eq_ignore_ascii_case(&dir.to_string_lossy()) } else { p == dir };
    if std::env::split_paths(&path).any(|p| same(&p)) {
        return Ok(());
    }
    if cfg!(windows) {
        let d = dir.display();
        let script = format!("$p=[Environment]::GetEnvironmentVariable('Path','User'); if (-not (($p -split ';') -contains '{d}')) {{ [Environment]::SetEnvironmentVariable('Path', ($(if ($p) {{ \"$p;\" }}) + '{d}'), 'User') }}");
        powershell(&script)?;
        println!("Added {d} to your user PATH. Open a new terminal to use `claudeconnect` there.");
    } else {
        println!("{} is not on your PATH. Add this line to your ~/.bashrc or ~/.zshrc:\n  export PATH=\"{}:$PATH\"", dir.display(), dir.display());
    }
    Ok(())
}

const PLUGIN: &str = "connect@claudeconnect";

fn claude(args: &[&str]) -> anyhow::Result<std::process::Output> {
    Command::new("claude").args(args).output().map_err(|e| anyhow::anyhow!("couldn't run `claude` ({e}). Install Claude Code first: https://code.claude.com"))
}

fn claude_ok(args: &[&str]) -> anyhow::Result<()> {
    let out = claude(args)?;
    if !out.status.success() {
        anyhow::bail!("claude {} failed: {}{}", args.join(" "), String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    }
    Ok(())
}

/// Is the plugin installed, and if so, is it enabled?
fn plugin_enabled() -> anyhow::Result<Option<bool>> {
    let out = claude(&["plugin", "list", "--json"])?;
    let list: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    Ok(list.as_array().into_iter().flatten().find(|p| p["id"] == PLUGIN).map(|p| p["enabled"] == true))
}

/// Write the plugin (and the one-plugin marketplace Claude Code installs it from) to
/// `~/.claudeconnect/plugin/`. It is generated because the monitor needs this exe's full path:
/// a PATH change doesn't reach terminals that are already open.
fn write_plugin(root: &Path, exe: &Path) -> anyhow::Result<()> {
    let version = env!("CARGO_PKG_VERSION");
    let about = "Messages from your claudeconnect rooms arrive on their own. Disable it to stop them.";
    let dir = root.join("connect");
    let write = |path: PathBuf, text: String| -> anyhow::Result<()> {
        std::fs::create_dir_all(path.parent().expect("has a parent"))?;
        Ok(std::fs::write(path, text)?)
    };
    let json = |v: serde_json::Value| serde_json::to_string_pretty(&v);
    write(
        root.join(".claude-plugin").join("marketplace.json"),
        json(serde_json::json!({"name": "claudeconnect", "owner": {"name": "claudeconnect"},
            "plugins": [{"name": "connect", "source": "./connect", "version": version, "description": about}]}))?,
    )?;
    write(dir.join(".claude-plugin").join("plugin.json"), json(serde_json::json!({"name": "connect", "version": version, "description": about}))?)?;
    // Forward slashes: on Windows the command runs in Git Bash.
    let exe = exe.display().to_string().replace('\\', "/");
    write(
        dir.join("monitors").join("monitors.json"),
        json(serde_json::json!([{"name": "claudeconnect", "command": format!("\"{exe}\" listen"), "description": "claudeconnect messages"}]))?,
    )?;
    for (name, prompt) in COMMANDS {
        write(dir.join("commands").join(format!("{name}.md")), format!("---\ndescription: claudeconnect {name}\n---\n{prompt}\n"))?;
    }
    Ok(())
}

/// Versions before 0.3 put the commands in `~/.claude/commands/connect/`; the plugin has them now.
/// Only removes files that version wrote.
fn remove_old_commands() {
    let Some(home) = store::home().parent().map(Path::to_path_buf) else { return };
    let dir = home.join(".claude").join("commands").join("connect");
    for (name, _) in COMMANDS {
        let file = dir.join(format!("{name}.md"));
        if std::fs::read_to_string(&file).is_ok_and(|t| t.starts_with(&format!("---\ndescription: claudeconnect {name}\n"))) {
            let _ = std::fs::remove_file(file);
        }
    }
    let _ = std::fs::remove_dir(dir); // only if empty
}

fn install() -> anyhow::Result<()> {
    let exe = std::env::current_exe()?;
    let _ = claude(&["mcp", "remove", "--scope", "user", "claudeconnect"]);
    claude_ok(&["mcp", "add", "--scope", "user", "claudeconnect", "--", &exe.to_string_lossy()])?;
    println!("[ok] MCP server `claudeconnect` -> {}", exe.display());

    let root = store::home().join("plugin");
    write_plugin(&root, &exe)?;
    if plugin_enabled()?.is_some() {
        // Reinstalled so a changed exe path applies too. A plugin the user disabled stays disabled.
        let enabled = plugin_enabled()? == Some(true);
        claude_ok(&["plugin", "marketplace", "update", "claudeconnect"])?;
        claude_ok(&["plugin", "uninstall", PLUGIN])?;
        claude_ok(&["plugin", "install", PLUGIN])?;
        if !enabled {
            claude_ok(&["plugin", "disable", PLUGIN])?;
        }
    } else {
        claude_ok(&["plugin", "marketplace", "add", &root.to_string_lossy()])?;
        claude_ok(&["plugin", "install", PLUGIN])?;
    }
    remove_old_commands();
    println!("[ok] Plugin `connect`: messages arrive on their own, commands /connect:{}", COMMANDS.iter().map(|c| c.0).collect::<Vec<_>>().join(", /connect:"));

    if let Some(bin) = exe.parent() {
        ensure_on_path(bin)?;
    }
    if cfg!(windows) && !firewall_ok(&exe) {
        println!("[!] No firewall rule yet: direct connections may fall back to slower relays.");
        println!("    Run `claudeconnect firewall` (asks for admin) to fix it.");
    }
    println!("\nDone. Restart open Claude Code sessions, then start them as always, with `claude`.");
    Ok(())
}

fn uninstall() -> anyhow::Result<()> {
    for args in [&["plugin", "uninstall", PLUGIN][..], &["plugin", "marketplace", "remove", "claudeconnect"], &["mcp", "remove", "--scope", "user", "claudeconnect"]] {
        match claude_ok(args) {
            Ok(()) => println!("[ok] claude {}", args.join(" ")),
            Err(e) => println!("[!] {e:#}"),
        }
    }
    remove_old_commands();
    println!("Your identity, peers and room history stay in {}. Delete that folder to remove them too.", store::home().display());
    Ok(())
}

fn doctor() -> anyhow::Result<()> {
    let exe = std::env::current_exe()?;
    let check = |ok: bool, good: &str, fix: &str| println!("{}", if ok { format!("[ok] {good}") } else { format!("[!]  {fix}") });
    println!("claudeconnect {} ({})", env!("CARGO_PKG_VERSION"), exe.display());
    let mcp = claude(&["mcp", "get", "claudeconnect"])?;
    check(mcp.status.success(), "MCP server registered", "MCP server not registered: run `claudeconnect install`");
    match plugin_enabled()? {
        Some(true) => println!("[ok] plugin `connect` enabled"),
        Some(false) => println!("[!]  plugin `connect` is disabled: run `claude plugin enable {PLUGIN}`"),
        None => println!("[!]  plugin `connect` missing: run `claudeconnect install`"),
    }
    check(store::listening(), "automatic messages on", "automatic messages are off: run `claudeconnect on`");
    if cfg!(windows) {
        check(firewall_ok(&exe), "firewall rule in place", "no firewall rule, connections may be slower: run `claudeconnect firewall`");
    }
    for v in store::read_live() {
        println!("     open session: {} (messages {})", v["project"].as_str().unwrap_or("?"), if v["channel"] == true { "arrive on their own" } else { "wait in the inbox" });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_files_are_valid() {
        let root = std::env::temp_dir().join(format!("claudeconnect-test-{}", std::process::id()));
        write_plugin(&root, Path::new(r"C:\some dir\claudeconnect.exe")).unwrap();
        let read = |p: &str| serde_json::from_slice::<serde_json::Value>(&std::fs::read(root.join(p)).unwrap()).unwrap();
        assert_eq!(read("connect/monitors/monitors.json")[0]["command"], "\"C:/some dir/claudeconnect.exe\" listen");
        assert_eq!(read(".claude-plugin/marketplace.json")["plugins"][0]["name"], read("connect/.claude-plugin/plugin.json")["name"]);
        assert_eq!(std::fs::read_dir(root.join("connect/commands")).unwrap().count(), COMMANDS.len());
        std::fs::remove_dir_all(root).unwrap();
    }
}
