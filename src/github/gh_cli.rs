use std::io;
use std::process::{ExitStatus, Output, Stdio};
use std::time::Instant;

use graphql_client::{GraphQLQuery, Response};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

const GENERIC_QUERY_ERROR: &str = "Something went wrong while executing your query";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedRepository {
    pub id: String,
    pub name_with_owner: String,
    pub viewer_login: Option<String>,
}

#[derive(Deserialize)]
struct RepositoryResolution {
    repository: Option<crate::github::graphql::resolve_repository::ResolveRepositoryRepository>,
    viewer: Option<crate::github::graphql::resolve_repository::ResolveRepositoryViewer>,
}

pub struct PullRequestHead {
    pub id: String,
    pub oid: String,
}

#[derive(Debug, Error)]
pub enum Error {
    #[error("failed to encode GraphQL request")]
    SerializeRequest(#[source] serde_json::Error),
    #[error("failed to start gh")]
    Start(#[source] io::Error),
    #[error("failed to open gh standard input")]
    OpenStdin,
    #[error("failed to write GraphQL request to gh")]
    WriteRequest(#[source] io::Error),
    #[error("failed to wait for gh")]
    Wait(#[source] io::Error),
    #[error("gh api graphql failed with {status}: {stderr}")]
    Command { status: ExitStatus, stderr: String },
    #[error("gh returned invalid GraphQL JSON")]
    DecodeResponse(#[source] serde_json::Error),
    #[error("GitHub GraphQL request failed: {0}")]
    GraphQl(String),
    #[error("GitHub GraphQL response contained no data")]
    MissingData,
    #[error("GitHub GraphQL response contained no repository")]
    MissingRepository,
    #[error(transparent)]
    Transient(Box<Error>),
}

#[derive(Clone, Copy, Debug, Default)]
pub struct GhCli;

impl GhCli {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    pub async fn current_repository(
        &self,
        pr: Option<u64>,
    ) -> Result<(ResolvedRepository, Option<PullRequestHead>), Error> {
        let query_text = crate::github::graphql::ResolveRepository::build_query(
            crate::github::graphql::resolve_repository::Variables {
                owner: String::new(),
                name: String::new(),
                number: 1,
                include_head: false,
            },
        )
        .query;
        let mut command = Command::new("gh");
        command
            .args([
                "api",
                "graphql",
                "-F",
                "owner={owner}",
                "-F",
                "name={repo}",
                "-f",
            ])
            .arg(format!("query={query_text}"));
        let number = pr.and_then(|number| match i32::try_from(number) {
            Ok(number) => Some(number),
            Err(error) => {
                crate::log::caught("resolvePullRequestNumber", &error);
                None
            }
        });
        command.args([
            "-F",
            &format!("includeHead={}", number.is_some()),
            "-F",
            &format!("number={}", number.unwrap_or(1)),
        ]);
        query(command, None, "ResolveRepository", |response| {
            let response: Response<RepositoryResolution> =
                serde_json::from_slice(response).map_err(Error::DecodeResponse)?;
            if let Some(errors) = response.errors.filter(|errors| !errors.is_empty()) {
                return Err(Error::GraphQl(
                    errors
                        .into_iter()
                        .map(|e| e.message)
                        .collect::<Vec<_>>()
                        .join("; "),
                ));
            }
            let data = response.data.ok_or(Error::MissingData)?;
            let repo = data.repository.ok_or(Error::MissingRepository)?;
            Ok((
                ResolvedRepository {
                    id: repo.id,
                    name_with_owner: repo.name_with_owner,
                    viewer_login: data.viewer.map(|viewer| viewer.login),
                },
                repo.pull_request.map(|pr| PullRequestHead {
                    id: pr.id,
                    oid: pr.head_ref_oid,
                }),
            ))
        })
        .await
    }

    pub(crate) async fn query_as<Q, T>(&self, variables: Q::Variables) -> Result<T, Error>
    where
        Q: GraphQLQuery,
        T: DeserializeOwned,
    {
        let body = Q::build_query(variables);
        let request = serde_json::to_vec(&body).map_err(Error::SerializeRequest)?;
        let mut command = Command::new("gh");
        command.args(["api", "graphql", "--input", "-"]);
        query(command, Some(&request), body.operation_name, |stdout| {
            let response = serde_json::from_slice::<Response<serde_json::Value>>(stdout)
                .map_err(Error::DecodeResponse)?;

            if let Some(errors) = response.errors.filter(|errors| !errors.is_empty()) {
                let message = errors
                    .into_iter()
                    .map(|error| error.message)
                    .collect::<Vec<_>>()
                    .join("; ");
                return Err(Error::GraphQl(message));
            }

            serde_json::from_value(response.data.ok_or(Error::MissingData)?)
                .map_err(Error::DecodeResponse)
        })
        .await
    }
}

async fn query<T>(
    command: Command,
    request: Option<&[u8]>,
    operation: &str,
    decode: impl FnOnce(&[u8]) -> Result<T, Error>,
) -> Result<T, Error> {
    let mut call = GhCall {
        operation,
        started: Instant::now(),
        finished: false,
    };
    crate::log::record(
        "gh.started",
        json!({
            "operation": operation, "durationMs": 0,
        }),
    );
    let mut response = Value::Null;
    let mut metadata = json!({});
    let mut exit_code = None;
    let result = execute(command, request).await.and_then(|output| {
        exit_code = output.status.code();
        let (body, headers) = split_response(&output.stdout);
        response = serde_json::from_slice(body).unwrap_or_default();
        metadata = headers;
        add_graphql_errors(&mut metadata, &response);
        if output.status.success() {
            decode(body)
        } else {
            Err(Error::Command {
                status: output.status,
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            })
        }
    });
    call.finished = true;
    let duration_ms = call.started.elapsed().as_millis();
    match &result {
        Ok(_) => {
            let pull_requests = pull_request_outcomes(&response["data"]);
            crate::log::record(
                "gh.completed",
                json!({
                    "operation": operation, "durationMs": duration_ms,
                    "pullRequestCount": pull_requests.len(), "pullRequests": pull_requests,
                    "response": metadata,
                }),
            );
        }
        Err(error) => {
            let summary = match error {
                Error::Command { status, .. } => format!("gh api graphql failed with {status}"),
                Error::GraphQl(_) => "GitHub GraphQL request failed".to_owned(),
                _ => error.to_string(),
            };
            log_failure(operation, duration_ms, &summary, exit_code, &metadata);
        }
    }
    result.map_err(|error| {
        if is_transient_response(&metadata, &response) {
            Error::Transient(Box::new(error))
        } else {
            error
        }
    })
}

fn is_transient_response(metadata: &Value, response: &Value) -> bool {
    if metadata["httpStatus"]
        .as_u64()
        .is_some_and(|status| (500..600).contains(&status))
    {
        return true;
    }
    let Some([error]) = response["errors"].as_array().map(Vec::as_slice) else {
        return false;
    };
    error["type"].is_null()
        && error["extensions"]["code"].is_null()
        && error["message"].as_str().is_some_and(|message| {
            let message = message.trim();
            message == GENERIC_QUERY_ERROR
                || message
                    .strip_prefix(GENERIC_QUERY_ERROR)
                    .is_some_and(|suffix| suffix == "." || suffix.starts_with(" on "))
        })
}

fn pull_request_outcomes(data: &Value) -> Vec<Value> {
    let mut pull_requests = Vec::new();
    for path in [
        "/repository/pullRequest",
        "/repository/pullRequests/nodes",
        "/selected",
        "/search/nodes",
        "/replay/nodes",
        "/nodes",
        "/node",
    ] {
        let Some(value) = data.pointer(path) else {
            continue;
        };
        let nodes = value
            .as_array()
            .map_or(std::slice::from_ref(value), Vec::as_slice);
        for node in nodes {
            if !node["number"].is_number() || !node["headRefOid"].is_string() {
                continue;
            }
            let contexts = &node["statusCheckRollup"]["contexts"];
            let checks: Vec<_> = contexts["nodes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|check| match check["__typename"].as_str() {
                    Some("CheckRun") => Some(json!({
                        "name": check["name"], "status": check["status"],
                        "conclusion": check["conclusion"],
                    })),
                    Some("StatusContext") => Some(json!({
                        "name": check["context"], "status": check["state"], "conclusion": null,
                    })),
                    _ => None,
                })
                .collect();
            pull_requests.push(json!({
                "number": node["number"], "headOid": node["headRefOid"],
                "checkCount": contexts["totalCount"].as_u64(),
                "returnedCheckCount": checks.len(), "checks": checks,
            }));
        }
    }
    pull_requests
}

fn split_response(stdout: &[u8]) -> (&[u8], Value) {
    let mut response = json!({});
    if !stdout.starts_with(b"HTTP/") {
        return (stdout, response);
    }
    let Some((end, delimiter_len)) = stdout
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|end| (end, 4))
        .or_else(|| {
            stdout
                .windows(2)
                .position(|window| window == b"\n\n")
                .map(|end| (end, 2))
        })
    else {
        return (stdout, response);
    };
    let Ok(headers) = std::str::from_utf8(&stdout[..end]) else {
        return (&stdout[end + delimiter_len..], response);
    };
    let mut lines = headers.lines();
    if let Some(status) = lines
        .next()
        .and_then(|line| line.split_ascii_whitespace().nth(1))
        .and_then(|status| status.parse::<u16>().ok())
    {
        response["httpStatus"] = status.into();
    }
    for (name, value) in lines.filter_map(|line| line.split_once(':')) {
        let value = value.trim();
        let field = match name.to_ascii_lowercase().as_str() {
            "x-github-request-id" => {
                if is_request_id(value) {
                    response["githubRequestId"] = value.into();
                }
                continue;
            }
            "x-ratelimit-resource" => {
                if value == "graphql" || value == "core" {
                    response["rateLimitResource"] = value.into();
                }
                continue;
            }
            "x-ratelimit-limit" => "rateLimitLimit",
            "x-ratelimit-remaining" => "rateLimitRemaining",
            "x-ratelimit-used" => "rateLimitUsed",
            "x-ratelimit-reset" => "rateLimitReset",
            "retry-after" => "retryAfter",
            _ => continue,
        };
        if let Ok(number) = value.parse::<u64>() {
            response[field] = number.into();
        } else if field == "retryAfter"
            && value.len() <= 32
            && value.ends_with(" GMT")
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b", :".contains(&byte))
        {
            response[field] = value.into();
        }
    }
    (&stdout[end + delimiter_len..], response)
}

fn is_request_id(value: &str) -> bool {
    value.len() <= 64
        && value.contains(':')
        && value
            .split(':')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn add_graphql_errors(metadata: &mut Value, response: &Value) {
    let Some(errors) = response["errors"].as_array() else {
        return;
    };
    metadata["graphQlErrors"] = Value::Array(errors.iter().map(|error| {
        let kind = error["type"].as_str()
            .or_else(|| error["extensions"]["code"].as_str())
            .filter(|kind| !kind.is_empty() && kind.len() <= 64
                && kind.bytes().all(|byte| byte.is_ascii_uppercase() || byte == b'_'));
        json!({"type": kind, "message": error["message"].as_str().map(safe_graphql_message)})
    }).collect());
}

fn safe_graphql_message(message: &str) -> &str {
    // GitHub can interpolate user data into errors. Only log recognized
    // diagnostics, plus the timestamp and request ID in the generic error.
    let message = message.trim();
    if let Some((timestamp, request_id)) = message
        .strip_prefix(GENERIC_QUERY_ERROR)
        .and_then(|rest| rest.strip_prefix(" on "))
        .and_then(|rest| rest.split_once(". Please include `"))
        && time::OffsetDateTime::parse(timestamp, &time::format_description::well_known::Rfc3339)
            .is_ok()
        && request_id
            .strip_suffix("` when reporting this issue.")
            .is_some_and(is_request_id)
    {
        return message;
    }
    for prefix in [
        GENERIC_QUERY_ERROR,
        "API rate limit exceeded",
        "You have exceeded a secondary rate limit",
        "We couldn't respond to your request in time",
    ] {
        if message.starts_with(prefix) {
            return prefix;
        }
    }
    "[GraphQL error text omitted]"
}

fn log_failure(
    operation: &str,
    duration_ms: u128,
    error: &str,
    exit_code: Option<i32>,
    response: &Value,
) {
    let errors = response["graphQlErrors"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let error_types: Vec<_> = errors
        .iter()
        .filter_map(|error| error["type"].as_str())
        .collect();
    crate::log::record(
        "gh.failed",
        json!({
            "operation": operation, "durationMs": duration_ms, "error": error,
            "exitCode": exit_code, "response": response,
            "graphQlErrorCount": errors.len(), "graphQlErrorTypes": error_types,
        }),
    );
}

struct GhCall<'a> {
    operation: &'a str,
    started: Instant,
    finished: bool,
}

impl Drop for GhCall<'_> {
    fn drop(&mut self) {
        if !self.finished {
            log_failure(
                self.operation,
                self.started.elapsed().as_millis(),
                "GitHub call cancelled",
                None,
                &Value::Null,
            );
        }
    }
}

async fn execute(mut command: Command, request: Option<&[u8]>) -> Result<Output, Error> {
    command
        .arg("--include")
        .stdin(if request.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let Some(request) = request else {
        return command.output().await.map_err(Error::Start);
    };
    let mut child = command.spawn().map_err(Error::Start)?;
    let Some(mut stdin) = child.stdin.take() else {
        return Err(Error::OpenStdin);
    };
    stdin
        .write_all(request)
        .await
        .map_err(Error::WriteRequest)?;
    stdin.shutdown().await.map_err(Error::WriteRequest)?;
    drop(stdin);
    child.wait_with_output().await.map_err(Error::Wait)
}
