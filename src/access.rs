//! Who is asking, and what they can reach.
//!
//! This module holds the only pool of connections. Everything that serves a request goes through
//! a [`Session`], whose transactions resolve table names in the schema `visible`: views that only
//! contain what the caller can read (migration 0007). A query that forgets about access control
//! is therefore filtered, and a transaction without a viewer finds nothing.
//!
//! Every change to the records of an account holds the lock of its row in `accounts`. Changes to
//! one account happen one after the other, so there is no race between, for example, the deletion
//! of a record and a new reference to it.
use crate::{
    binary::sha,
    equivalence::{Analyser, DEFAULT_WORK_LIMIT},
    error::{AppError, bad},
};
use sqlx::{PgConnection, PgPool, Postgres, Transaction, pool::PoolConnection};
use std::{
    collections::HashMap,
    ops::{Deref, DerefMut},
    sync::{Arc, Mutex, Weak},
};
use tokio::sync::OwnedMutexGuard;
use uuid::Uuid;

/// Storage of an account for its private records, unless the operator gives it another one.
pub const DEFAULT_QUOTA: i64 = 1 << 30;
/// What a record counts for in the quota, in addition to its content.
pub const RECORD_BYTES: i64 = 1024;
/// SQL for the quota of a row of `accounts`. `$2` is the default of the server. Moderators, who are
/// trusted, have none.
pub(crate) const QUOTA: &str =
    "CASE role WHEN 'moderator' THEN NULL ELSE COALESCE(quota_bytes,$2) END";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Role {
    User,
    Moderator,
}
impl Role {
    pub fn name(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Moderator => "moderator",
        }
    }
}
impl std::str::FromStr for Role {
    type Err = AppError;
    fn from_str(name: &str) -> Result<Self, AppError> {
        match name {
            "user" => Ok(Self::User),
            "moderator" => Ok(Self::Moderator),
            _ => Err(bad("role must be user or moderator")),
        }
    }
}

/// An account, and the key that it used.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Caller {
    pub account: Uuid,
    pub key: Uuid,
    pub role: Role,
}

/// Who an upload is for. Its owner can use it at once in both cases.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Audience {
    /// Everyone, once a moderator has approved it.
    #[default]
    Everyone,
    /// Its owner alone, who can ask for its publication later.
    Owner,
}
impl Audience {
    /// Hash that identifies a request, for its retries. Uploads for everyone have the hash that
    /// they had before private ones existed.
    pub(crate) fn request_hash(self, content: &[u8]) -> String {
        match self {
            Self::Everyone => sha(content),
            Self::Owner => sha(&[content, b" private"].concat()),
        }
    }
}

/// Decides what a session can read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Viewer {
    /// Public records.
    Anonymous,
    /// Public records, and those of the account.
    Account(Caller),
    /// A moderator at work: public records, and those of one pending request.
    Moderator {
        caller: Caller,
        request: Option<Uuid>,
    },
}

#[derive(Clone)]
pub struct Database {
    pool: PgPool,
    turns: Turns,
    default_quota: i64,
    pub(crate) analyser: Analyser,
}
impl Database {
    pub fn new(pool: PgPool) -> Self {
        Self::with_work_limit(pool, DEFAULT_WORK_LIMIT)
    }
    /// `work_limit` bounds the canonical labelling of each problem.
    pub fn with_work_limit(pool: PgPool, work_limit: u64) -> Self {
        Self {
            pool,
            turns: Turns::default(),
            default_quota: DEFAULT_QUOTA,
            analyser: Analyser::new(work_limit),
        }
    }
    pub fn with_default_quota(self, bytes: i64) -> Self {
        Self {
            default_quota: bytes,
            ..self
        }
    }
    pub(crate) fn default_quota(&self) -> i64 {
        self.default_quota
    }
    pub async fn is_ready(&self) -> bool {
        sqlx::query("SELECT 1").execute(&self.pool).await.is_ok()
    }
    pub fn session(&self, viewer: Viewer) -> Session {
        Session {
            db: self.clone(),
            viewer,
        }
    }
    /// A connection without any filter, for the operator and for the work of the server itself.
    /// Never use it to answer a request: a test lists the files that do.
    pub(crate) async fn unfiltered(&self) -> Result<PoolConnection<Postgres>, AppError> {
        Ok(self.pool.acquire().await?)
    }
}

/// Access to the database on behalf of one viewer.
#[derive(Clone)]
pub struct Session {
    pub(crate) db: Database,
    viewer: Viewer,
}
impl Session {
    pub fn viewer(&self) -> Viewer {
        self.viewer
    }
    pub(crate) fn caller(&self) -> Result<Caller, AppError> {
        match self.viewer {
            Viewer::Anonymous => Err(AppError::MissingKey),
            Viewer::Account(caller) | Viewer::Moderator { caller, .. } => Ok(caller),
        }
    }
    /// Start reading. All the queries see the database at the same instant.
    pub(crate) async fn read(&self) -> Result<Scoped, AppError> {
        let begin = "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY";
        let tx = self.db.pool.begin_with(begin).await?;
        Scoped::new(tx, self.viewer).await
    }
    /// Start a change to the records of the caller.
    pub(crate) async fn write(&self) -> Result<Writer, AppError> {
        self.change(None, &[]).await
    }
    /// Start a request for publication, which depends on the last decisions: none is taken until
    /// the end of the transaction.
    pub(crate) async fn submit(&self) -> Result<Writer, AppError> {
        self.change(Some(Decisions::Wait), &[]).await
    }
    /// Start a decision of a moderator, which can change the records of other accounts. Decisions
    /// are taken one after the other.
    pub(crate) async fn moderate(&self, owners: &[Uuid]) -> Result<Writer, AppError> {
        if !matches!(self.viewer, Viewer::Moderator { .. }) {
            return Err(only_moderators());
        }
        self.change(Some(Decisions::Take), owners).await
    }
    async fn change(
        &self,
        decisions: Option<Decisions>,
        owners: &[Uuid],
    ) -> Result<Writer, AppError> {
        let caller = self.caller()?;
        let turn = self.db.turns.wait(caller.account).await;
        let mut scope = Scoped::new(self.db.pool.begin().await?, self.viewer).await?;
        // Always in this order: decisions, then accounts, then everything else.
        if let Some(decisions) = decisions {
            lock_decisions(&mut scope, decisions).await?;
        }
        lock_accounts(&mut scope, &[owners, &[caller.account]].concat()).await?;
        check_key(&mut scope, caller).await?;
        let mut writer = Writer {
            scope,
            caller,
            default_quota: self.db.default_quota,
            used: 0,
            _turn: turn,
        };
        writer.used = writer.usage().await?.0;
        Ok(writer)
    }
}

/// Refuse to use more than a quota, if there is one.
fn check_quota(used: i64, next: i64, quota: Option<i64>) -> Result<(), AppError> {
    match quota {
        Some(quota) if next > quota => Err(quota_reached(used, quota)),
        _ => Ok(()),
    }
}
fn quota_reached(used: i64, quota: i64) -> AppError {
    AppError::TooLarge(format!(
        "storage quota reached: this account uses {used} of its {quota} bytes, and this request \
         needs more. Delete private records or unfinished uploads, or ask the operator for more"
    ))
}

pub(crate) fn only_moderators() -> AppError {
    AppError::Forbidden("this is only for moderators".into())
}

/// Wait for the decision that is being taken, and make the next ones wait.
pub(crate) async fn lock_decisions(
    conn: &mut PgConnection,
    decisions: Decisions,
) -> Result<(), AppError> {
    let lock = match decisions {
        Decisions::Take => "SELECT pg_advisory_xact_lock(hashtext('osr moderation'))",
        Decisions::Wait => "SELECT pg_advisory_xact_lock_shared(hashtext('osr moderation'))",
    };
    sqlx::query(lock).execute(conn).await?;
    Ok(())
}
/// What a transaction does about the decisions of the moderators and of the operator.
#[derive(Clone, Copy)]
pub(crate) enum Decisions {
    /// Take one. There is one at a time.
    Take,
    /// Wait for the current one, and keep the next ones waiting.
    Wait,
}

/// Lock accounts until the end of the transaction, always in the same order.
pub(crate) async fn lock_accounts(conn: &mut PgConnection, ids: &[Uuid]) -> Result<(), AppError> {
    sqlx::query("SELECT 1 FROM storage.accounts WHERE id=ANY($1) ORDER BY id FOR NO KEY UPDATE")
        .bind(ids)
        .execute(conn)
        .await?;
    Ok(())
}

/// Check again that a key is valid, and keep it valid until the end of the transaction: a key that
/// was revoked, or an account that was disabled, stops a change that has not ended.
pub(crate) async fn check_key(conn: &mut PgConnection, caller: Caller) -> Result<(), AppError> {
    let role: Option<String> = sqlx::query_scalar(
        "SELECT a.role FROM storage.api_keys k JOIN storage.accounts a ON a.id=k.account_id \
         WHERE k.id=$1 AND a.id=$2 AND a.active AND k.revoked_at IS NULL \
         AND (k.expires_at IS NULL OR k.expires_at>clock_timestamp()) FOR SHARE OF k",
    )
    .bind(caller.key)
    .bind(caller.account)
    .fetch_optional(conn)
    .await?;
    match role {
        Some(role) if role == caller.role.name() => Ok(()),
        _ => Err(AppError::InvalidKey),
    }
}

/// A transaction that only sees what its viewer can read.
pub(crate) struct Scoped(Transaction<'static, Postgres>);
impl Scoped {
    async fn new(tx: Transaction<'static, Postgres>, viewer: Viewer) -> Result<Self, AppError> {
        let (scope, account, request) = match viewer {
            Viewer::Anonymous => ("reader", None, None),
            Viewer::Account(caller) => ("reader", Some(caller.account), None),
            Viewer::Moderator { request, .. } => ("moderator", None, request),
        };
        let text = |id: Option<Uuid>| id.map_or(String::new(), |id| id.to_string());
        let (account, request) = (text(account), text(request));
        let mut scoped = Self(tx);
        sqlx::query(
            "SELECT set_config('search_path','visible',TRUE),set_config('osr.scope',$1,TRUE),\
             set_config('osr.account',$2,TRUE),set_config('osr.request',$3,TRUE)",
        )
        .bind(scope)
        .bind(account)
        .bind(request)
        .execute(&mut *scoped)
        .await?;
        Ok(scoped)
    }
    /// The record that an account already created with an idempotency key, and the hash of that
    /// request. A record that was withdrawn still answers its retries.
    pub(crate) async fn retry_of(
        &mut self,
        account: Uuid,
        kind: &str,
        key: &str,
    ) -> Result<Option<(Uuid, Option<String>)>, AppError> {
        Ok(sqlx::query_as(
            "SELECT id,request_hash FROM storage.records WHERE owner_id=$1 AND kind=$2 AND idempotency_key=$3",
        )
        .bind(account)
        .bind(kind)
        .bind(key)
        .fetch_optional(&mut **self)
        .await?)
    }
    /// The answer for a record that the viewer cannot read. It says why only if the record was
    /// public: nothing tells a private record from one that does not exist.
    pub(crate) async fn absent(&mut self, kind: &str, id: Uuid) -> AppError {
        let withdrawn = sqlx::query_scalar(
            "SELECT withdrawal_reason FROM storage.records WHERE id=$1 AND kind=$2 AND withdrawn_at IS NOT NULL",
        )
        .bind(id)
        .bind(kind)
        .fetch_optional(&mut **self)
        .await;
        match withdrawn {
            Ok(Some(reason)) => AppError::Withdrawn(reason),
            Ok(None) => AppError::NotFound,
            Err(error) => error.into(),
        }
    }
}
impl Deref for Scoped {
    type Target = PgConnection;
    fn deref(&self) -> &PgConnection {
        &self.0
    }
}
impl DerefMut for Scoped {
    fn deref_mut(&mut self) -> &mut PgConnection {
        &mut self.0
    }
}

/// A transaction that changes the records of its caller. Dropping it cancels the changes.
pub(crate) struct Writer {
    scope: Scoped,
    pub(crate) caller: Caller,
    default_quota: i64,
    used: i64,
    _turn: OwnedMutexGuard<()>,
}
impl Writer {
    /// Bytes used by the caller, and its quota if it has one.
    async fn usage(&mut self) -> Result<(i64, Option<i64>), AppError> {
        let sql = format!("SELECT used_bytes,{QUOTA} FROM storage.accounts WHERE id=$1");
        Ok(sqlx::query_as(&sql)
            .bind(self.caller.account)
            .bind(self.default_quota)
            .fetch_one(&mut *self.scope)
            .await?)
    }
    /// Refuse content that cannot fit, before it is written. `commit` checks the exact size.
    pub(crate) async fn reserve(&mut self, bytes: usize) -> Result<(), AppError> {
        let (used, quota) = self.usage().await?;
        check_quota(used, used.saturating_add(bytes as i64), quota)
    }
    /// Add a record to the register. Nothing can be stored without this.
    pub(crate) async fn register(
        &mut self,
        kind: &str,
        id: Uuid,
        content_bytes: usize,
        retry: Option<(&str, &str)>,
        audience: Audience,
    ) -> Result<(), AppError> {
        let (key, hash) = retry.unzip();
        sqlx::query("INSERT INTO storage.records(id,kind,owner_id,bytes,idempotency_key,request_hash,waiting) VALUES($1,$2,$3,$4,$5,$6,$7)")
            .bind(id)
            .bind(kind)
            .bind(self.caller.account)
            .bind(RECORD_BYTES + content_bytes as i64)
            .bind(key)
            .bind(hash)
            .bind(audience == Audience::Everyone)
            .execute(&mut *self.scope)
            .await?;
        Ok(())
    }
    /// Keep the changes, unless they take the account over its quota.
    pub(crate) async fn commit(mut self) -> Result<(), AppError> {
        let (used, quota) = self.usage().await?;
        if used > self.used {
            check_quota(self.used, used, quota)?;
        }
        self.scope.0.commit().await?;
        Ok(())
    }
}
impl Deref for Writer {
    type Target = Scoped;
    fn deref(&self) -> &Scoped {
        &self.scope
    }
}
impl DerefMut for Writer {
    fn deref_mut(&mut self) -> &mut Scoped {
        &mut self.scope
    }
}

/// Lets each account make one change at a time without holding a connection while it waits, so
/// that one account cannot use up the pool.
#[derive(Clone, Default)]
struct Turns(Arc<Mutex<HashMap<Uuid, Weak<tokio::sync::Mutex<()>>>>>);
impl Turns {
    async fn wait(&self, account: Uuid) -> OwnedMutexGuard<()> {
        let turn = {
            let mut turns = self.0.lock().expect("no panic while holding this lock");
            turns.retain(|_, turn| turn.strong_count() > 0);
            let known = turns.get(&account).and_then(Weak::upgrade);
            known.unwrap_or_else(|| {
                let turn = Arc::default();
                turns.insert(account, Arc::downgrade(&turn));
                turn
            })
        };
        turn.lock_owned().await
    }
}
