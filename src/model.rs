//! Event envelope for GitHub activity and local messages.
//! Payloads retain the original provider references and resource identities.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EventInput {
    pub actor: Value,
    pub origin: Value,
    pub occurred_at: u64,
    pub event: DomainEvent,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DomainEvent {
    pub kind: String,
    pub payload: Value,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Event {
    pub id: Uuid,
    #[serde(flatten)]
    pub input: EventInput,
}

pub const KINDS: &[&str] = &[
    "message.created",
    "repository.change_proposal.created",
    "repository.change_proposal.updated",
    "repository.change_proposal.closed",
    "repository.change_proposal.reopened",
    "repository.change_proposal.merged",
    "repository.comment.created",
    "repository.comment.edited",
    "repository.review.submitted",
    "repository.review.edited",
    "repository.review.dismissed",
    "repository.check.started",
    "repository.check.completed",
];
