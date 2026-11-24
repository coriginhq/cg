mod git;
mod github;
mod log;
mod model;
mod sqlite;

use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::github::{GhCli, GithubClient, ResolvedRepository};
use crate::sqlite::{ImportState, Store};
use clap::{Parser, Subcommand};
use serde_json::json;
use uuid::Uuid;

const SEARCH_INTERVAL_MILLIS: u64 = 4_000;
const DEFAULT_POLL_INTERVAL_MILLIS: u64 = 2_000;
const FAST_POLL_INTERVAL_MILLIS: u64 = 1_000;
const FAST_POLL_DURATION: Duration = Duration::from_secs(12);
const STORE_READ_INTERVAL: Duration = Duration::from_millis(100);

type Error = Box<dyn std::error::Error + Send + Sync>;

#[derive(Parser)]
#[command(name = "cg", version, about = "Wait for one GitHub repository event.")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print one matching event as JSON, then exit.
    Listen {
        /// Listen to one pull request, including its review-thread comments.
        #[arg(long, value_parser = parse_pr)]
        pr: Option<u64>,
        /// Match an exact event kind. May be repeated.
        #[arg(long, value_name = "KIND", value_parser = parse_kind)]
        event: Vec<String>,
        /// Resume after an event ID previously recorded for this repository.
        #[arg(long, value_name = "EVENT-ID")]
        after: Option<Uuid>,
        /// Exit 8 if no matching event arrives within this duration (5s, 15m, 1h).
        #[arg(long, value_parser = humantime::parse_duration)]
        timeout: Option<Duration>,
        /// Set the GitHub poll interval (minimum 1s, default 1s for 12s then 2s).
        #[arg(long, value_name = "DURATION", value_parser = parse_poll_interval)]
        poll_interval: Option<u64>,
    },
    /// Print the version.
    Version,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            // stdout is reserved for the single event line, including for help/version.
            let code = if error.use_stderr() { 1 } else { 0 };
            if code != 0 {
                log::caught("parseArguments", &error);
            }
            eprint!("{error}");
            return ExitCode::from(code);
        }
    };
    match cli.command {
        Command::Version => {
            eprintln!("cg {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Command::Listen {
            pr,
            event,
            after,
            timeout,
            poll_interval,
        } => {
            let future = listen(pr, &event, after, poll_interval);
            let result = if let Some(timeout) = timeout {
                match tokio::time::timeout(timeout, future).await {
                    Ok(result) => result,
                    Err(error) => {
                        log::caught("listenTimeout", &error);
                        return ExitCode::from(8);
                    }
                }
            } else {
                future.await
            };
            match result {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    log::caught("listen", &error);
                    eprintln!("cg: {error}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

async fn listen(
    pr: Option<u64>,
    kinds: &[String],
    after: Option<Uuid>,
    poll_interval: Option<u64>,
) -> Result<(), Error> {
    let directory = std::env::current_dir()?;
    crate::git::repository_root(&directory)
        .await?
        .ok_or("not a Git checkout")?;
    let (repository, head) = GhCli::new().current_repository(pr).await?;
    let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
    let path = PathBuf::from(home).join(".cg/store.sqlite3");
    let store = loop {
        match Store::open(&path).await {
            Ok(store) => break store,
            Err(crate::sqlite::Error::Database(error)) if crate::sqlite::is_busy(&error) => {
                log::caught("openStore", &error);
                tokio::time::sleep(STORE_READ_INTERVAL).await;
            }
            Err(error) => return Err(error.into()),
        }
    };
    let github = GithubClient::new();
    // Validate an explicit cursor before a network import; never silently reset it.
    let explicit_cursor = match after {
        Some(id) => Some(store.ordinal(&repository.id, id).await?),
        None => None,
    };
    if let Some(head) = &head {
        loop {
            match store.seed_pull_request_head(&repository.id, head).await {
                Ok(()) => break,
                Err(crate::sqlite::Error::Database(error)) if crate::sqlite::is_busy(&error) => {
                    log::caught("seedPullRequestHead", &error);
                    tokio::time::sleep(STORE_READ_INTERVAL).await;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
    let cursor = match explicit_cursor {
        Some(cursor) => cursor,
        None => store.latest_ordinal(&repository.id).await?,
    };
    // GitHub reports event times at second precision.
    let first_seen = now_millis()? / 1_000 * 1_000;
    let occurred_since = after.is_none().then_some(first_seen);
    let _registration = head
        .as_ref()
        .map(|head| store.register_pull_request(&repository.id, &head.id))
        .transpose()?;
    let ready_at = Instant::now();
    eprintln!("Listening for events.");
    log::record(
        "listener.ready",
        json!({
            "repositoryId": repository.id, "pr": pr, "eventKinds": kinds,
            "readinessAt": first_seen, "after": after, "ordinal": cursor,
            "pullRequestId": head.as_ref().map(|head| &head.id),
            "headOid": head.as_ref().map(|head| &head.oid),
        }),
    );
    loop {
        if let Some(event) = store
            .first_after(&repository.id, cursor, pr, kinds, occurred_since)
            .await?
        {
            let line = serde_json::to_vec(&event)?;
            let mut stdout = io::stdout().lock();
            stdout.write_all(&line)?;
            stdout.write_all(b"\n")?;
            stdout.flush()?;
            log::record(
                "event.reported",
                json!({
                    "eventId": event.id, "eventKind": event.input.event.kind,
                    "occurredAt": event.input.occurred_at, "pr": pr,
                }),
            );
            return Ok(());
        }
        let interval = poll_interval.unwrap_or_else(|| {
            if ready_at.elapsed() < FAST_POLL_DURATION {
                FAST_POLL_INTERVAL_MILLIS
            } else {
                DEFAULT_POLL_INTERVAL_MILLIS
            }
        });
        match synchronize_github(&store, &github, &repository, first_seen, interval).await {
            Ok(true) => {}
            Ok(false) => tokio::time::sleep(STORE_READ_INTERVAL).await,
            Err(error)
                if error
                    .downcast_ref::<crate::github::CapabilityError>()
                    .is_some_and(crate::github::CapabilityError::is_transient) => {}
            Err(error) => return Err(error),
        }
    }
}

/// Repository-scoped port of app-server's synchronize_github. The store owns
/// contention, identities, append order, and the atomic checkpoint advance.
async fn synchronize_github(
    store: &Store,
    github: &GithubClient,
    repository: &ResolvedRepository,
    first_seen: u64,
    interval: u64,
) -> Result<bool, Error> {
    let poll_started = Instant::now();
    match store
        .begin_import(&repository.id, now_millis()?, first_seen, interval)
        .await?
    {
        ImportState::Busy | ImportState::Idle => Ok(false),
        ImportState::Active(import) => {
            let pull_request_ids = store.active_pull_requests(&repository.id)?;
            let states = import.pull_request_states().await?;
            let window = || crate::github::SyncWindow {
                first_seen_millis: import.window.first_seen_millis,
                checkpoint_millis: import.window.checkpoint_millis,
                through_millis: import.window.through_millis,
                replay: import.window.replay.clone(),
            };
            let activity = github
                .fetch_events(
                    &repository.id,
                    &repository.name_with_owner,
                    &pull_request_ids,
                    window(),
                    states,
                    false,
                )
                .await?;
            let has_events = activity.has_events();
            import.finish(activity).await?;
            let search_lag = import
                .window
                .through_millis
                .saturating_sub(import.window.checkpoint_millis);
            if !has_events && search_lag >= SEARCH_INTERVAL_MILLIS {
                let search = github.fetch_events(
                    &repository.id,
                    &repository.name_with_owner,
                    &[],
                    window(),
                    import.pull_request_states().await?,
                    true,
                );
                if pull_request_ids.is_empty() {
                    import.finish(search.await?).await?;
                } else {
                    let search_budget = Duration::from_millis(interval)
                        .saturating_sub(poll_started.elapsed())
                        .min(Duration::from_secs(1));
                    if !search_budget.is_zero()
                        && let Ok(activity) = tokio::time::timeout(search_budget, search).await
                    {
                        import.finish(activity?).await?;
                    }
                }
            }
            Ok(true)
        }
    }
}

fn now_millis() -> Result<u64, Error> {
    Ok(u64::try_from(
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
    )?)
}

fn parse_poll_interval(value: &str) -> Result<u64, String> {
    let duration = humantime::parse_duration(value).map_err(|error| error.to_string())?;
    let millis = duration.as_millis();
    if millis < u128::from(FAST_POLL_INTERVAL_MILLIS) {
        return Err("poll interval must be at least 1s".to_owned());
    }
    if millis > i64::MAX as u128 {
        return Err("poll interval is too large".to_owned());
    }
    Ok(millis as u64)
}

fn parse_pr(value: &str) -> Result<u64, String> {
    value
        .parse::<u64>()
        .ok()
        .filter(|number| *number > 0 && *number <= i64::MAX as u64)
        .ok_or_else(|| "expected a positive pull request number".to_owned())
}

fn parse_kind(value: &str) -> Result<String, String> {
    if crate::model::KINDS.contains(&value) {
        Ok(value.to_owned())
    } else {
        Err(format!(
            "unsupported event kind {value}; see README.md for reported kinds"
        ))
    }
}
