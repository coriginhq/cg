use std::collections::HashSet;

use crate::model::EventInput;
use serde_json::{Map, Value, json};
use thiserror::Error;
use time::OffsetDateTime;

use crate::github::source::{
    ChangeProposalAction, CheckAction, CommentAction, GithubActor, GithubCheck, GithubEventActor,
    GithubPullRequest, GithubPullRequestEvents, GithubRepositoryRef, GithubReview,
    GithubSourceEvent, ReviewAction,
};
use crate::github::{PreparedEvent, ResourceIds, ResourceKey};

const REPOSITORY: &str = "repository";
const PULL_REQUEST: &str = "pull_request";
const COMMENT: &str = "pull_request_comment";
const REVIEW: &str = "review";
const THREAD: &str = "review_thread";
const CHECK: &str = "check";

pub(crate) fn resource_keys(pull_requests: &[GithubPullRequestEvents]) -> Vec<ResourceKey> {
    let mut resources = HashSet::new();
    for activity in pull_requests {
        let pull_request = &activity.pull_request;
        resources.insert(resource_key(
            &pull_request.repository.id,
            REPOSITORY,
            &pull_request.repository.id,
        ));
        resources.insert(resource_key(
            &pull_request.repository.id,
            PULL_REQUEST,
            &pull_request.id,
        ));
        for repository in [
            pull_request.base_repository.as_ref(),
            pull_request.head_repository.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            resources.insert(resource_key(&repository.id, REPOSITORY, &repository.id));
        }
        for event in &activity.events {
            match *event {
                GithubSourceEvent::Comment { ref comment, .. } => {
                    if let Some(thread_id) = &comment.thread_id {
                        resources.insert(resource_key(
                            &pull_request.repository.id,
                            THREAD,
                            thread_id,
                        ));
                    }
                    resources.insert(resource_key(
                        &pull_request.repository.id,
                        COMMENT,
                        &comment.id,
                    ));
                }
                GithubSourceEvent::Review { ref review, .. } => {
                    resources.insert(resource_key(
                        &pull_request.repository.id,
                        REVIEW,
                        &review.id,
                    ));
                }
                GithubSourceEvent::Check { ref check, .. } => {
                    resources.insert(resource_key(&pull_request.repository.id, CHECK, &check.id));
                }
                GithubSourceEvent::ChangeProposal { .. }
                | GithubSourceEvent::HeadChanged { .. } => {}
            }
        }
    }
    resources.into_iter().collect()
}

pub(crate) fn translate(
    pull_requests: &[GithubPullRequestEvents],
    resource_ids: &ResourceIds,
) -> Result<Vec<PreparedEvent>, TranslationError> {
    let mut events = Vec::new();
    for activity in pull_requests {
        for event in &activity.events {
            events.push(translate_event(
                &activity.pull_request,
                event,
                resource_ids,
            )?);
        }
    }
    // Stable sort preserves GitHub's connection order for equal timestamps.
    events.sort_by_key(|event| event.occurred_at);
    Ok(events)
}

fn translate_event(
    pull_request: &GithubPullRequest,
    event: &GithubSourceEvent,
    resource_ids: &ResourceIds,
) -> Result<PreparedEvent, TranslationError> {
    match *event {
        GithubSourceEvent::HeadChanged {
            ref previous_head_oid,
            ref actor,
            occurred_at,
        } => {
            let event_id = format!("{}:head:{}", pull_request.id, pull_request.head_ref_oid);
            let mut prepared = change_proposal_event(
                pull_request,
                ChangeProposalAction::Updated,
                &event_id,
                actor,
                occurred_at,
                resource_ids,
            )?;
            object_mut(&mut prepared.input.event.payload)?
                .insert("previous_head_oid".to_owned(), json!(previous_head_oid));
            object_mut(&mut prepared.input.origin)?
                .insert("version".to_owned(), json!(pull_request.head_ref_oid));
            Ok(prepared)
        }

        GithubSourceEvent::ChangeProposal {
            action,
            ref event_id,
            ref actor,
            occurred_at,
        } => change_proposal_event(
            pull_request,
            action,
            event_id,
            actor,
            occurred_at,
            resource_ids,
        ),
        GithubSourceEvent::Comment {
            action,
            ref event_id,
            ref actor,
            occurred_at,
            ref comment,
        } => comment_event(
            pull_request,
            action,
            event_id,
            actor,
            occurred_at,
            comment,
            resource_ids,
        ),
        GithubSourceEvent::Review {
            action,
            ref event_id,
            ref actor,
            occurred_at,
            ref review,
        } => review_event(
            pull_request,
            action,
            event_id,
            actor,
            occurred_at,
            review,
            resource_ids,
        ),
        GithubSourceEvent::Check {
            action,
            ref event_id,
            occurred_at,
            ref check,
        } => check_event(
            pull_request,
            action,
            event_id,
            occurred_at,
            check,
            resource_ids,
        ),
    }
}

fn change_proposal_event(
    pull_request: &GithubPullRequest,
    action: ChangeProposalAction,
    event_id: &str,
    actor: &GithubActor,
    occurred_at: OffsetDateTime,
    resource_ids: &ResourceIds,
) -> Result<PreparedEvent, TranslationError> {
    let kind = match action {
        ChangeProposalAction::Created => "repository.change_proposal.created",
        ChangeProposalAction::Updated => "repository.change_proposal.updated",
        ChangeProposalAction::Closed => "repository.change_proposal.closed",
        ChangeProposalAction::Reopened => "repository.change_proposal.reopened",
        ChangeProposalAction::Merged => "repository.change_proposal.merged",
    };
    let payload = change_proposal_payload(pull_request, resource_ids)?;
    prepared_event(
        kind,
        &external_actor_value(actor),
        pull_request,
        &EventOrigin {
            object_id: &pull_request.id,
            event_id,
            url: Some(&pull_request.url),
            occurred_at,
        },
        &payload,
    )
}

fn comment_event(
    pull_request: &GithubPullRequest,
    action: CommentAction,
    event_id: &str,
    actor: &GithubActor,
    occurred_at: OffsetDateTime,
    comment: &crate::github::source::GithubComment,
    resource_ids: &ResourceIds,
) -> Result<PreparedEvent, TranslationError> {
    let kind = match action {
        CommentAction::Created => "repository.comment.created",
        CommentAction::Edited => "repository.comment.edited",
    };
    let mut payload = json!({
        "comment_id": resource_id(resource_ids, &pull_request.repository.id, COMMENT, &comment.id)?,
        "provider_references": [provider_reference(&pull_request.repository.id, &comment.id, Some(&comment.url))],
        "target": {
            "kind": "change_proposal",
            "change_proposal": change_proposal_reference(pull_request, resource_ids)?,
        },
        "body": comment.body,
        "created_at": comment.created_at,
        "updated_at": comment.updated_at,
    });
    if let Some(thread_id) = &comment.thread_id {
        object_mut(&mut payload)?.insert("target".to_owned(), json!({
            "kind": "review_thread",
            "review_thread": {
                "id": resource_id(resource_ids, &pull_request.repository.id, THREAD, thread_id)?,
                "change_proposal": change_proposal_reference(pull_request, resource_ids)?,
            },
        }));
        let mut location =
            json!({"path": comment.path.as_ref().ok_or(TranslationError::InvalidPayload)?});
        if let Some(line) = comment.line {
            object_mut(&mut location)?.insert("line".to_owned(), json!(line));
        }
        object_mut(&mut payload)?.insert("location".to_owned(), location);
    }
    prepared_event(
        kind,
        &external_actor_value(actor),
        pull_request,
        &EventOrigin {
            object_id: &comment.id,
            event_id,
            url: Some(&comment.url),
            occurred_at,
        },
        &payload,
    )
}

fn review_event(
    pull_request: &GithubPullRequest,
    action: ReviewAction,
    event_id: &str,
    actor: &GithubActor,
    occurred_at: OffsetDateTime,
    review: &GithubReview,
    resource_ids: &ResourceIds,
) -> Result<PreparedEvent, TranslationError> {
    let kind = match action {
        ReviewAction::Submitted => "repository.review.submitted",
        ReviewAction::Edited => "repository.review.edited",
        ReviewAction::Dismissed => "repository.review.dismissed",
    };
    let mut payload = json!({
        "review_id": resource_id(resource_ids, &pull_request.repository.id, REVIEW, &review.id)?,
        "provider_references": [provider_reference(&pull_request.repository.id, &review.id, Some(&review.url))],
        "change_proposal": change_proposal_reference(pull_request, resource_ids)?,
        "decision": review.state.to_ascii_lowercase(),
        "body": review.body,
    });
    insert_string(
        &mut payload,
        "revision",
        review.commit.as_ref().map(|commit| commit.oid.clone()),
    )?;
    insert_string(&mut payload, "submitted_at", review.submitted_at.clone())?;
    prepared_event(
        kind,
        &external_actor_value(actor),
        pull_request,
        &EventOrigin {
            object_id: &review.id,
            event_id,
            url: Some(&review.url),
            occurred_at,
        },
        &payload,
    )
}

fn check_event(
    pull_request: &GithubPullRequest,
    action: CheckAction,
    event_id: &str,
    occurred_at: OffsetDateTime,
    check: &GithubCheck,
    resource_ids: &ResourceIds,
) -> Result<PreparedEvent, TranslationError> {
    let kind = match action {
        CheckAction::Started => "repository.check.started",
        CheckAction::Completed => "repository.check.completed",
    };
    let mut payload = json!({
        "check_id": resource_id(resource_ids, &pull_request.repository.id, CHECK, &check.id)?,
        "provider_references": [provider_reference(&pull_request.repository.id, &check.id, check.url.as_deref())],
        "change_proposal": change_proposal_reference(pull_request, resource_ids)?,
        "revision": pull_request.head_ref_oid,
        "name": check.name,
    });
    insert_string(&mut payload, "result", check.result.clone())?;
    insert_string(&mut payload, "details_url", check.details_url.clone())?;
    insert_string(&mut payload, "started_at", check.started_at.clone())?;
    insert_string(&mut payload, "completed_at", check.completed_at.clone())?;
    prepared_event(
        kind,
        &event_actor_value(&check.actor),
        pull_request,
        &EventOrigin {
            object_id: &check.id,
            event_id,
            url: check.url.as_deref(),
            occurred_at,
        },
        &payload,
    )
}

fn change_proposal_payload(
    pull_request: &GithubPullRequest,
    resource_ids: &ResourceIds,
) -> Result<Value, TranslationError> {
    let mut payload = json!({
        "change_proposal": change_proposal_reference(pull_request, resource_ids)?,
        "provider_references": [provider_reference(&pull_request.repository.id, &pull_request.id, Some(&pull_request.url))],
        "body": pull_request.body,
        "state": pull_request.state.to_ascii_lowercase(),
        "draft": pull_request.is_draft,
        "assignees": pull_request.assignees.iter().map(external_actor_value).collect::<Vec<_>>(),
        "labels": pull_request.labels,
        "base": reference_value(pull_request.base_repository.as_ref(), &pull_request.base_ref_name, &pull_request.base_ref_oid, resource_ids)?,
        "head": reference_value(pull_request.head_repository.as_ref(), &pull_request.head_ref_name, &pull_request.head_ref_oid, resource_ids)?,
        "mergeability": mergeability(&pull_request.merge_state),
        "created_at": pull_request.created_at,
        "updated_at": pull_request.updated_at,
    });
    if let Some(author) = pull_request.author.as_ref() {
        object_mut(&mut payload)?.insert("author".to_owned(), external_actor_value(author));
    }
    insert_string(
        &mut payload,
        "review_decision",
        pull_request
            .review_decision
            .as_ref()
            .map(|decision| decision.to_ascii_lowercase()),
    )?;
    Ok(payload)
}

struct EventOrigin<'a> {
    object_id: &'a str,
    event_id: &'a str,
    url: Option<&'a str>,
    occurred_at: OffsetDateTime,
}

fn prepared_event(
    kind: &str,
    actor: &Value,
    pull_request: &GithubPullRequest,
    source: &EventOrigin<'_>,
    payload: &Value,
) -> Result<PreparedEvent, TranslationError> {
    let version = source.occurred_at.unix_timestamp_nanos().to_string();
    let mut origin = json!({
        "kind": "github",
        "repository_id": pull_request.repository.id,
        "object_id": source.object_id,
        "event_id": source.event_id,
        "version": version,
    });
    if let Some(source_url) = source.url {
        object_mut(&mut origin)?.insert("url".to_owned(), Value::String(source_url.to_owned()));
    }
    let input = serde_json::from_value::<EventInput>(json!({
        "actor": actor,
        "origin": origin,
        "occurred_at": u64::try_from(
            source.occurred_at.unix_timestamp_nanos().div_euclid(1_000_000)
        ).map_err(|_error| TranslationError::InvalidOccurrence)?,
        "event": {
            "kind": kind,
            "payload": payload,
        },
    }))
    .map_err(TranslationError::Json)?;
    Ok(PreparedEvent {
        event_kind: kind.to_owned(),
        provider_event_id: source.event_id.to_owned(),
        source_version: version,
        occurred_at: source.occurred_at,
        input,
    })
}

fn resource_key(repository_id: &str, resource_kind: &str, provider_object_id: &str) -> ResourceKey {
    ResourceKey {
        repository_id: repository_id.to_owned(),
        resource_kind: resource_kind.to_owned(),
        provider_object_id: provider_object_id.to_owned(),
    }
}

fn provider_reference(repository_id: &str, object_id: &str, url: Option<&str>) -> Value {
    let mut reference = json!({
        "kind": "github",
        "repository_id": repository_id,
        "object_id": object_id,
    });
    if let (Some(source_url), Some(reference_object)) = (url, reference.as_object_mut()) {
        reference_object.insert("url".to_owned(), Value::String(source_url.to_owned()));
    }
    reference
}

fn change_proposal_reference(
    pull_request: &GithubPullRequest,
    resource_ids: &ResourceIds,
) -> Result<Value, TranslationError> {
    Ok(json!({
        "id": resource_id(resource_ids, &pull_request.repository.id, PULL_REQUEST, &pull_request.id)?,
        "repository": repository_reference(
            resource_ids,
            &pull_request.repository.id,
            Some(&pull_request.repository.name_with_owner),
        )?,
        "number": pull_request.number,
        "title": pull_request.title,
        "url": pull_request.url,
    }))
}

fn repository_reference(
    resource_ids: &ResourceIds,
    repository_id: &str,
    name: Option<&str>,
) -> Result<Value, TranslationError> {
    let mut reference = json!({
        "id": resource_id(resource_ids, repository_id, REPOSITORY, repository_id)?,
    });
    if let Some(repository_name) = name {
        object_mut(&mut reference)?
            .insert("name".to_owned(), Value::String(repository_name.to_owned()));
    }
    Ok(reference)
}

fn reference_value(
    repository: Option<&GithubRepositoryRef>,
    name: &str,
    oid: &str,
    resource_ids: &ResourceIds,
) -> Result<Value, TranslationError> {
    let mut reference = json!({ "name": name, "oid": oid });
    if let Some(repository_ref) = repository {
        object_mut(&mut reference)?.insert(
            "repository_id".to_owned(),
            Value::String(
                resource_id(
                    resource_ids,
                    &repository_ref.id,
                    REPOSITORY,
                    &repository_ref.id,
                )?
                .to_string(),
            ),
        );
    }
    Ok(reference)
}

fn resource_id(
    resource_ids: &ResourceIds,
    repository_id: &str,
    resource_kind: &str,
    provider_object_id: &str,
) -> Result<uuid::Uuid, TranslationError> {
    resource_ids
        .get(&resource_key(
            repository_id,
            resource_kind,
            provider_object_id,
        ))
        .copied()
        .ok_or_else(|| TranslationError::MissingResourceIdentity {
            resource_kind: resource_kind.to_owned(),
            provider_object_id: provider_object_id.to_owned(),
        })
}

fn event_actor_value(actor: &GithubEventActor) -> Value {
    match *actor {
        GithubEventActor::ExternalAccount(ref external_actor) => {
            external_actor_value(external_actor)
        }
        GithubEventActor::Automation(ref automation) => json!({
            "kind": "automation",
            "provider": "github",
            "id": automation.id,
            "name": automation.name,
            "url": automation.url,
        }),
    }
}

fn external_actor_value(actor: &GithubActor) -> Value {
    json!({
        "kind": "external_account",
        "provider": "github",
        "id": actor.id,
        "login": actor.login,
        "url": actor.url,
    })
}

fn mergeability(value: &str) -> &'static str {
    match value.to_ascii_lowercase().as_str() {
        "clean" | "has_hooks" => "mergeable",
        "dirty" => "conflicting",
        "behind" | "blocked" | "draft" | "unstable" => "blocked",
        _ => "unknown",
    }
}

fn insert_string(
    payload: &mut Value,
    field: &str,
    value: Option<String>,
) -> Result<(), TranslationError> {
    if let Some(string_value) = value {
        object_mut(payload)?.insert(field.to_owned(), Value::String(string_value));
    }
    Ok(())
}

fn object_mut(value: &mut Value) -> Result<&mut Map<String, Value>, TranslationError> {
    value
        .as_object_mut()
        .ok_or(TranslationError::InvalidPayload)
}

#[derive(Debug, Error)]
pub enum TranslationError {
    #[error("GitHub activity occurrence time is outside the event range")]
    InvalidOccurrence,
    #[error(
        "GitHub translation has no canonical identity for {resource_kind} {provider_object_id}"
    )]
    MissingResourceIdentity {
        resource_kind: String,
        provider_object_id: String,
    },
    #[error("GitHub translation produced invalid JSON")]
    InvalidPayload,
    #[error("GitHub translation failed JSON validation")]
    Json(#[source] serde_json::Error),
}
