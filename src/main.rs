mod chat;
mod git;
mod github;
#[path = "log.rs"]
mod stderr_log;
mod log {
    // Provider logs would overwrite the TUI while it owns the terminal.
    pub(crate) fn record(message: &'static str, fields: serde_json::Value) {
        if !super::chat::terminal_active() {
            super::stderr_log::record(message, fields);
        }
    }

    pub(crate) fn caught(operation: &str, error: &dyn std::fmt::Display) {
        if !super::chat::terminal_active() {
            super::stderr_log::caught(operation, error);
        }
    }
}
mod launcher;
mod model;
mod nick;
mod skill;
mod sqlite;

use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::github::{EventFetch, GhCli, GithubClient, ResolvedRepository};
use crate::model::{DomainEvent, Event, EventInput};
use crate::sqlite::{ImportState, ListenerInfo, Store};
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
        /// Register the listener with this handle.
        #[arg(long = "as", value_name = "HANDLE", value_parser = parse_handle)]
        handle: Option<String>,
    },
    /// Post a local channel message and print its event as JSON.
    Send {
        #[arg(value_parser = parse_message)]
        message: String,
        /// Associate the message with a pull request.
        #[arg(long, value_parser = parse_pr)]
        pr: Option<u64>,
        /// Post as an agent with this handle.
        #[arg(long = "as", value_name = "HANDLE", value_parser = parse_handle)]
        handle: Option<String>,
    },
    /// Open an interactive repository chat.
    Chat {
        /// Set the GitHub poll interval (minimum 1s, default 1s for 12s then 2s).
        #[arg(long, value_name = "DURATION", value_parser = parse_poll_interval)]
        poll_interval: Option<u64>,
        /// Use this local user handle for this chat.
        #[arg(long = "as", value_name = "HANDLE", value_parser = parse_handle)]
        handle: Option<String>,
    },
    /// Set up or inspect the cg skill for coding agents.
    Skill {
        #[command(subcommand)]
        command: skill::SkillCommand,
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
    let (operation, result) = match cli.command {
        Command::Version => {
            eprintln!("cg {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Command::Listen {
            pr,
            event,
            after,
            timeout,
            poll_interval,
            handle,
        } => {
            let future = listen(pr, &event, after, poll_interval, handle);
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
            ("listen", result)
        }
        Command::Chat {
            poll_interval,
            handle,
        } => ("chat", chat::run(poll_interval, handle).await),
        Command::Send {
            message,
            pr,
            handle,
        } => ("send", send(message, pr, handle).await),
        Command::Skill { command } => ("skill", skill::run(command).map_err(Error::from)),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            log::caught(operation, &error);
            eprintln!("cg: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn send(message: String, pr: Option<u64>, handle: Option<String>) -> Result<(), Error> {
    require_checkout().await?;
    let (repository, _) = GhCli::new().current_repository(None).await?;
    let store = open_store().await?;
    let actor = match handle {
        Some(handle) => json!({ "kind": "agent", "handle": handle }),
        None => local_actor(&nick::resolve(repository.viewer_login.as_deref())),
    };
    let event = append_message(&store, &repository.id, message, pr, actor).await?;
    log::record(
        "event.posted",
        json!({ "eventId": event.id, "eventKind": event.input.event.kind, "pr": pr }),
    );
    write_event(&event)
}

fn local_actor(handle: &str) -> serde_json::Value {
    json!({ "kind": "local_user", "handle": handle })
}

async fn append_message(
    store: &Store,
    repository_id: &str,
    message: String,
    pr: Option<u64>,
    actor: serde_json::Value,
) -> Result<Event, Error> {
    let mut payload = json!({ "content": [{ "kind": "text", "text": message }] });
    if let Some(number) = pr {
        payload["pull_request_number"] = json!(number);
    }
    let input = EventInput {
        actor,
        origin: json!({ "kind": "local" }),
        occurred_at: now_millis()?,
        event: DomainEvent {
            kind: "message.created".to_owned(),
            payload,
        },
    };
    Ok(store.append_local_event(repository_id, pr, input).await?)
}

async fn require_checkout() -> Result<PathBuf, Error> {
    let directory = std::env::current_dir()?;
    Ok(crate::git::repository_root(&directory)
        .await?
        .ok_or("not a Git checkout")?)
}

async fn open_store() -> Result<Store, Error> {
    let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
    let path = PathBuf::from(home).join(".cg/store.sqlite3");
    loop {
        match Store::open(&path).await {
            Ok(store) => return Ok(store),
            Err(crate::sqlite::Error::Database(error)) if crate::sqlite::is_busy(&error) => {
                log::caught("openStore", &error);
                tokio::time::sleep(STORE_READ_INTERVAL).await;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn write_event(event: &Event) -> Result<(), Error> {
    let line = serde_json::to_vec(event)?;
    let mut stdout = io::stdout().lock();
    stdout.write_all(&line)?;
    stdout.write_all(b"\n")?;
    stdout.flush()?;
    Ok(())
}

async fn listen(
    pr: Option<u64>,
    kinds: &[String],
    after: Option<Uuid>,
    poll_interval: Option<u64>,
    handle: Option<String>,
) -> Result<(), Error> {
    let root = require_checkout().await?;
    let (repository, head) = GhCli::new().current_repository(pr).await?;
    let store = open_store().await?;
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
    let (launcher, branch) = if handle.is_none() {
        (launcher::detect(), git::current_branch(&root).await)
    } else {
        (None, None)
    };
    // GitHub reports event times at second precision.
    let started_at = now_millis()?;
    let first_seen = started_at / 1_000 * 1_000;
    let occurred_since = after.is_none().then_some(first_seen);
    let _registration = store.register_listener(&repository.id, |reserved| ListenerInfo {
        handle: Some(handle.unwrap_or_else(|| {
            nick::disambiguate(
                launcher.unwrap_or("listener"),
                pr,
                branch.as_deref(),
                true,
                reserved,
            )
        })),
        kind: None,
        pull_request_id: head.as_ref().map(|head| head.id.clone()),
        pull_request_number: pr,
        started_at,
    })?;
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
            write_event(&event)?;
            log::record(
                "event.reported",
                json!({
                    "eventId": event.id, "eventKind": event.input.event.kind,
                    "occurredAt": event.input.occurred_at, "pr": pr,
                }),
            );
            return Ok(());
        }
        let interval = github_poll_interval(poll_interval, ready_at);
        match synchronize_github(&store, &github, &repository, first_seen, interval, 0).await {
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

fn github_poll_interval(poll_interval: Option<u64>, ready_at: Instant) -> u64 {
    poll_interval.unwrap_or_else(|| {
        if ready_at.elapsed() < FAST_POLL_DURATION {
            FAST_POLL_INTERVAL_MILLIS
        } else {
            DEFAULT_POLL_INTERVAL_MILLIS
        }
    })
}

/// Synchronizes GitHub events for one repository. The store owns contention,
/// identities, append order, and the atomic checkpoint advance.
async fn synchronize_github(
    store: &Store,
    github: &GithubClient,
    repository: &ResolvedRepository,
    first_seen: u64,
    interval: u64,
    backfill_millis: u64,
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
            let mut direct_window = window();
            let (direct_ids, fetch) = if import.fresh && backfill_millis > 0 {
                direct_window.first_seen_millis = direct_window
                    .first_seen_millis
                    .saturating_sub(backfill_millis);
                direct_window.checkpoint_millis = direct_window
                    .checkpoint_millis
                    .saturating_sub(backfill_millis);
                (&[][..], EventFetch::Backfill)
            } else {
                (pull_request_ids.as_slice(), EventFetch::Direct)
            };
            let activity = github
                .fetch_events(
                    &repository.id,
                    &repository.name_with_owner,
                    direct_ids,
                    direct_window,
                    states,
                    fetch,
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
                    EventFetch::Search,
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

fn parse_handle(value: &str) -> Result<String, String> {
    if value.trim().is_empty() {
        return Err("handle must contain a non-whitespace character".to_owned());
    }
    Ok(value.to_owned())
}

fn parse_message(value: &str) -> Result<String, String> {
    if value.trim().is_empty() {
        return Err("message must contain a non-whitespace character".to_owned());
    }
    Ok(value.to_owned())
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
