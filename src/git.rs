//! Checkout discovery ported from corigin-chat-git; remote selection belongs to gh.
use std::path::{Path, PathBuf};
use std::process::Stdio;
use thiserror::Error;
use tokio::process::Command;

#[derive(Debug, Error)]
pub enum Error {
    #[error("failed to run git: {0}")]
    Io(#[from] std::io::Error),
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
