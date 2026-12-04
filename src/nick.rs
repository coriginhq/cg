use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;

use uuid::Uuid;

pub fn resolve(viewer_login: Option<&str>) -> String {
    let saved = directory()
        .and_then(|directory| fs::read_to_string(directory.join("nick")))
        .ok();
    [saved.as_deref(), viewer_login]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|handle| !handle.is_empty() && !handle.contains(['\n', '\r']))
        .map(str::to_owned)
        .or_else(|| {
            std::env::var("USER")
                .ok()
                .filter(|user| !user.trim().is_empty())
        })
        .unwrap_or_else(|| "local".to_owned())
}

pub fn disambiguate(
    base: &str,
    pr: Option<u64>,
    branch: Option<&str>,
    is_listener: bool,
    reserved: &BTreeSet<String>,
) -> String {
    let (candidate, branch) = match (is_listener, pr, branch) {
        (true, Some(pr), _) => (format!("{base}#{pr}"), branch),
        (true, None, Some(branch)) if !matches!(branch, "main" | "master") => {
            (format!("{base}/{branch}"), None)
        }
        _ => (base.to_owned(), branch),
    };
    if !reserved.contains(&candidate) {
        return candidate;
    }
    if let Some(branch) = branch {
        let with_branch = format!("{candidate}/{branch}");
        if !reserved.contains(&with_branch) {
            return with_branch;
        }
    }
    numbered(&candidate, reserved)
}

pub fn numbered(base: &str, reserved: &BTreeSet<String>) -> String {
    (2..)
        .map(|number| format!("{base}-{number}"))
        .find(|handle| !reserved.contains(handle))
        .expect("the sequence of numeric suffixes is unbounded")
}

pub fn save(handle: &str) -> io::Result<()> {
    let handle = handle.trim();
    if handle.is_empty() || handle.contains(['\n', '\r']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "nickname must be a non-empty single line",
        ));
    }
    let directory = directory()?;
    fs::create_dir_all(&directory)?;
    let pending = directory.join(format!(".nick-{}", Uuid::now_v7()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&pending)?;
    let result = (|| {
        writeln!(file, "{handle}")?;
        drop(file);
        fs::rename(&pending, directory.join("nick"))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&pending);
    }
    result
}

fn directory() -> io::Result<PathBuf> {
    std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join(".cg"))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is not set"))
}
