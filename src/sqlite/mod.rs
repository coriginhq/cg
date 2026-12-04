//! SQLite event log, identities, and repository checkpoints.
mod entities;

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write;
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::github::{
    GithubActivity, PullRequestHead, PullRequestState, PullRequestStates, ReplayPosition,
    ResourceIds, ResourceKey, SyncWindow,
};
use crate::model::{Event, EventInput};
use entities::{
    github_event_identity, github_pull_request_state, github_resource_identity,
    github_sync_checkpoint, repository_event,
};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectOptions, ConnectionTrait, Database,
    DatabaseConnection, DatabaseTransaction, DbErr, EntityTrait, QueryFilter, QueryOrder,
    QuerySelect, Schema, SqliteTransactionMode, TransactionOptions, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum Error {
    #[error("failed to access the cg database: {0}")]
    Database(#[from] DbErr),
    #[error("failed to access the cg store: {0}")]
    Io(#[from] std::io::Error),
    #[error("failed to process cg store JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("the cg database contains an invalid UUID: {0}")]
    InvalidUuid(#[from] uuid::Error),
    #[error("event {0} does not exist in this repository's store")]
    MissingEvent(Uuid),
    #[error("the cg event log exceeded its supported range")]
    Overflow,
    #[error(transparent)]
    Translation(#[from] crate::github::CapabilityError),
    #[error("a GitHub event has no pull request reference")]
    MissingPullRequest,
    #[error("pull request numbers must be positive")]
    InvalidPullRequest,
}

pub struct Store {
    connection: DatabaseConnection,
    directory: PathBuf,
}

pub enum ImportState {
    Busy,
    Idle,
    Active(Import),
}

pub struct Import {
    connection: DatabaseConnection,
    _lock: File,
    repository_id: String,
    pub fresh: bool,
    pub window: SyncWindow,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ListenerInfo {
    pub handle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub pull_request_id: Option<String>,
    pub pull_request_number: Option<u64>,
    pub started_at: u64,
}

pub struct ListenerRegistration {
    id: Uuid,
    path: PathBuf,
    _lock: File,
}

impl ListenerRegistration {
    pub fn id(&self) -> Uuid {
        self.id
    }
}

impl Drop for ListenerRegistration {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn listener_scan_lock(directory: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join(".scan.lock"))
}

impl Store {
    pub fn replace_listener(
        &self,
        repository_id: &str,
        registration: &mut ListenerRegistration,
        info: &ListenerInfo,
        before_replace: impl FnOnce() -> std::io::Result<()>,
    ) -> Result<(), Error> {
        let directory = self
            .directory
            .join(repository_file_name("listeners-", repository_id));
        let lock = listener_scan_lock(&directory)?;
        lock.lock()?;
        let replacement = Self::publish_listener(&directory, info)?;
        before_replace()?;
        *registration = replacement;
        Ok(())
    }

    pub fn register_listener(
        &self,
        repository_id: &str,
        info: impl FnOnce(&BTreeSet<String>) -> ListenerInfo,
    ) -> Result<ListenerRegistration, Error> {
        let directory = self
            .directory
            .join(repository_file_name("listeners-", repository_id));
        std::fs::create_dir_all(&directory)?;
        // Choose and publish the handle under the same lock as other registrations.
        let lock = listener_scan_lock(&directory)?;
        lock.lock()?;
        let handles = Self::scan_listeners(&directory)?
            .into_iter()
            .filter_map(|(_, info)| info.handle)
            .collect();
        Self::publish_listener(&directory, &info(&handles))
    }

    fn publish_listener(
        directory: &Path,
        info: &ListenerInfo,
    ) -> Result<ListenerRegistration, Error> {
        // Publish the registration only once it is locked and fully written.
        let contents = serde_json::to_vec(info)?;
        let id = Uuid::now_v7();
        let name = id.to_string();
        let pending = directory.join(format!(".{name}"));
        let mut lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&pending)?;
        let path = directory.join(name);
        let result = (|| -> std::io::Result<()> {
            lock.lock()?;
            std::io::Write::write_all(&mut lock, &contents)?;
            std::fs::rename(&pending, &path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&pending);
        }
        result?;
        Ok(ListenerRegistration {
            id,
            path,
            _lock: lock,
        })
    }

    pub fn active_pull_requests(&self, repository_id: &str) -> Result<Vec<String>, Error> {
        let mut ids: Vec<_> = self
            .active_listeners(repository_id)?
            .into_iter()
            .filter_map(|(_, info)| info.pull_request_id)
            .collect();
        ids.sort_unstable();
        ids.dedup();
        Ok(ids)
    }

    pub fn active_listeners(
        &self,
        repository_id: &str,
    ) -> Result<Vec<(Uuid, ListenerInfo)>, Error> {
        let directory = self
            .directory
            .join(repository_file_name("listeners-", repository_id));
        // A scan must see either the old registration or its replacement.
        let lock = match listener_scan_lock(&directory) {
            Ok(lock) => lock,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        lock.lock_shared()?;
        Self::scan_listeners(&directory)
    }

    fn scan_listeners(directory: &Path) -> Result<Vec<(Uuid, ListenerInfo)>, Error> {
        let entries = std::fs::read_dir(directory)?;
        let mut listeners = Vec::new();
        for entry in entries {
            let entry = entry?;
            let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|name| Uuid::parse_str(name).ok())
            else {
                continue;
            };
            let mut file = match OpenOptions::new().read(true).write(true).open(entry.path()) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            match file.try_lock() {
                Ok(()) => {
                    let _ = std::fs::remove_file(entry.path());
                }
                Err(TryLockError::WouldBlock) => {
                    let mut contents = String::new();
                    std::io::Read::read_to_string(&mut file, &mut contents)?;
                    let info = if contents.trim_start().starts_with('{') {
                        serde_json::from_str(&contents)?
                    } else {
                        // Older listeners stored only the GitHub pull request ID.
                        ListenerInfo {
                            handle: None,
                            kind: None,
                            pull_request_id: Some(contents),
                            pull_request_number: None,
                            started_at: 0,
                        }
                    };
                    listeners.push((id, info));
                }
                Err(TryLockError::Error(error)) => return Err(error.into()),
            }
        }
        Ok(listeners)
    }

    pub async fn open(path: &Path) -> Result<Self, Error> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let database_path = path.to_owned();
        let mut options = ConnectOptions::new("sqlite://store.sqlite3?mode=rwc");
        options
            .max_connections(1)
            .sqlx_logging(false)
            .map_sqlx_sqlite_opts(move |sqlite| {
                sqlite
                    .filename(&database_path)
                    .create_if_missing(true)
                    .journal_mode(sea_orm::sqlx::sqlite::SqliteJournalMode::Wal)
                    .busy_timeout(Duration::from_millis(50))
            });
        let connection = Database::connect(options).await?;
        // Schema creation uses the same SQLite serialization as checkpoint creation.
        let transaction = immediate(&connection).await?;
        create_table(&transaction, repository_event::Entity).await?;
        create_table(&transaction, github_event_identity::Entity).await?;
        create_table(&transaction, github_resource_identity::Entity).await?;
        create_table(&transaction, github_sync_checkpoint::Entity).await?;
        create_table(&transaction, github_pull_request_state::Entity).await?;
        // Early development runs used the same checkpoint table before replay
        // positions existed. Preserve their first-listen boundary and event IDs.
        let columns = transaction
            .query_all_raw(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "PRAGMA table_info(github_sync_checkpoints)",
            ))
            .await?;
        let names: Vec<String> = columns
            .iter()
            .map(|row| row.try_get("", "name"))
            .collect::<Result<_, _>>()?;
        for (name, sql) in [
            (
                "replay_through_millis",
                "ALTER TABLE github_sync_checkpoints ADD COLUMN replay_through_millis INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "replay_start_millis",
                "ALTER TABLE github_sync_checkpoints ADD COLUMN replay_start_millis INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "replay_end_millis",
                "ALTER TABLE github_sync_checkpoints ADD COLUMN replay_end_millis INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "replay_cursor",
                "ALTER TABLE github_sync_checkpoints ADD COLUMN replay_cursor TEXT",
            ),
        ] {
            if !names.iter().any(|column| column == name) {
                transaction.execute_unprepared(sql).await?;
            }
        }
        transaction.execute_unprepared("UPDATE github_sync_checkpoints SET replay_start_millis = first_seen_millis, replay_end_millis = through_millis WHERE replay_start_millis = 0").await?;
        transaction.execute_unprepared("UPDATE github_sync_checkpoints SET replay_through_millis = through_millis WHERE replay_through_millis = 0").await?;
        transaction.execute_unprepared("CREATE UNIQUE INDEX IF NOT EXISTS repository_events_order ON repository_events (repository_id, ordinal)").await?;
        transaction.commit().await?;
        Ok(Self {
            connection,
            directory: path.parent().unwrap_or_else(|| Path::new(".")).to_owned(),
        })
    }

    /// Reserve an import durably before starting gh. A killed or failed fetch still
    /// consumes its interval; its checkpoint remains unchanged for the next import.
    pub async fn begin_import(
        &self,
        repository_id: &str,
        now: u64,
        first_seen: u64,
        interval: u64,
    ) -> Result<ImportState, Error> {
        let lock_name = repository_file_name("import-", repository_id);
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.directory.join(lock_name))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(ImportState::Busy),
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }
        let transaction = match immediate(&self.connection).await {
            Ok(transaction) => transaction,
            Err(error) if is_busy(&error) => return Ok(ImportState::Busy),
            Err(error) => return Err(error.into()),
        };
        let now = encode_millis(now)?;
        let checkpoint = github_sync_checkpoint::Entity::find_by_id(repository_id)
            .one(&transaction)
            .await?;
        let fresh = checkpoint.is_none();
        let mut checkpoint = if let Some(row) = checkpoint {
            row
        } else {
            let first_seen = encode_millis(first_seen)?;
            github_sync_checkpoint::ActiveModel {
                repository_id: Set(repository_id.to_owned()),
                first_seen_millis: Set(first_seen),
                through_millis: Set(first_seen),
                last_fetch_millis: Set(0),
                replay_through_millis: Set(first_seen),
                replay_start_millis: Set(first_seen),
                replay_end_millis: Set(first_seen),
                replay_cursor: Set(None),
            }
            .insert(&transaction)
            .await?
        };
        if checkpoint.last_fetch_millis != 0
            && now.saturating_sub(checkpoint.last_fetch_millis) < encode_millis(interval)?
        {
            transaction.commit().await?;
            return Ok(ImportState::Idle);
        }
        checkpoint.last_fetch_millis = now;
        let active: github_sync_checkpoint::ActiveModel = checkpoint.clone().into();
        active.reset_all().update(&transaction).await?;
        transaction.commit().await?;

        Ok(ImportState::Active(Import {
            connection: self.connection.clone(),
            _lock: lock,
            repository_id: repository_id.to_owned(),
            fresh,
            window: SyncWindow {
                first_seen_millis: decode_millis(checkpoint.first_seen_millis)?,
                checkpoint_millis: decode_millis(checkpoint.through_millis)?,
                through_millis: decode_millis(now)?,
                replay: ReplayPosition {
                    through_millis: decode_millis(checkpoint.replay_through_millis)?,
                    start_millis: decode_millis(checkpoint.replay_start_millis)?,
                    end_millis: decode_millis(checkpoint.replay_end_millis)?,
                    cursor: checkpoint.replay_cursor,
                },
            },
        }))
    }

    pub async fn seed_pull_request_head(
        &self,
        repository_id: &str,
        head: &PullRequestHead,
    ) -> Result<(), Error> {
        github_pull_request_state::Entity::insert(github_pull_request_state::ActiveModel {
            repository_id: Set(repository_id.to_owned()),
            provider_object_id: Set(head.id.clone()),
            head_oid: Set(head.oid.clone()),
            // Only a full import can establish the activity version.
            source_version: Set(String::new()),
        })
        .on_conflict_do_nothing()
        .exec(&self.connection)
        .await?;
        Ok(())
    }

    pub async fn latest_ordinal(&self, repository_id: &str) -> Result<i64, Error> {
        latest_ordinal(&self.connection, repository_id).await
    }

    pub async fn ordinal(&self, repository_id: &str, id: Uuid) -> Result<i64, Error> {
        repository_event::Entity::find_by_id((repository_id.to_owned(), id.to_string()))
            .one(&self.connection)
            .await?
            .map(|row| row.ordinal)
            .ok_or(Error::MissingEvent(id))
    }

    pub async fn append_local_event(
        &self,
        repository_id: &str,
        pr: Option<u64>,
        input: EventInput,
    ) -> Result<Event, Error> {
        if pr == Some(0) {
            return Err(Error::InvalidPullRequest);
        }
        // Keep the existing non-null column. Zero denotes a repository-wide event.
        let number = encode_millis(pr.unwrap_or(0))?;
        let event = Event {
            id: Uuid::now_v7(),
            input,
        };
        let transaction = immediate_with_retry(&self.connection).await?;
        let ordinal = latest_ordinal(&transaction, repository_id)
            .await?
            .checked_add(1)
            .ok_or(Error::Overflow)?;
        insert_event(&transaction, repository_id, ordinal, number, &event).await?;
        transaction.commit().await?;
        Ok(event)
    }

    pub async fn recent_events(
        &self,
        repository_id: &str,
        limit: u64,
    ) -> Result<Vec<(i64, Event)>, Error> {
        let rows = repository_event::Entity::find()
            .filter(repository_event::Column::RepositoryId.eq(repository_id))
            .order_by_desc(repository_event::Column::Ordinal)
            .limit(limit.min(i64::MAX as u64))
            .all(&self.connection)
            .await?;
        rows.into_iter().rev().map(decode_event).collect()
    }

    pub async fn list_after(
        &self,
        repository_id: &str,
        ordinal: i64,
        limit: u64,
    ) -> Result<Vec<(i64, Event)>, Error> {
        let rows = repository_event::Entity::find()
            .filter(repository_event::Column::RepositoryId.eq(repository_id))
            .filter(repository_event::Column::Ordinal.gt(ordinal))
            .order_by_asc(repository_event::Column::Ordinal)
            .limit(limit.min(i64::MAX as u64))
            .all(&self.connection)
            .await?;
        rows.into_iter().map(decode_event).collect()
    }

    pub async fn first_after(
        &self,
        repository_id: &str,
        ordinal: i64,
        pr: Option<u64>,
        kinds: &[String],
        occurred_since: Option<u64>,
    ) -> Result<Option<Event>, Error> {
        let mut query = repository_event::Entity::find()
            .filter(repository_event::Column::RepositoryId.eq(repository_id))
            .filter(repository_event::Column::Ordinal.gt(ordinal));
        if let Some(pr) = pr {
            query =
                query.filter(repository_event::Column::PullRequestNumber.eq(encode_millis(pr)?));
        }
        if !kinds.is_empty() {
            query = query.filter(repository_event::Column::EventKind.is_in(kinds.to_vec()));
        }
        if let Some(since) = occurred_since {
            query = query.filter(repository_event::Column::OccurredAt.gte(encode_millis(since)?));
        }
        query
            .order_by_asc(repository_event::Column::Ordinal)
            .one(&self.connection)
            .await?
            .map(|row| serde_json::from_str(&row.event).map_err(Error::from))
            .transpose()
    }
}

impl Import {
    pub async fn pull_request_states(&self) -> Result<PullRequestStates, Error> {
        Ok(github_pull_request_state::Entity::find()
            .filter(github_pull_request_state::Column::RepositoryId.eq(&self.repository_id))
            .all(&self.connection)
            .await?
            .into_iter()
            .map(|row| {
                (
                    row.provider_object_id,
                    PullRequestState {
                        head_oid: row.head_oid,
                        version: row.source_version,
                    },
                )
            })
            .collect())
    }

    pub async fn finish(&self, mut activity: GithubActivity) -> Result<(), Error> {
        let transaction = immediate_with_retry(&self.connection).await?;
        // A listener can seed its head and become ready while this import is fetching.
        if !activity.states.is_empty() {
            let seeded = github_pull_request_state::Entity::find()
                .filter(github_pull_request_state::Column::RepositoryId.eq(&self.repository_id))
                .filter(github_pull_request_state::Column::SourceVersion.eq(""))
                .all(&transaction)
                .await?;
            for row in seeded {
                activity.collect_seeded_head_change(&row.provider_object_id, &row.head_oid)?;
            }
        }
        let resources = resolve_resource_ids(&transaction, &activity.resources()).await?;
        let events = activity.prepare_events(&resources)?;
        let mut ordinal = latest_ordinal(&transaction, &self.repository_id).await?;
        for event in events {
            let source_id = (
                self.repository_id.clone(),
                event.event_kind.clone(),
                event.provider_event_id.clone(),
                event.source_version.clone(),
            );
            if github_event_identity::Entity::find_by_id(source_id.clone())
                .one(&transaction)
                .await?
                .is_some()
            {
                continue;
            }
            let event_id = Uuid::now_v7();
            github_event_identity::ActiveModel {
                event_id: Set(event_id.to_string()),
                repository_id: Set(source_id.0),
                event_kind: Set(source_id.1),
                provider_event_id: Set(source_id.2),
                source_version: Set(source_id.3),
            }
            .insert(&transaction)
            .await?;
            ordinal = ordinal.checked_add(1).ok_or(Error::Overflow)?;
            let payload = &event.input.event.payload;
            let pr = payload
                .pointer("/change_proposal/number")
                .or_else(|| payload.pointer("/target/change_proposal/number"))
                .or_else(|| payload.pointer("/target/review_thread/change_proposal/number"))
                .and_then(serde_json::Value::as_u64)
                .filter(|number| *number > 0)
                .ok_or(Error::MissingPullRequest)?;
            let output = Event {
                id: event_id,
                input: event.input,
            };
            insert_event(
                &transaction,
                &self.repository_id,
                ordinal,
                encode_millis(pr)?,
                &output,
            )
            .await?;
        }
        if activity.searched {
            let checkpoint = github_sync_checkpoint::Entity::find_by_id(&self.repository_id)
                .one(&transaction)
                .await?
                .ok_or(Error::Overflow)?;
            let mut active: github_sync_checkpoint::ActiveModel = checkpoint.into();
            active.through_millis = Set(encode_millis(self.window.through_millis)?);
            active.replay_through_millis = Set(encode_millis(activity.replay.through_millis)?);
            active.replay_start_millis = Set(encode_millis(activity.replay.start_millis)?);
            active.replay_end_millis = Set(encode_millis(activity.replay.end_millis)?);
            active.replay_cursor = Set(activity.replay.cursor.clone());
            active.update(&transaction).await?;
        }
        for (id, state) in &activity.states {
            let key = (self.repository_id.clone(), id.clone());
            if let Some(row) = github_pull_request_state::Entity::find_by_id(key)
                .one(&transaction)
                .await?
            {
                if row.head_oid == state.head_oid && row.source_version == state.version {
                    continue;
                }
                let mut model: github_pull_request_state::ActiveModel = row.into();
                model.head_oid = Set(state.head_oid.clone());
                model.source_version = Set(state.version.clone());
                model.update(&transaction).await?;
            } else {
                github_pull_request_state::ActiveModel {
                    repository_id: Set(self.repository_id.clone()),
                    provider_object_id: Set(id.clone()),
                    head_oid: Set(state.head_oid.clone()),
                    source_version: Set(state.version.clone()),
                }
                .insert(&transaction)
                .await?;
            }
        }
        transaction.commit().await?;
        Ok(())
    }
}

// Maps provider objects to stable UUIDv7 identities.
async fn resolve_resource_ids<C: ConnectionTrait>(
    connection: &C,
    resources: &[ResourceKey],
) -> Result<ResourceIds, Error> {
    let mut resolved = HashMap::with_capacity(resources.len());
    for resource in resources {
        let primary_key = (
            resource.repository_id.clone(),
            resource.resource_kind.clone(),
            resource.provider_object_id.clone(),
        );
        let resource_id = if let Some(stored) =
            github_resource_identity::Entity::find_by_id(primary_key)
                .one(connection)
                .await?
        {
            Uuid::parse_str(&stored.resource_id)?
        } else {
            let id = Uuid::now_v7();
            github_resource_identity::ActiveModel {
                repository_id: Set(resource.repository_id.clone()),
                resource_kind: Set(resource.resource_kind.clone()),
                provider_object_id: Set(resource.provider_object_id.clone()),
                resource_id: Set(id.to_string()),
            }
            .insert(connection)
            .await?;
            id
        };
        resolved.insert(resource.clone(), resource_id);
    }
    Ok(resolved)
}

async fn latest_ordinal<C: ConnectionTrait>(
    connection: &C,
    repository_id: &str,
) -> Result<i64, Error> {
    Ok(repository_event::Entity::find()
        .filter(repository_event::Column::RepositoryId.eq(repository_id))
        .order_by_desc(repository_event::Column::Ordinal)
        .one(connection)
        .await?
        .map_or(0, |row| row.ordinal))
}

fn decode_event(row: repository_event::Model) -> Result<(i64, Event), Error> {
    Ok((row.ordinal, serde_json::from_str(&row.event)?))
}

async fn insert_event(
    transaction: &DatabaseTransaction,
    repository_id: &str,
    ordinal: i64,
    pull_request_number: i64,
    event: &Event,
) -> Result<(), Error> {
    repository_event::ActiveModel {
        repository_id: Set(repository_id.to_owned()),
        event_id: Set(event.id.to_string()),
        ordinal: Set(ordinal),
        event_kind: Set(event.input.event.kind.clone()),
        pull_request_number: Set(pull_request_number),
        occurred_at: Set(encode_millis(event.input.occurred_at)?),
        event: Set(serde_json::to_string(event)?),
    }
    .insert(transaction)
    .await?;
    Ok(())
}

async fn immediate_with_retry(
    connection: &DatabaseConnection,
) -> Result<DatabaseTransaction, DbErr> {
    loop {
        match immediate(connection).await {
            Err(error) if is_busy(&error) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            result => return result,
        }
    }
}

async fn immediate(connection: &DatabaseConnection) -> Result<DatabaseTransaction, DbErr> {
    connection
        .begin_with_options(TransactionOptions {
            sqlite_transaction_mode: Some(SqliteTransactionMode::Immediate),
            ..Default::default()
        })
        .await
}

async fn create_table<E: EntityTrait, C: ConnectionTrait>(
    connection: &C,
    entity: E,
) -> Result<(), DbErr> {
    let mut statement =
        Schema::new(connection.get_database_backend()).create_table_from_entity(entity);
    statement.if_not_exists();
    connection.execute(&statement).await?;
    Ok(())
}

pub fn is_busy(error: &DbErr) -> bool {
    // SQLite uses SQLITE_BUSY for writer contention and SQLITE_LOCKED for schema contention.
    let message = error.to_string();
    message.contains("database is locked") || message.contains("database table is locked")
}

fn encode_millis(value: u64) -> Result<i64, Error> {
    i64::try_from(value).map_err(|_| Error::Overflow)
}
fn decode_millis(value: i64) -> Result<u64, Error> {
    u64::try_from(value).map_err(|_| Error::Overflow)
}

fn repository_file_name(prefix: &str, repository_id: &str) -> String {
    let mut name = String::from(prefix);
    for byte in repository_id.bytes() {
        write!(name, "{byte:02x}").expect("writing to a String cannot fail");
    }
    name
}
