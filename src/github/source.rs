use std::num::TryFromIntError;

use serde::Deserialize;
use serde_json::Value;
use thiserror::Error;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::github::gh_cli::{Error as GhError, GhCli};
use crate::github::graphql::{
    PullRequestEvents, PullRequestEventsVariables, RepositoryEvents, RepositoryEventsVariables,
};

pub(crate) struct RepositoryEventsPage {
    pub selected: Vec<PullRequestSnapshot>,
    pub recent: Vec<PullRequestSnapshot>,
    pub search: Option<GithubSearchPage>,
    pub replay: Option<GithubSearchPage>,
}

pub(crate) struct GithubSearchPage {
    pub snapshots: Vec<PullRequestSnapshot>,
    pub next_cursor: Option<String>,
    pub count: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PullRequestSnapshot {
    pub id: String,
    pub head_ref_oid: String,
    pub updated_at: String,
    pub repository: GithubRepositoryRef,
    pub status_check_rollup: Option<serde_json::Value>,
    pub review_threads: serde_json::Value,
    pub timeline_items: serde_json::Value,
}

impl PullRequestSnapshot {
    pub fn version(&self) -> String {
        let mut checks = self.status_check_rollup.clone().unwrap_or_default();
        normalize_checks(&mut checks);
        serde_json::json!([
            self.updated_at,
            self.head_ref_oid,
            checks,
            self.review_threads,
            self.timeline_items
        ])
        .to_string()
    }

    // The detail query uses wider pages. Compare the discovery summary against
    // the actual detail connections before treating that version as handled.
    pub fn reflected_in(&self, detail: &Value) -> bool {
        if detail["headRefOid"] != self.head_ref_oid || detail["updatedAt"] != self.updated_at {
            return false;
        }
        let mut checks = detail["statusCheckRollup"].clone();
        let mut expected_checks = self.status_check_rollup.clone().unwrap_or_default();
        normalize_checks(&mut checks);
        normalize_checks(&mut expected_checks);
        if !reflects_summary(&checks, &expected_checks)
            || !reflects_summary(&detail["reviewThreads"], &self.review_threads)
            || detail["activityTimeline"] != self.timeline_items
        {
            return false;
        }

        let timeline = &detail["timelineItems"];
        let latest = timeline["nodes"].as_array().and_then(|nodes| {
            nodes.iter().rfind(|node| {
                matches!(
                    node["__typename"].as_str(),
                    Some("IssueComment" | "PullRequestReview")
                )
            })
        });
        match (latest, self.timeline_items["nodes"].get(0)) {
            (Some(actual), Some(expected)) => reflects_summary(actual, expected),
            (None, None) => true,
            (None, Some(_)) => timeline["pageInfo"]["hasPreviousPage"] == true,
            (Some(_), None) => false,
        }
    }
}

// Discovery selects a subset of the detail fields and only the last node
// from each connection. Count and timestamp fields still have to agree.
fn reflects_summary(detail: &Value, summary: &Value) -> bool {
    match (detail, summary) {
        (Value::Object(detail), Value::Object(summary)) => summary.iter().all(|(key, value)| {
            detail
                .get(key)
                .is_some_and(|field| reflects_summary(field, value))
        }),
        (Value::Array(detail), Value::Array(summary)) if !summary.is_empty() => detail
            .len()
            .checked_sub(summary.len())
            .is_some_and(|start| {
                detail[start..]
                    .iter()
                    .zip(summary)
                    .all(|(actual, expected)| reflects_summary(actual, expected))
            }),
        _ => detail == summary,
    }
}

fn normalize_checks(checks: &mut Value) {
    // Check names and statuses are queried for diagnostics only.
    if let Some(nodes) = checks
        .pointer_mut("/contexts/nodes")
        .and_then(Value::as_array_mut)
    {
        for node in nodes.iter_mut().filter_map(Value::as_object_mut) {
            node.remove("name");
            node.remove("status");
        }
    }
    for path in [
        "/contexts/checkRunCountsByState",
        "/contexts/statusContextCountsByState",
    ] {
        if let Some(buckets) = checks
            .pointer_mut(path)
            .and_then(serde_json::Value::as_array_mut)
        {
            buckets.retain(|bucket| bucket["count"].as_u64().unwrap_or(0) != 0);
            buckets.sort_by(|a, b| a["state"].as_str().cmp(&b["state"].as_str()));
        }
    }
}

pub(crate) struct GithubEventCursor {
    pull_request: GithubPullRequest,
    timeline_cursor: Option<String>,
    checks_cursor: Option<String>,
}

pub(crate) struct GithubPullRequestEvents {
    pub pull_request: GithubPullRequest,
    pub events: Vec<GithubSourceEvent>,
}

#[derive(Clone, Debug)]
pub(crate) struct GithubPullRequest {
    pub repository: GithubRepositoryRef,
    pub id: String,
    pub number: u64,
    pub title: String,
    pub body: String,
    pub state: String,
    pub is_draft: bool,
    pub author: Option<GithubActor>,
    pub head_author: Option<GithubActor>,
    pub assignees: Vec<GithubActor>,
    pub labels: Vec<String>,
    pub base_repository: Option<GithubRepositoryRef>,
    pub base_ref_name: String,
    pub base_ref_oid: String,
    pub head_repository: Option<GithubRepositoryRef>,
    pub head_ref_name: String,
    pub head_ref_oid: String,
    pub review_decision: Option<String>,
    pub merge_state: String,
    pub created_at: String,
    pub updated_at: String,
    pub url: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GithubActor {
    pub id: String,
    pub login: String,
    pub url: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GithubAutomation {
    pub id: String,
    pub name: String,
    pub url: String,
}

#[derive(Clone, Debug)]
pub(crate) enum GithubEventActor {
    ExternalAccount(GithubActor),
    Automation(GithubAutomation),
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GithubRepositoryRef {
    pub id: String,
    pub name_with_owner: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GithubComment {
    pub id: String,
    pub author: Option<GithubActor>,
    pub editor: Option<GithubActor>,
    pub body: String,
    pub created_at: String,
    pub last_edited_at: Option<String>,
    pub updated_at: String,
    pub url: String,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub line: Option<u64>,
    #[serde(default)]
    pub original_line: Option<u64>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GithubReview {
    pub id: String,
    pub author: Option<GithubActor>,
    pub editor: Option<GithubActor>,
    pub body: String,
    pub state: String,
    pub commit: Option<GithubCommit>,
    pub submitted_at: Option<String>,
    pub last_edited_at: Option<String>,
    pub url: String,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct GithubCommit {
    pub oid: String,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum ChangeProposalAction {
    Created,
    Updated,
    Closed,
    Reopened,
    Merged,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum CommentAction {
    Created,
    Edited,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum ReviewAction {
    Submitted,
    Edited,
    Dismissed,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum CheckAction {
    Started,
    Completed,
}

#[derive(Clone, Debug)]
pub(crate) struct GithubCheck {
    pub id: String,
    pub name: String,
    pub result: Option<String>,
    pub details_url: Option<String>,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    pub url: Option<String>,
    pub actor: GithubEventActor,
}

#[derive(Clone, Debug)]
pub(crate) enum GithubSourceEvent {
    HeadChanged {
        previous_head_oid: String,
        actor: GithubActor,
        occurred_at: OffsetDateTime,
    },
    ChangeProposal {
        action: ChangeProposalAction,
        event_id: String,
        actor: GithubActor,
        occurred_at: OffsetDateTime,
    },
    Comment {
        action: CommentAction,
        event_id: String,
        actor: GithubActor,
        occurred_at: OffsetDateTime,
        comment: GithubComment,
    },
    Review {
        action: ReviewAction,
        event_id: String,
        actor: GithubActor,
        occurred_at: OffsetDateTime,
        review: GithubReview,
    },
    Check {
        action: CheckAction,
        event_id: String,
        occurred_at: OffsetDateTime,
        check: GithubCheck,
    },
}

pub(crate) async fn fetch_repository_events(
    client: &GhCli,
    variables: RepositoryEventsVariables,
) -> Result<RepositoryEventsPage, SourceError> {
    let response = client
        .query_as::<RepositoryEvents, RepositoryEventsResponse>(variables)
        .await?;
    Ok(RepositoryEventsPage {
        selected: response
            .selected
            .unwrap_or_default()
            .into_iter()
            .flatten()
            .collect(),
        recent: response
            .repository
            .and_then(|repository| repository.pull_requests.nodes)
            .unwrap_or_default()
            .into_iter()
            .flatten()
            .collect(),
        search: response.search.map(SearchPage::into_page).transpose()?,
        replay: response.replay.map(SearchPage::into_page).transpose()?,
    })
}

pub(crate) async fn fetch_snapshots(
    client: &GhCli,
    pull_request_ids: Vec<String>,
) -> Result<Vec<Value>, SourceError> {
    let response = client
        .query_as::<crate::github::graphql::PullRequestSnapshot, PullRequestSnapshotResponse>(
            crate::github::graphql::pull_request_snapshot::Variables {
                pull_request_ids,
                timeline_cursor: None,
                checks_cursor: None,
                thread_cursor: None,
                comment_cursor: None,
                include_timeline: true,
                include_checks: true,
            },
        )
        .await?;
    response
        .nodes
        .into_iter()
        .map(|node| node.ok_or(SourceError::MissingPullRequest))
        .collect()
}

pub(crate) async fn collect_snapshot(
    client: &GhCli,
    node: Value,
    pull_request_id: &str,
    cutoff: OffsetDateTime,
) -> Result<(GithubPullRequestEvents, Option<GithubEventCursor>), SourceError> {
    let PullRequestSnapshotNode::PullRequest(mut page) =
        serde_json::from_value(node).map_err(GhError::DecodeResponse)?;
    if page.id != pull_request_id {
        return Err(SourceError::PullRequestMismatch);
    }
    let threads = page
        .review_threads
        .take()
        .ok_or(SourceError::MissingThreads)?;
    let (mut activity, continuation) = collect_pull_request(page, cutoff)?;
    collect_review_threads(client, &mut activity, threads, cutoff).await?;
    Ok((activity, continuation))
}

pub(crate) fn collect_head_change(
    activity: &mut GithubPullRequestEvents,
    previous: &str,
) -> Result<(), SourceError> {
    if activity.pull_request.head_ref_oid != previous
        && let Some(actor) = activity.pull_request.head_author.clone()
    {
        let occurred_at = OffsetDateTime::parse(&activity.pull_request.updated_at, &Rfc3339)
            .map_err(SourceError::ParseTime)?;
        activity.events.push(GithubSourceEvent::HeadChanged {
            previous_head_oid: previous.to_owned(),
            actor,
            occurred_at,
        });
    }
    Ok(())
}

async fn collect_review_threads(
    client: &GhCli,
    activity: &mut GithubPullRequestEvents,
    mut threads: Connection<ReviewThreadPage>,
    cutoff: OffsetDateTime,
) -> Result<(), SourceError> {
    loop {
        for thread in threads
            .nodes
            .take()
            .unwrap_or_default()
            .into_iter()
            .flatten()
        {
            let mut comments = thread.comments;
            loop {
                for mut comment in comments
                    .nodes
                    .take()
                    .unwrap_or_default()
                    .into_iter()
                    .flatten()
                {
                    comment.thread_id = Some(thread.id.clone());
                    comment.line = comment.line.or(comment.original_line);
                    collect_comment(comment, cutoff, &mut activity.events)?;
                }
                let Some(cursor) = comments.page_info.previous_cursor()? else {
                    break;
                };
                let response = client
                    .query_as::<crate::github::graphql::ReviewComments, ReviewCommentsResponse>(
                        crate::github::graphql::review_comments::Variables {
                            thread_id: thread.id.clone(),
                            comment_cursor: Some(cursor),
                        },
                    )
                    .await?;
                let page = response.node.ok_or(SourceError::MissingThreads)?;
                if page.id != thread.id {
                    return Err(SourceError::PullRequestMismatch);
                }
                comments = page.comments;
            }
        }
        let Some(cursor) = threads.page_info.previous_cursor()? else {
            return Ok(());
        };
        let response = client
            .query_as::<crate::github::graphql::ReviewThreads, ReviewThreadsResponse>(
                crate::github::graphql::review_threads::Variables {
                    comment_cursor: None,
                    pull_request_id: activity.pull_request.id.clone(),
                    thread_cursor: Some(cursor),
                },
            )
            .await?;
        let page = response.node.ok_or(SourceError::MissingThreads)?;
        if page.id != activity.pull_request.id {
            return Err(SourceError::PullRequestMismatch);
        }
        threads = page.review_threads;
    }
}

#[derive(Deserialize)]
struct ReviewCommentsResponse {
    node: Option<ReviewThreadPage>,
}

#[derive(Deserialize)]
struct ReviewThreadPage {
    id: String,
    comments: Connection<GithubComment>,
}

#[derive(Deserialize)]
struct ReviewThreadsResponse {
    node: Option<ReviewThreadsPage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewThreadsPage {
    id: String,
    review_threads: Connection<ReviewThreadPage>,
}

fn collect_pull_request(
    page: GithubPullRequestPage,
    cutoff: OffsetDateTime,
) -> Result<(GithubPullRequestEvents, Option<GithubEventCursor>), SourceError> {
    let pull_request = GithubPullRequest::try_from(&page)?;
    let mut events = Vec::new();
    if let Some(actor) = pull_request.author.clone()
        && let Some(created_at) = recent_time(&pull_request.created_at, cutoff)?
    {
        events.push(GithubSourceEvent::ChangeProposal {
            action: ChangeProposalAction::Created,
            event_id: format!("{}:created", pull_request.id),
            actor,
            occurred_at: created_at,
        });
    }
    let timeline_items = page.timeline_items.ok_or(SourceError::MissingTimeline)?;
    let (timeline_cursor, checks_cursor) = collect_event_connections(
        Some(timeline_items),
        page.status_check_rollup,
        cutoff,
        &mut events,
    )?;
    let continuation = event_cursor(pull_request.clone(), timeline_cursor, checks_cursor);
    Ok((
        GithubPullRequestEvents {
            pull_request,
            events,
        },
        continuation,
    ))
}

pub(crate) async fn fetch_pull_request_events(
    client: &GhCli,
    cursor: GithubEventCursor,
    cutoff: OffsetDateTime,
) -> Result<(GithubPullRequestEvents, Option<GithubEventCursor>), SourceError> {
    let include_timeline = cursor.timeline_cursor.is_some();
    let include_checks = cursor.checks_cursor.is_some();
    let response = client
        .query_as::<PullRequestEvents, PullRequestEventsResponse>(PullRequestEventsVariables {
            pull_request_id: cursor.pull_request.id.clone(),
            timeline_cursor: cursor.timeline_cursor,
            checks_cursor: cursor.checks_cursor,
            include_timeline,
            include_checks,
        })
        .await
        .map_err(SourceError::Github)?;
    let Some(PullRequestNode::PullRequest(page)) = response.node else {
        return Err(SourceError::MissingPullRequest);
    };
    if page.id != cursor.pull_request.id {
        return Err(SourceError::PullRequestMismatch);
    }
    let mut events = Vec::new();
    let (timeline_cursor, checks_cursor) = collect_event_connections(
        page.timeline_items,
        page.status_check_rollup,
        cutoff,
        &mut events,
    )?;
    let continuation = event_cursor(cursor.pull_request.clone(), timeline_cursor, checks_cursor);
    Ok((
        GithubPullRequestEvents {
            pull_request: cursor.pull_request,
            events,
        },
        continuation,
    ))
}

fn collect_event_connections(
    timeline_items: Option<Connection<TimelineItemPage>>,
    status_check_rollup: Option<StatusCheckRollupPage>,
    cutoff: OffsetDateTime,
    events: &mut Vec<GithubSourceEvent>,
) -> Result<(Option<String>, Option<String>), SourceError> {
    let timeline_cursor = if let Some(timeline) = timeline_items {
        collect_timeline(timeline.nodes, cutoff, events)?;
        timeline.page_info.previous_cursor()?
    } else {
        None
    };
    let checks_cursor = if let Some(rollup) = status_check_rollup {
        collect_checks(Some(&rollup), cutoff, events)?;
        rollup.contexts.page_info.previous_cursor()?
    } else {
        None
    };
    Ok((timeline_cursor, checks_cursor))
}

fn event_cursor(
    pull_request: GithubPullRequest,
    timeline_cursor: Option<String>,
    checks_cursor: Option<String>,
) -> Option<GithubEventCursor> {
    (timeline_cursor.is_some() || checks_cursor.is_some()).then_some(GithubEventCursor {
        pull_request,
        timeline_cursor,
        checks_cursor,
    })
}

fn collect_timeline(
    nodes: Option<Vec<Option<TimelineItemPage>>>,
    cutoff: OffsetDateTime,
    events: &mut Vec<GithubSourceEvent>,
) -> Result<(), SourceError> {
    for node in nodes.unwrap_or_default().into_iter().flatten() {
        match node {
            TimelineItemPage::IssueComment(comment) => collect_comment(comment, cutoff, events)?,
            TimelineItemPage::PullRequestReview(review) => {
                collect_review(review, cutoff, events)?;
            }
            TimelineItemPage::ReviewDismissedEvent {
                id,
                actor,
                created_at,
                review,
            } => {
                if let Some(event_actor) = actor
                    && let Some(occurred_at) = recent_time(&created_at, cutoff)?
                {
                    events.push(GithubSourceEvent::Review {
                        action: ReviewAction::Dismissed,
                        event_id: id,
                        actor: event_actor,
                        occurred_at,
                        review: review.ok_or(SourceError::MissingReview)?,
                    });
                }
            }
            TimelineItemPage::ClosedEvent(event) => {
                collect_change_proposal(
                    ChangeProposalAction::Closed,
                    event.id,
                    event.actor,
                    &event.created_at,
                    cutoff,
                    events,
                )?;
            }
            TimelineItemPage::ReopenedEvent(event) => {
                collect_change_proposal(
                    ChangeProposalAction::Reopened,
                    event.id,
                    event.actor,
                    &event.created_at,
                    cutoff,
                    events,
                )?;
            }
            TimelineItemPage::MergedEvent(event) => {
                collect_change_proposal(
                    ChangeProposalAction::Merged,
                    event.id,
                    event.actor,
                    &event.created_at,
                    cutoff,
                    events,
                )?;
            }
            TimelineItemPage::AssignedEvent(event)
            | TimelineItemPage::BaseRefChangedEvent(event)
            | TimelineItemPage::ConvertToDraftEvent(event)
            | TimelineItemPage::LabeledEvent(event)
            | TimelineItemPage::ReadyForReviewEvent(event)
            | TimelineItemPage::RenamedTitleEvent(event)
            | TimelineItemPage::UnassignedEvent(event)
            | TimelineItemPage::UnlabeledEvent(event) => {
                collect_change_proposal(
                    ChangeProposalAction::Updated,
                    event.id,
                    event.actor,
                    &event.created_at,
                    cutoff,
                    events,
                )?;
            }
        }
    }
    Ok(())
}

fn collect_change_proposal(
    action: ChangeProposalAction,
    event_id: String,
    actor: Option<GithubActor>,
    timestamp: &str,
    cutoff: OffsetDateTime,
    events: &mut Vec<GithubSourceEvent>,
) -> Result<(), SourceError> {
    if let Some(event_actor) = actor
        && let Some(occurred_at) = recent_time(timestamp, cutoff)?
    {
        events.push(GithubSourceEvent::ChangeProposal {
            action,
            event_id,
            actor: event_actor,
            occurred_at,
        });
    }
    Ok(())
}

fn collect_comment(
    comment: GithubComment,
    cutoff: OffsetDateTime,
    events: &mut Vec<GithubSourceEvent>,
) -> Result<(), SourceError> {
    if let Some(actor) = comment.author.clone()
        && let Some(occurred_at) = recent_time(&comment.created_at, cutoff)?
    {
        events.push(GithubSourceEvent::Comment {
            action: CommentAction::Created,
            event_id: format!("{}:created", comment.id),
            actor,
            occurred_at,
            comment: comment.clone(),
        });
    }
    if let Some(actor) = comment.editor.clone().or_else(|| comment.author.clone())
        && let Some(edited_at) = comment.last_edited_at.as_deref()
        && let Some(occurred_at) = recent_time(edited_at, cutoff)?
    {
        events.push(GithubSourceEvent::Comment {
            action: CommentAction::Edited,
            event_id: format!("{}:edited", comment.id),
            actor,
            occurred_at,
            comment,
        });
    }
    Ok(())
}

fn collect_review(
    review: GithubReview,
    cutoff: OffsetDateTime,
    events: &mut Vec<GithubSourceEvent>,
) -> Result<(), SourceError> {
    if let Some(actor) = review.author.clone()
        && let Some(submitted_at) = review.submitted_at.as_deref()
        && let Some(occurred_at) = recent_time(submitted_at, cutoff)?
    {
        events.push(GithubSourceEvent::Review {
            action: ReviewAction::Submitted,
            event_id: format!("{}:submitted", review.id),
            actor,
            occurred_at,
            review: review.clone(),
        });
    }
    if let Some(actor) = review.editor.clone().or_else(|| review.author.clone())
        && let Some(edited_at) = review.last_edited_at.as_deref()
        && let Some(occurred_at) = recent_time(edited_at, cutoff)?
    {
        events.push(GithubSourceEvent::Review {
            action: ReviewAction::Edited,
            event_id: format!("{}:edited", review.id),
            actor,
            occurred_at,
            review,
        });
    }
    Ok(())
}

fn collect_checks(
    rollup: Option<&StatusCheckRollupPage>,
    cutoff: OffsetDateTime,
    events: &mut Vec<GithubSourceEvent>,
) -> Result<(), SourceError> {
    let Some(check_rollup) = rollup else {
        return Ok(());
    };
    for node in check_rollup
        .contexts
        .nodes
        .iter()
        .flatten()
        .flatten()
        .cloned()
    {
        let Some((check, started_at, completed_at)) = node.into_record() else {
            continue;
        };
        if let Some(started_time) = started_at.as_deref()
            && let Some(occurred_at) = recent_time(started_time, cutoff)?
        {
            events.push(GithubSourceEvent::Check {
                action: CheckAction::Started,
                event_id: format!("{}:started", check.id),
                occurred_at,
                check: check.clone(),
            });
        }
        if let Some(completed_time) = completed_at.as_deref()
            && let Some(occurred_at) = recent_time(completed_time, cutoff)?
        {
            events.push(GithubSourceEvent::Check {
                action: CheckAction::Completed,
                event_id: format!("{}:completed", check.id),
                occurred_at,
                check,
            });
        }
    }
    Ok(())
}

pub(crate) fn recent_time(
    timestamp: &str,
    cutoff: OffsetDateTime,
) -> Result<Option<OffsetDateTime>, SourceError> {
    let parsed = OffsetDateTime::parse(timestamp, &Rfc3339).map_err(SourceError::ParseTime)?;
    Ok((parsed >= cutoff).then_some(parsed))
}

impl TryFrom<&GithubPullRequestPage> for GithubPullRequest {
    type Error = SourceError;

    fn try_from(page: &GithubPullRequestPage) -> Result<Self, Self::Error> {
        Ok(Self {
            repository: page.repository.clone(),
            id: page.id.clone(),
            number: u64::try_from(page.number).map_err(SourceError::Number)?,
            title: page.title.clone(),
            body: page.body.clone(),
            state: page.state.clone(),
            is_draft: page.is_draft,
            author: page.author.clone(),
            head_author: page
                .head_commit
                .as_ref()
                .and_then(|head| head.nodes.as_ref())
                .and_then(|nodes| nodes.iter().flatten().next())
                .and_then(|node| node.commit.author.as_ref())
                .and_then(|author| author.user.clone()),
            assignees: page
                .assignees
                .nodes
                .clone()
                .unwrap_or_default()
                .into_iter()
                .flatten()
                .collect(),
            labels: page.labels.as_ref().map_or_else(Vec::new, |labels| {
                labels
                    .nodes
                    .clone()
                    .unwrap_or_default()
                    .into_iter()
                    .flatten()
                    .map(|label| label.name)
                    .collect()
            }),
            base_repository: page.base_repository.clone(),
            base_ref_name: page.base_ref_name.clone(),
            base_ref_oid: page.base_ref_oid.clone(),
            head_repository: page.head_repository.clone(),
            head_ref_name: page.head_ref_name.clone(),
            head_ref_oid: page.head_ref_oid.clone(),
            review_decision: page.review_decision.clone(),
            merge_state: page.merge_state_status.clone(),
            created_at: page.created_at.clone(),
            updated_at: page.updated_at.clone(),
            url: page.url.clone(),
        })
    }
}

impl GithubCheckPage {
    fn into_record(self) -> Option<(GithubCheck, Option<String>, Option<String>)> {
        match self {
            Self::CheckRun {
                id,
                name,
                conclusion,
                details_url,
                started_at,
                completed_at,
                url,
                check_suite,
                ..
            } => {
                let actor = check_suite
                    .app
                    .map(GithubEventActor::Automation)
                    .or_else(|| check_suite.creator.map(GithubEventActor::ExternalAccount))?;
                Some((
                    GithubCheck {
                        id,
                        name,
                        result: conclusion.map(|value| value.to_ascii_lowercase()),
                        details_url,
                        started_at: started_at.clone(),
                        completed_at: completed_at.clone(),
                        url: Some(url),
                        actor,
                    },
                    started_at,
                    completed_at,
                ))
            }
            Self::StatusContext {
                id,
                context,
                state,
                creator,
                target_url,
                created_at,
                updated_at,
            } => {
                let normalized_state = state.to_ascii_lowercase();
                let completed_at = (!matches!(normalized_state.as_str(), "expected" | "pending"))
                    .then_some(updated_at);
                let actor = creator.map(GithubEventActor::ExternalAccount)?;
                Some((
                    GithubCheck {
                        id,
                        name: context,
                        result: status_result(&normalized_state).map(str::to_owned),
                        details_url: target_url.clone(),
                        started_at: Some(created_at.clone()),
                        completed_at: completed_at.clone(),
                        url: target_url,
                        actor,
                    },
                    Some(created_at),
                    completed_at,
                ))
            }
        }
    }
}

const fn status_result(state: &str) -> Option<&'static str> {
    match state.as_bytes() {
        b"success" => Some("success"),
        b"error" | b"failure" => Some("failure"),
        _ => None,
    }
}

#[derive(Deserialize)]
struct RepositoryEventsResponse {
    selected: Option<Vec<Option<PullRequestSnapshot>>>,
    repository: Option<RepositoryDiscovery>,
    search: Option<SearchPage>,
    replay: Option<SearchPage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RepositoryDiscovery {
    pull_requests: DiscoveryPullRequests,
}

#[derive(Deserialize)]
struct DiscoveryPullRequests {
    nodes: Option<Vec<Option<PullRequestSnapshot>>>,
}

#[derive(Deserialize)]
struct SearchPage {
    #[serde(rename = "issueCount")]
    issue_count: u64,
    nodes: Option<Vec<Option<SearchNode>>>,
    #[serde(rename = "pageInfo")]
    page_info: ForwardPageInfo,
}

#[derive(Deserialize)]
#[serde(tag = "__typename")]
enum SearchNode {
    PullRequest(PullRequestSnapshot),
}

impl SearchPage {
    fn into_page(self) -> Result<GithubSearchPage, SourceError> {
        Ok(GithubSearchPage {
            snapshots: self
                .nodes
                .unwrap_or_default()
                .into_iter()
                .flatten()
                .map(|node| {
                    let SearchNode::PullRequest(snapshot) = node;
                    snapshot
                })
                .collect(),
            next_cursor: self.page_info.next_cursor()?,
            count: self.issue_count,
        })
    }
}

#[derive(Deserialize)]
struct PullRequestSnapshotResponse {
    nodes: Vec<Option<Value>>,
}

#[derive(Deserialize)]
#[serde(tag = "__typename")]
enum PullRequestSnapshotNode {
    PullRequest(GithubPullRequestPage),
}

#[derive(Deserialize)]
struct PullRequestEventsResponse {
    node: Option<PullRequestNode>,
}

#[derive(Deserialize)]
#[serde(tag = "__typename")]
enum PullRequestNode {
    PullRequest(GithubEventPage),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GithubEventPage {
    id: String,
    timeline_items: Option<Connection<TimelineItemPage>>,
    status_check_rollup: Option<StatusCheckRollupPage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GithubPullRequestPage {
    id: String,
    number: i64,
    title: String,
    body: String,
    state: String,
    is_draft: bool,
    author: Option<GithubActor>,
    head_commit: Option<Nodes<HeadCommitNode>>,
    assignees: Nodes<GithubActor>,
    labels: Option<Nodes<GithubLabel>>,
    repository: GithubRepositoryRef,
    base_repository: Option<GithubRepositoryRef>,
    base_ref_name: String,
    base_ref_oid: String,
    head_repository: Option<GithubRepositoryRef>,
    head_ref_name: String,
    head_ref_oid: String,
    review_decision: Option<String>,
    merge_state_status: String,
    created_at: String,
    updated_at: String,
    url: String,
    timeline_items: Option<Connection<TimelineItemPage>>,
    status_check_rollup: Option<StatusCheckRollupPage>,
    review_threads: Option<Connection<ReviewThreadPage>>,
}

#[derive(Clone, Deserialize)]
struct Nodes<T> {
    nodes: Option<Vec<Option<T>>>,
}

#[derive(Clone, Deserialize)]
struct GithubLabel {
    name: String,
}

#[derive(Deserialize)]
struct Connection<T> {
    nodes: Option<Vec<Option<T>>>,
    #[serde(rename = "pageInfo")]
    page_info: BackwardPageInfo,
}

#[derive(Deserialize)]
struct ForwardPageInfo {
    #[serde(rename = "hasNextPage")]
    has_next_page: bool,
    #[serde(rename = "endCursor")]
    end_cursor: Option<String>,
}

impl ForwardPageInfo {
    fn next_cursor(self) -> Result<Option<String>, SourceError> {
        if self.has_next_page {
            self.end_cursor.map(Some).ok_or(SourceError::MissingCursor)
        } else {
            Ok(None)
        }
    }
}

#[derive(Deserialize)]
struct BackwardPageInfo {
    #[serde(rename = "hasPreviousPage")]
    has_previous_page: bool,
    #[serde(rename = "startCursor")]
    start_cursor: Option<String>,
}

impl BackwardPageInfo {
    fn previous_cursor(self) -> Result<Option<String>, SourceError> {
        if self.has_previous_page {
            self.start_cursor
                .map(Some)
                .ok_or(SourceError::MissingCursor)
        } else {
            Ok(None)
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TimelineActorEventPage {
    id: String,
    actor: Option<GithubActor>,
    created_at: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HeadCommitNode {
    commit: HeadCommitPage,
}

#[derive(Deserialize)]
struct HeadCommitPage {
    author: Option<CommitAuthorPage>,
}

#[derive(Deserialize)]
struct CommitAuthorPage {
    user: Option<GithubActor>,
}

#[derive(Deserialize)]
#[serde(tag = "__typename")]
enum TimelineItemPage {
    IssueComment(GithubComment),
    PullRequestReview(GithubReview),
    AssignedEvent(TimelineActorEventPage),
    BaseRefChangedEvent(TimelineActorEventPage),
    ClosedEvent(TimelineActorEventPage),
    ConvertToDraftEvent(TimelineActorEventPage),
    LabeledEvent(TimelineActorEventPage),
    MergedEvent(TimelineActorEventPage),
    ReadyForReviewEvent(TimelineActorEventPage),
    RenamedTitleEvent(TimelineActorEventPage),
    ReopenedEvent(TimelineActorEventPage),
    ReviewDismissedEvent {
        id: String,
        actor: Option<GithubActor>,
        #[serde(rename = "createdAt")]
        created_at: String,
        review: Option<GithubReview>,
    },
    UnassignedEvent(TimelineActorEventPage),
    UnlabeledEvent(TimelineActorEventPage),
}

#[derive(Deserialize)]
struct StatusCheckRollupPage {
    contexts: Connection<GithubCheckPage>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GithubCheckSuitePage {
    app: Option<GithubAutomation>,
    creator: Option<GithubActor>,
}

#[derive(Clone, Deserialize)]
#[serde(tag = "__typename")]
enum GithubCheckPage {
    CheckRun {
        id: String,
        name: String,
        conclusion: Option<String>,
        #[serde(rename = "detailsUrl")]
        details_url: Option<String>,
        #[serde(rename = "startedAt")]
        started_at: Option<String>,
        #[serde(rename = "completedAt")]
        completed_at: Option<String>,
        url: String,
        #[serde(rename = "checkSuite")]
        check_suite: GithubCheckSuitePage,
    },
    StatusContext {
        id: String,
        context: String,
        state: String,
        creator: Option<GithubActor>,
        #[serde(rename = "targetUrl")]
        target_url: Option<String>,
        #[serde(rename = "createdAt")]
        created_at: String,
        #[serde(rename = "updatedAt")]
        updated_at: String,
    },
}

#[derive(Debug, Error)]
pub enum SourceError {
    #[error(
        "GitHub search has over 1,000 results in one timestamp window; refusing to skip results"
    )]
    SearchOverflow,
    #[error("GitHub omitted requested review threads or comments")]
    MissingThreads,
    #[error(transparent)]
    Github(#[from] GhError),
    #[error("GitHub returned an invalid timestamp")]
    ParseTime(#[source] time::error::Parse),
    #[error("GitHub returned a pull request number outside the supported range")]
    Number(#[source] TryFromIntError),
    #[error("GitHub omitted a pagination cursor")]
    MissingCursor,
    #[error("GitHub returned no pull request for an event page")]
    MissingPullRequest,
    #[error("GitHub returned the wrong pull request for an event page")]
    PullRequestMismatch,
    #[error("GitHub omitted the requested pull request timeline")]
    MissingTimeline,
    #[error("GitHub omitted the review referenced by a dismissal event")]
    MissingReview,
}
