#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::Path;

pub fn detect() -> Option<&'static str> {
    let sessions = [
        ("CLAUDECODE", "claude"),
        ("CLAUDE_CODE_ENTRYPOINT", "claude"),
        ("CLAUDE_CODE_SSE_PORT", "claude"),
        ("CODEX_THREAD_ID", "codex"),
        ("ANTIGRAVITY_AGENT", "antigravity"),
        ("GEMINI_CLI", "gemini"),
        ("OPENCODE", "opencode"),
        ("CURSOR_AGENT", "cursor"),
    ];
    sessions
        .into_iter()
        .find(|(key, _)| std::env::var_os(key).is_some_and(|value| !value.is_empty()))
        .map(|(_, name)| name)
        .or_else(detect_parent)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn harness(command: &str, mut args: impl Iterator<Item = impl AsRef<str>>) -> Option<&'static str> {
    fn identify(path: &str) -> Option<&'static str> {
        let basename = Path::new(path).file_name()?.to_str()?;
        let name = [".js", ".mjs", ".cjs", ".py", ".sh"]
            .into_iter()
            .find_map(|extension| basename.strip_suffix(extension))
            .unwrap_or(basename);
        [
            "claude",
            "codex",
            "opencode",
            "aider",
            "gemini",
            "antigravity",
            "cursor",
        ]
        .into_iter()
        .find(|harness| *harness == name)
    }

    if let Some(name) = identify(command) {
        return Some(name);
    }
    let executable = args.next()?;
    let executable = executable.as_ref();
    identify(executable).or_else(|| {
        let interpreter = Path::new(executable).file_name()?.to_str()?;
        match interpreter {
            "node" | "nodejs" | "bun" | "python" | "python3" | "sh" | "bash" | "zsh" => {
                identify(args.next()?.as_ref())
            }
            _ => None,
        }
    })
}

#[cfg(target_os = "linux")]
fn detect_parent() -> Option<&'static str> {
    fn parent(pid: u32) -> Option<u32> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The parenthesized comm field can itself contain spaces and parentheses.
        stat.rsplit_once(')')?
            .1
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    }

    let mut pid = parent(std::process::id())?;
    while pid > 1 {
        let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
        let args = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let args = args.split(|byte| *byte == 0).map(String::from_utf8_lossy);
        if let Some(name) = harness(comm.trim_end(), args) {
            return Some(name);
        }
        pid = parent(pid)?;
    }
    None
}

#[cfg(target_os = "macos")]
fn detect_parent() -> Option<&'static str> {
    let output = std::process::Command::new("ps")
        .args(["-ax", "-o", "pid=,ppid=,comm=,args="])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let processes = String::from_utf8_lossy(&output.stdout);
    let table: std::collections::HashMap<u32, (u32, &str, &str)> = processes
        .lines()
        .filter_map(|line| {
            let (pid, rest) = line.trim_start().split_once(char::is_whitespace)?;
            let (parent, rest) = rest.trim_start().split_once(char::is_whitespace)?;
            let (comm, args) = rest.trim_start().split_once(char::is_whitespace)?;
            Some((pid.parse().ok()?, (parent.parse().ok()?, comm, args)))
        })
        .collect();
    let mut pid = table.get(&std::process::id())?.0;
    while pid > 1 {
        let &(parent, comm, args) = table.get(&pid)?;
        if let Some(name) = harness(comm, args.split_whitespace()) {
            return Some(name);
        }
        pid = parent;
    }
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn detect_parent() -> Option<&'static str> {
    None
}
