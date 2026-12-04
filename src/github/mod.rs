mod gh_cli;
mod graphql;
mod source;
mod translation;

use std::collections::{HashMap, HashSet, VecDeque};

use crate::model::EventInput;
use thiserror::Error;
use time::OffsetDateTime;
use tokio::task::JoinSet;
use uuid::Uuid;

pub use gh_cli::{Error as GhError, GhCli, PullRequestHead, ResolvedRepository};
use source::GithubPullRequestEvents;
pub use source::SourceError;
pub use translation::TranslationError;

const CONCURRENT_PR_READS: usize = 4;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ResourceKey {
    pub repository_id: String,
    pub resource_kind: String,
    pub provider_object_id: String,
}

pub type ResourceIds = HashMap<ResourceKey, Uuid>;

#[derive(Clone, Debug)]
pub struct PreparedEvent {
    pub event_kind: String,
    pub provider_event_id: String,
    pub source_version: String,
    pub input: EventInput,
    pub occurred_at: OffsetDateTime,
}

#[derive(Clone, Debug)]
pub struct PullRequestState {
    pub head_oid: String,
    pub version: String,
}

pub type PullRequestStates = HashMap<String, PullRequestState>;

#[derive(Clone, Debug)]
pub struct ReplayPosition {
    pub through_millis: u64,
    pub start_millis: u64,
    pub end_millis: u64,
    pub cursor: Option<String>,
}

pub struct SyncWindow {
    pub first_seen_millis: u64,
    pub checkpoint_millis: u64,
    pub through_millis: u64,
    pub replay: ReplayPosition,
}

pub enum EventFetch {
    Direct,
    Backfill,
    Search,
}

pub struct GithubActivity {
    pull_requests: Vec<GithubPullRequestEvents>,
    pub states: PullRequestStates,
    pub replay: ReplayPosition,
    pub searched: bool,
}

impl GithubActivity {
    pub fn has_events(&self) -> bool {
        self.pull_requests
            .iter()
            .any(|activity| !activity.events.is_empty())
    }

    pub fn collect_seeded_head_change(
        &mut self,
        id: &str,
        previous_head: &str,
    ) -> Result<(), CapabilityError> {
        // The latest activity batch ends with its first page, which owns the head event.
        if let Some(activity) = self
            .pull_requests
            .iter_mut()
            .rev()
            .find(|activity| activity.pull_request.id == id)
            && !activity
                .events
                .iter()
                .any(|event| matches!(event, source::GithubSourceEvent::HeadChanged { .. }))
        {
            source::collect_head_change(activity, previous_head)?;
        }
        Ok(())
    }

    #[must_use]
    pub fn resources(&self) -> Vec<ResourceKey> {
        translation::resource_keys(&self.pull_requests)
    }

    pub fn prepare_events(
        &self,
        resource_ids: &ResourceIds,
    ) -> Result<Vec<PreparedEvent>, CapabilityError> {
        Ok(translation::translate(&self.pull_requests, resource_ids)?)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct GithubClient {
    source: GhCli,
}

impl GithubClient {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            source: GhCli::new(),
        }
    }

    pub async fn fetch_events(
        &self,
        repository_id: &str,
        name_with_owner: &str,
        pull_request_ids: &[String],
        window: SyncWindow,
        mut states: PullRequestStates,
        fetch: EventFetch,
    ) -> Result<GithubActivity, CapabilityError> {
        use graphql::repository_events::IssueOrderField::{CREATED_AT, UPDATED_AT};

        let include_search = matches!(fetch, EventFetch::Search);
        let backfill = matches!(fetch, EventFetch::Backfill);
        let (owner, name) = repository_name(name_with_owner)?;
        let start = timestamp(window.first_seen_millis)?;
        let checkpoint = timestamp(window.checkpoint_millis)?;
        let end = timestamp(window.through_millis)?;
        if end < checkpoint {
            return Err(CapabilityError::InvalidTimeRange);
        }
        let mut replay = window.replay;
        let replay_query = search_query(
            owner,
            name,
            timestamp(replay.start_millis)?,
            timestamp(replay.end_millis)?,
        )?;
        let mut pull_requests = Vec::new();
        // Keep recently updated PRs eligible while the search index catches up.
        let recent_start = (checkpoint - time::Duration::seconds(30)).max(start);
        let mut windows = VecDeque::from([(recent_start, end)]);
        let mut include_replay = true;
        let mut direct_ids = HashSet::new();
        while let Some((search_start, search_end)) = windows.pop_front() {
            let mut cursor = None;
            loop {
                let page = source::fetch_repository_events(
                    &self.source,
                    graphql::RepositoryEventsVariables {
                        search_query: search_query(owner, name, search_start, search_end)?,
                        end_cursor: cursor.take(),
                        include_search,
                        replay_query: replay_query.clone(),
                        replay_cursor: replay.cursor.clone(),
                        include_replay: include_search && include_replay,
                        pull_request_ids: if include_replay {
                            pull_request_ids.to_vec()
                        } else {
                            Vec::new()
                        },
                        include_pull_request: include_replay && !pull_request_ids.is_empty(),
                        repository_id: repository_id.to_owned(),
                        include_recent: include_replay && !include_search,
                        recent_count: if backfill { 10 } else { 5 },
                        recent_order: if backfill { UPDATED_AT } else { CREATED_AT },
                    },
                )
                .await?;
                include_replay = false;
                let mut direct = page.selected;
                for snapshot in page.recent {
                    if source::recent_time(&snapshot.updated_at, recent_start)?.is_some() {
                        direct.push(snapshot);
                    }
                }
                if !direct.is_empty() {
                    direct_ids.extend(direct.iter().map(|snapshot| snapshot.id.clone()));
                    self.collect_snapshots(
                        repository_id,
                        direct,
                        start,
                        &mut states,
                        &mut pull_requests,
                    )
                    .await?;
                }
                if let Some(mut history) = page.replay {
                    if history.count > 1000 {
                        if replay.end_millis.saturating_sub(replay.start_millis) <= 1000 {
                            return Err(SourceError::SearchOverflow.into());
                        }
                        replay.end_millis =
                            replay.start_millis + (replay.end_millis - replay.start_millis) / 2;
                        replay.cursor = None;
                    } else {
                        history
                            .snapshots
                            .retain(|snapshot| !direct_ids.contains(&snapshot.id));
                        self.collect_snapshots(
                            repository_id,
                            history.snapshots,
                            start,
                            &mut states,
                            &mut pull_requests,
                        )
                        .await?;
                        replay.cursor = history.next_cursor;
                        if replay.cursor.is_none() {
                            if replay.end_millis >= replay.through_millis {
                                replay.start_millis = window.first_seen_millis;
                                replay.end_millis = window.checkpoint_millis;
                                replay.through_millis = window.checkpoint_millis;
                            } else {
                                replay.start_millis = replay.end_millis;
                                replay.end_millis = replay.through_millis;
                            }
                        }
                    }
                }
                let Some(mut search) = page.search else {
                    break;
                };
                if search.count > 1000 {
                    if search_end - search_start <= time::Duration::seconds(1) {
                        return Err(SourceError::SearchOverflow.into());
                    }
                    let middle = search_start + (search_end - search_start) / 2;
                    windows.push_front((middle, search_end));
                    windows.push_front((search_start, middle));
                    break;
                }
                search
                    .snapshots
                    .retain(|snapshot| !direct_ids.contains(&snapshot.id));
                self.collect_snapshots(
                    repository_id,
                    search.snapshots,
                    start,
                    &mut states,
                    &mut pull_requests,
                )
                .await?;
                let Some(next) = search.next_cursor else {
                    break;
                };
                cursor = Some(next);
            }
        }
        let changed_ids = pull_requests
            .iter()
            .map(|activity| activity.pull_request.id.as_str())
            .collect::<HashSet<_>>();
        states.retain(|id, _| changed_ids.contains(id.as_str()));
        Ok(GithubActivity {
            pull_requests,
            states,
            replay,
            searched: include_search,
        })
    }

    async fn collect_snapshots(
        &self,
        repository_id: &str,
        snapshots: Vec<source::PullRequestSnapshot>,
        cutoff: OffsetDateTime,
        states: &mut PullRequestStates,
        activities: &mut Vec<GithubPullRequestEvents>,
    ) -> Result<(), CapabilityError> {
        let mut changed = Vec::new();
        let mut seen = HashSet::new();
        for snapshot in snapshots {
            if snapshot.repository.id != repository_id {
                return Err(CapabilityError::RepositoryMismatch {
                    expected: repository_id.to_owned(),
                    actual: snapshot.repository.id,
                });
            }
            let version = snapshot.version();
            let previous = states.get(&snapshot.id);
            if previous.is_some_and(|state| state.version == version)
                || !seen.insert(snapshot.id.clone())
            {
                continue;
            }
            changed.push((
                snapshot,
                version,
                previous.map(|state| state.head_oid.clone()),
            ));
        }
        let mut pending = changed.into_iter().enumerate();
        loop {
            let batch = pending
                .by_ref()
                .take(CONCURRENT_PR_READS)
                .collect::<Vec<_>>();
            if batch.is_empty() {
                return Ok(());
            }
            let ids = batch
                .iter()
                .map(|(_, (snapshot, _, _))| snapshot.id.clone())
                .collect();
            let nodes = source::fetch_snapshots(&self.source, ids).await?;
            if nodes.len() != batch.len() {
                return Err(SourceError::MissingPullRequest.into());
            }
            let mut reads = JoinSet::new();
            for ((order, (snapshot, version, previous)), node) in batch.into_iter().zip(nodes) {
                let client = self.source;
                reads.spawn(async move {
                    let reflected = snapshot.reflected_in(&node);
                    let id = snapshot.id;
                    let pages =
                        Self::read_activity(&client, node, &id, previous.as_deref(), cutoff)
                            .await?;
                    Ok::<_, source::SourceError>((order, id, reflected.then_some(version), pages))
                });
            }
            let mut results = Vec::new();
            while let Some(result) = reads.join_next().await {
                results.push(result??);
            }
            results.sort_by_key(|(order, ..)| *order);
            for (_, id, version, (head_oid, pages)) in results {
                require_repository(repository_id, &pages)?;
                if let Some(version) = version {
                    states.insert(id, PullRequestState { head_oid, version });
                }
                activities.extend(pages);
            }
        }
    }

    async fn read_activity(
        client: &GhCli,
        node: serde_json::Value,
        id: &str,
        previous: Option<&str>,
        cutoff: OffsetDateTime,
    ) -> Result<(String, Vec<GithubPullRequestEvents>), source::SourceError> {
        let (mut activity, mut continuation) =
            source::collect_snapshot(client, node, id, cutoff).await?;
        if let Some(previous) = previous {
            source::collect_head_change(&mut activity, previous)?;
        }
        let head_oid = activity.pull_request.head_ref_oid.clone();
        let mut pages = vec![activity];
        while let Some(cursor) = continuation {
            let (activity, next) =
                source::fetch_pull_request_events(client, cursor, cutoff).await?;
            pages.push(activity);
            continuation = next;
        }
        // Backward pagination discovers newer pages first.
        pages.reverse();
        Ok((head_oid, pages))
    }
}

fn search_query(
    owner: &str,
    name: &str,
    start: OffsetDateTime,
    end: OffsetDateTime,
) -> Result<String, CapabilityError> {
    // GitHub search indexes second-resolution timestamps. Use one range qualifier;
    // repeating an updated qualifier is not a substitute for a bounded range.
    let format = time::format_description::well_known::Rfc3339;
    let start = start
        .replace_nanosecond(0)
        .map_err(|_| CapabilityError::InvalidTimeRange)?
        .format(&format)
        .map_err(|_| CapabilityError::InvalidTimeRange)?;
    let end = end
        .replace_nanosecond(0)
        .map_err(|_| CapabilityError::InvalidTimeRange)?
        .format(&format)
        .map_err(|_| CapabilityError::InvalidTimeRange)?;
    Ok(format!(
        "repo:{owner}/{name} is:pr updated:{start}..{end} sort:updated-desc"
    ))
}

fn timestamp(millis: u64) -> Result<OffsetDateTime, CapabilityError> {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(millis).saturating_mul(1_000_000))
        .map_err(|_error| CapabilityError::InvalidTimeRange)
}

fn require_repository(
    expected: &str,
    activities: &[GithubPullRequestEvents],
) -> Result<(), CapabilityError> {
    for activity in activities {
        let actual = &activity.pull_request.repository.id;
        if actual != expected {
            return Err(CapabilityError::RepositoryMismatch {
                expected: expected.to_owned(),
                actual: actual.clone(),
            });
        }
    }
    Ok(())
}

fn repository_name(name_with_owner: &str) -> Result<(&str, &str), CapabilityError> {
    let Some((owner, name)) = name_with_owner.split_once('/') else {
        return Err(CapabilityError::InvalidRepositoryName(
            name_with_owner.to_owned(),
        ));
    };
    if owner.is_empty() || name.is_empty() || name.contains('/') {
        return Err(CapabilityError::InvalidRepositoryName(
            name_with_owner.to_owned(),
        ));
    }
    Ok((owner, name))
}

#[derive(Debug, Error)]
pub enum CapabilityError {
    #[error("pull request read task failed")]
    PullRequestRead(#[from] tokio::task::JoinError),
    #[error(transparent)]
    Github(#[from] GhError),
    #[error("invalid GitHub repository name: {0}")]
    InvalidRepositoryName(String),
    #[error("GitHub synchronization cutoff is outside the supported time range")]
    InvalidTimeRange,
    #[error("GitHub returned repository {actual}, expected {expected}")]
    RepositoryMismatch { expected: String, actual: String },
    #[error(transparent)]
    Source(#[from] SourceError),
    #[error(transparent)]
    Translation(#[from] TranslationError),
}

impl CapabilityError {
    pub(crate) fn is_transient(&self) -> bool {
        matches!(
            self,
            Self::Github(GhError::Transient(_))
                | Self::Source(SourceError::Github(GhError::Transient(_)))
        )
    }
}
