//! Checkout discovery. GitHub CLI selects the remote.
use std::path::{Path, PathBuf};
use std::process::Stdio;
use thiserror::Error;
use tokio::process::Command;

#[derive(Debug, Error)]
pub enum Error {
    #[error("failed to run git: {0}")]
    Io(#[from] std::io::Error),
    #[error("failed to read git status: {0}")]
    Status(String),
}

pub async fn repository_root(start: &Path) -> Result<Option<PathBuf>, Error> {
    let output = Command::new("git")
        .arg("-C")
        .arg(start)
        .args(["rev-parse", "--show-toplevel"])
        .stderr(Stdio::null())
        .output()
        .await?;
    Ok(output
        .status
        .success()
        .then(|| PathBuf::from(String::from_utf8_lossy(&output.stdout).trim())))
}

pub async fn current_branch(root: &Path) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["symbolic-ref", "--quiet", "HEAD"])
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    output.status.success().then_some(())?;
    let branch = String::from_utf8(output.stdout).ok()?;
    branch
        .trim_end_matches(['\r', '\n'])
        .strip_prefix("refs/heads/")
        .map(str::to_owned)
}

pub async fn branch_status(root: &Path) -> Result<String, Error> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "--branch",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await?;
    let status = String::from_utf8_lossy(&output.stdout);
    let mut lines = status.lines();
    let Some(branch) = lines
        .next()
        .and_then(|line| line.strip_prefix("## "))
        .filter(|_| output.status.success())
    else {
        return Err(Error::Status(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    };
    let branch = branch
        .strip_prefix("No commits yet on ")
        .or_else(|| branch.strip_prefix("Initial commit on "))
        .unwrap_or(branch);
    let branch = branch.split_once("...").map_or(branch, |(name, _)| name);
    let dirty = if lines.next().is_some() { "*" } else { "" };
    Ok(format!("{branch}{dirty}"))
}
