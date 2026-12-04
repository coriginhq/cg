use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use clap::Subcommand;
use uuid::Uuid;

const GUIDE: &str = include_str!("../skills/cg/SKILL.md");
const STUB_MARKER: &str = "cg-stub:";
const STUB: &str = "\
---
name: cg
description: Wait for GitHub pull request activity or local channel messages with cg and resume work when its one-event listener exits.
metadata:
  cg-stub: \"1\"
---
<!-- Installed by \"cg skill setup\". Remove it with \"cg skill remove\". -->

Run `cg skill show` and follow the guide it prints. The guide comes from
the installed `cg` CLI, so it always matches the commands in this version.
";

#[derive(Subcommand)]
pub enum SkillCommand {
    /// Install the cg skill into detected agents (Claude Code, Codex, and shared ~/.agents/skills).
    Setup {
        /// Replace an existing cg skill file that cg did not install.
        #[arg(long)]
        force: bool,
    },
    /// Report whether the cg skill is installed.
    Status,
    /// Remove cg-installed skill files.
    Remove,
    /// Print the full agent guide for this cg version.
    Show,
}

#[derive(Clone, Copy)]
struct Target {
    label: &'static str,
    detect_dirs: &'static [&'static str],
    skill_dir: &'static str,
    fallback: bool,
}

const TARGETS: &[Target] = &[
    Target {
        label: "Claude Code",
        detect_dirs: &[".claude"],
        skill_dir: ".claude/skills/cg",
        fallback: false,
    },
    Target {
        label: "Shared (~/.agents/skills)",
        detect_dirs: &[".agents", ".codex", ".config/opencode"],
        skill_dir: ".agents/skills/cg",
        fallback: true,
    },
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Current,
    Outdated,
    Conflict,
    Missing,
}

impl State {
    fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Outdated => "outdated",
            Self::Conflict => "conflict",
            Self::Missing => "missing",
        }
    }
}

pub fn run(command: SkillCommand) -> io::Result<()> {
    match command {
        SkillCommand::Show => {
            let mut stdout = io::stdout().lock();
            stdout.write_all(GUIDE.as_bytes())?;
            stdout.flush()
        }
        SkillCommand::Status => status(),
        SkillCommand::Setup { force } => setup(force),
        SkillCommand::Remove => remove(),
    }
}

fn home_dir() -> io::Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is not set"))
}

fn is_detected(home: &Path, target: &Target) -> bool {
    target.detect_dirs.iter().any(|dir| home.join(dir).is_dir())
}

fn skill_file(home: &Path, target: &Target) -> PathBuf {
    home.join(target.skill_dir).join("SKILL.md")
}

fn inspect(path: &Path) -> io::Result<State> {
    match fs::read_to_string(path) {
        Ok(content) if content == STUB => Ok(State::Current),
        Ok(content) if content.contains(STUB_MARKER) => Ok(State::Outdated),
        Ok(_) => Ok(State::Conflict),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(State::Missing),
        Err(error) => Err(error),
    }
}

fn write_atomic(path: &Path, content: &str) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing parent directory"))?;
    fs::create_dir_all(parent)?;
    let pending = parent.join(format!(".SKILL-{}.tmp", Uuid::now_v7()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&pending)?;
    let result = (|| {
        file.write_all(content.as_bytes())?;
        drop(file);
        fs::rename(&pending, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&pending);
    }
    result
}

fn status() -> io::Result<()> {
    let home = home_dir()?;
    let mut stderr = io::stderr().lock();
    for target in TARGETS {
        let path = skill_file(&home, target);
        let state = inspect(&path)?;
        let detected = if is_detected(&home, target) {
            "found"
        } else {
            "not found"
        };
        writeln!(
            stderr,
            "{} ({detected})\n  skill  {:<9} ~/{}",
            target.label,
            state.as_str(),
            target.skill_dir,
        )?;
    }
    Ok(())
}

fn setup(force: bool) -> io::Result<()> {
    let home = home_dir()?;
    let mut selected: Vec<&Target> = TARGETS
        .iter()
        .filter(|target| is_detected(&home, target))
        .collect();
    if selected.is_empty() {
        selected.extend(TARGETS.iter().filter(|target| target.fallback));
    }

    let mut conflicts = 0usize;
    let mut stderr = io::stderr().lock();
    for target in selected {
        let path = skill_file(&home, target);
        let state = inspect(&path)?;
        match state {
            State::Current => {
                writeln!(stderr, "{}  current   ~/{}", target.label, target.skill_dir)?;
            }
            State::Conflict if !force => {
                conflicts += 1;
                writeln!(
                    stderr,
                    "{}  conflict  ~/{} (not installed by cg; re-run with --force to replace)",
                    target.label, target.skill_dir
                )?;
            }
            State::Missing | State::Outdated | State::Conflict => {
                write_atomic(&path, STUB)?;
                let verb = if state == State::Missing {
                    "installed"
                } else {
                    "updated"
                };
                writeln!(stderr, "{}  {verb:<9} ~/{}", target.label, target.skill_dir)?;
            }
        }
    }
    if conflicts > 0 {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "existing skill file was not installed by cg; pass --force to replace it",
        ));
    }
    Ok(())
}

fn remove() -> io::Result<()> {
    let home = home_dir()?;
    let mut stderr = io::stderr().lock();
    for target in TARGETS {
        let path = skill_file(&home, target);
        match inspect(&path)? {
            State::Current | State::Outdated => {
                fs::remove_file(&path)?;
                if let Some(dir) = path.parent() {
                    let _ = fs::remove_dir(dir);
                }
                writeln!(stderr, "{}  removed   ~/{}", target.label, target.skill_dir)?;
            }
            State::Conflict => {
                writeln!(
                    stderr,
                    "{}  skipped   ~/{} (not installed by cg)",
                    target.label, target.skill_dir
                )?;
            }
            State::Missing => {
                writeln!(stderr, "{}  missing   ~/{}", target.label, target.skill_dir)?;
            }
        }
    }
    Ok(())
}
