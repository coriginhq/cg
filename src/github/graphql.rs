use graphql_client::GraphQLQuery;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/github/graphql/github.graphql",
    query_path = "src/github/graphql/repository_events.graphql",
    response_derives = "Clone, Debug, Serialize"
)]
pub(crate) struct RepositoryEvents;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/github/graphql/github.graphql",
    query_path = "src/github/graphql/pull_request_events.graphql",
    response_derives = "Clone, Debug, Serialize"
)]
pub(crate) struct PullRequestEvents;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/github/graphql/github.graphql",
    query_path = "src/github/graphql/resolve_repository.graphql",
    response_derives = "Clone, Debug, Eq, PartialEq"
)]
pub(crate) struct ResolveRepository;

pub(crate) type PullRequestEventsVariables = pull_request_events::Variables;
pub(crate) type RepositoryEventsVariables = repository_events::Variables;

type DateTime = String;
type GitObjectID = String;
use std::string::String as URI;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/github/graphql/github.graphql",
    query_path = "src/github/graphql/pull_request_events.graphql"
)]
pub(crate) struct ReviewThreads;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/github/graphql/github.graphql",
    query_path = "src/github/graphql/pull_request_events.graphql"
)]
pub(crate) struct ReviewComments;

#[derive(GraphQLQuery)]
#[graphql(
    schema_path = "src/github/graphql/github.graphql",
    query_path = "src/github/graphql/pull_request_events.graphql",
    response_derives = "Clone, Debug, Serialize"
)]
pub(crate) struct PullRequestSnapshot;
