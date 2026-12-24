//! What only the operator can do, with the subcommands of the binary. None of this is reachable
//! through the API.
use crate::{
    access::{Database, Decisions, QUOTA, Role, lock_accounts, lock_decisions},
    error::{AppError, bad},
    keys::{self, ApiKey},
};
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{Acquire, PgConnection};
use uuid::Uuid;

/// Records stored before accounts existed.
#[derive(Clone, Debug)]
pub enum Unowned {
    All,
    /// These, and the records without an owner that they refer to.
    Records(Vec<Uuid>),
}

/// What an erasure destroys, and what it leaves.
#[derive(Debug)]
pub struct Erasure {
    /// ID and kind of the records.
    pub records: Vec<(Uuid, String)>,
    /// Public records that refer to them.
    pub dependents: Vec<Uuid>,
    /// Other records that they refer to, which keep their content.
    pub references: Vec<Uuid>,
}

impl Database {
    pub async fn create_account(
        &self,
        name: &str,
        role: Role,
        quota_bytes: Option<i64>,
    ) -> Result<Uuid, AppError> {
        let name = name.trim();
        if !(1..=64).contains(&name.chars().count()) || name.chars().any(char::is_control) {
            return Err(bad("a public name has 1 to 64 characters"));
        }
        let id = Uuid::new_v4();
        let added = sqlx::query("INSERT INTO storage.accounts(id,name,role,quota_bytes) VALUES($1,$2,$3,$4) ON CONFLICT (lower(name)) DO NOTHING")
            .bind(id)
            .bind(name)
            .bind(role.name())
            .bind(quota_bytes)
            .execute(&mut *self.unfiltered().await?)
            .await?;
        if added.rows_affected() == 0 {
            return Err(AppError::Conflict("this public name is taken".into()));
        }
        Ok(id)
    }
    pub async fn accounts(&self) -> Result<Vec<Value>, AppError> {
        Ok(
            sqlx::query_scalar("SELECT to_jsonb(a) FROM storage.accounts a ORDER BY created_at,id")
                .fetch_all(&mut *self.unfiltered().await?)
                .await?,
        )
    }
    /// Find an account by ID or public name.
    pub async fn find_account(&self, text: &str) -> Result<Uuid, AppError> {
        sqlx::query_scalar("SELECT id FROM storage.accounts WHERE id=$1 OR lower(name)=lower($2)")
            .bind(text.parse::<Uuid>().ok())
            .bind(text)
            .fetch_optional(&mut *self.unfiltered().await?)
            .await?
            .ok_or_else(|| bad(format!("no account {text:?}")))
    }
    pub async fn set_role(&self, account: Uuid, role: Role) -> Result<(), AppError> {
        self.change(
            "UPDATE storage.accounts SET role=$2 WHERE id=$1",
            account,
            role.name(),
        )
        .await
    }
    /// The keys of a disabled account stop working at once. Its records do not change.
    pub async fn set_active(&self, account: Uuid, active: bool) -> Result<(), AppError> {
        self.change(
            "UPDATE storage.accounts SET active=$2 WHERE id=$1",
            account,
            active,
        )
        .await
    }
    /// `None` gives the account the default of the server. Moderators have no quota: it only applies
    /// to them once they are users.
    pub async fn set_quota(&self, account: Uuid, bytes: Option<i64>) -> Result<(), AppError> {
        self.change(
            "UPDATE storage.accounts SET quota_bytes=$2 WHERE id=$1",
            account,
            bytes,
        )
        .await
    }
    /// Bytes that an account uses, and its quota if it has one.
    pub async fn usage(&self, account: Uuid) -> Result<(i64, Option<i64>), AppError> {
        sqlx::query_as(&format!(
            "SELECT used_bytes,{QUOTA} FROM storage.accounts WHERE id=$1"
        ))
        .bind(account)
        .bind(self.default_quota())
        .fetch_optional(&mut *self.unfiltered().await?)
        .await?
        .ok_or(AppError::NotFound)
    }
    async fn change<T>(&self, sql: &'static str, id: Uuid, value: T) -> Result<(), AppError>
    where
        T: Send + sqlx::Type<sqlx::Postgres> + for<'q> sqlx::Encode<'q, sqlx::Postgres>,
    {
        let changed = sqlx::query(sql)
            .bind(id)
            .bind(value)
            .execute(&mut *self.unfiltered().await?)
            .await?;
        if changed.rows_affected() == 0 {
            return Err(AppError::NotFound);
        }
        Ok(())
    }
    pub async fn create_key(
        &self,
        account: Uuid,
        label: &str,
        expires_at: Option<DateTime<Utc>>,
    ) -> Result<ApiKey, AppError> {
        ApiKey::create(
            &mut *self.unfiltered().await?,
            account,
            label,
            expires_at,
            None,
        )
        .await
    }
    pub async fn keys(&self, account: Uuid) -> Result<Vec<Value>, AppError> {
        keys::list(&mut *self.unfiltered().await?, account).await
    }
    pub async fn revoke_key(&self, id: Uuid) -> Result<(), AppError> {
        self.change(
            "UPDATE storage.api_keys SET revoked_at=COALESCE(revoked_at,$2) WHERE id=$1",
            id,
            Utc::now(),
        )
        .await
    }
    /// Number of records without an owner, for each kind.
    pub async fn unowned(&self) -> Result<Vec<(String, i64)>, AppError> {
        Ok(sqlx::query_as(
            "SELECT kind,count(*) FROM storage.records WHERE owner_id IS NULL AND published_at IS NULL \
             GROUP BY kind ORDER BY kind",
        )
        .fetch_all(&mut *self.unfiltered().await?)
        .await?)
    }
    /// Give records stored before accounts existed to an account, privately, with the records
    /// that they refer to. Returns how many.
    pub async fn assign(&self, account: Uuid, what: &Unowned) -> Result<u64, AppError> {
        let mut conn = self.unfiltered().await?;
        let mut tx = conn.begin().await?;
        lock_accounts(&mut tx, &[account]).await?;
        let ids = select(&mut tx, what).await?;
        let foreign: Option<Uuid> = sqlx::query_scalar(
            "WITH used AS MATERIALIZED (SELECT DISTINCT target FROM storage.links WHERE source=ANY($1)) \
             SELECT r.id FROM used JOIN storage.records r ON r.id=used.target WHERE r.owner_id IS NOT NULL AND r.owner_id<>$2 \
             AND (r.published_at IS NULL OR r.withdrawn_at IS NOT NULL) LIMIT 1",
        )
        .bind(&ids)
        .bind(account)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(id) = foreign {
            return Err(AppError::Conflict(format!(
                "these records use {id}, which was assigned to another account"
            )));
        }
        // Retries of an import by this account find what it already stored.
        let clash: Option<String> = sqlx::query_scalar(
            "SELECT r.idempotency_key FROM storage.records r JOIN storage.records o \
             ON o.kind=r.kind AND o.idempotency_key=r.idempotency_key AND o.owner_id=$2 WHERE r.id=ANY($1) \
             UNION ALL SELECT u.idempotency_key FROM storage.uploads u JOIN storage.uploads o \
             ON o.idempotency_key=u.idempotency_key AND o.owner_id=$2 WHERE u.id=ANY($1) LIMIT 1",
        )
        .bind(&ids)
        .bind(account)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(key) = clash {
            return Err(AppError::Conflict(format!(
                "the account already used the idempotency key {key:?} of one of these records"
            )));
        }
        let done = sqlx::query("UPDATE storage.records SET owner_id=$2 WHERE id=ANY($1)")
            .bind(&ids)
            .bind(account)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE storage.uploads SET owner_id=$2 WHERE owner_id IS NULL AND (id=ANY($1) OR $3 AND NOT completed)")
            .bind(&ids)
            .bind(account)
            .bind(matches!(what, Unowned::All))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(done.rows_affected())
    }
}

impl Database {
    /// Publish records without an owner, with the records that they refer to. Returns how many.
    pub async fn publish(&self, what: &Unowned, reason: &str) -> Result<u64, AppError> {
        check_reason(reason)?;
        let mut conn = self.unfiltered().await?;
        let mut tx = conn.begin().await?;
        lock_decisions(&mut tx, Decisions::Take).await?;
        let ids = select(&mut tx, what).await?;
        let private: Option<Uuid> = sqlx::query_scalar(
            "WITH used AS MATERIALIZED (SELECT DISTINCT target FROM storage.links WHERE source=ANY($1)) \
             SELECT r.id FROM used JOIN storage.records r ON r.id=used.target WHERE r.id<>ALL($1) \
             AND (r.published_at IS NULL OR r.withdrawn_at IS NOT NULL) LIMIT 1",
        )
        .bind(&ids)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(id) = private {
            return Err(AppError::Conflict(format!(
                "these records use {id}, which is private to an account or was withdrawn"
            )));
        }
        let done = sqlx::query(
            "UPDATE storage.records SET published_at=transaction_timestamp() WHERE id=ANY($1)",
        )
        .bind(&ids)
        .execute(&mut *tx)
        .await?;
        log(&mut tx, "publish", &ids, reason).await?;
        tx.commit().await?;
        Ok(done.rows_affected())
    }
    /// Destroy the content of public records for good, including those already withdrawn. Their IDs
    /// answer 410 with the reason. Without `confirmed`, nothing changes, and the answer says what
    /// would.
    pub async fn erase(
        &self,
        ids: &[Uuid],
        reason: &str,
        confirmed: bool,
    ) -> Result<Erasure, AppError> {
        check_reason(reason)?;
        let mut conn = self.unfiltered().await?;
        let mut tx = conn.begin().await?;
        lock_decisions(&mut tx, Decisions::Take).await?;
        let records: Vec<(Uuid, String)> = sqlx::query_as(
            "SELECT id,kind FROM storage.records WHERE id=ANY($1) AND published_at IS NOT NULL \
             AND erased_at IS NULL ORDER BY id FOR UPDATE",
        )
        .bind(ids)
        .fetch_all(&mut *tx)
        .await?;
        if let Some(id) = ids.iter().find(|id| records.iter().all(|r| r.0 != **id)) {
            return Err(bad(format!(
                "{id} is not public, or was already erased. The owner of a private record can \
                 delete it"
            )));
        }
        let dependents = sqlx::query_scalar(
            "WITH users AS MATERIALIZED (SELECT DISTINCT source FROM storage.links \
             WHERE target=ANY($1) AND source<>ALL($1)) \
             SELECT r.id FROM users JOIN storage.records r ON r.id=users.source \
             WHERE r.published_at IS NOT NULL AND r.withdrawn_at IS NULL ORDER BY r.id",
        )
        .bind(ids)
        .fetch_all(&mut *tx)
        .await?;
        let references = sqlx::query_scalar(
            "WITH used AS MATERIALIZED (SELECT DISTINCT target FROM storage.links \
             WHERE source=ANY($1) AND target<>ALL($1)) \
             SELECT r.id FROM used JOIN storage.records r ON r.id=used.target \
             WHERE r.erased_at IS NULL ORDER BY r.id",
        )
        .bind(ids)
        .fetch_all(&mut *tx)
        .await?;
        if confirmed {
            // A trigger deletes the content.
            sqlx::query(
                "UPDATE storage.records SET erased_at=transaction_timestamp(),idempotency_key=NULL,request_hash=NULL,\
                 withdrawn_at=COALESCE(withdrawn_at,transaction_timestamp()),\
                 withdrawal_reason=COALESCE(withdrawal_reason,$2) WHERE id=ANY($1)",
            )
            .bind(ids)
            .bind(reason.trim())
            .execute(&mut *tx)
            .await?;
            log(&mut tx, "erase", ids, reason).await?;
            tx.commit().await?;
        }
        Ok(Erasure {
            records,
            dependents,
            references,
        })
    }
    /// The last decisions, newest first.
    pub async fn moderation_log(&self, limit: i64) -> Result<Vec<Value>, AppError> {
        Ok(sqlx::query_scalar(
            "SELECT to_jsonb(l)||jsonb_build_object('actor',a.name) FROM storage.moderation_log l \
             LEFT JOIN storage.accounts a ON a.id=l.actor_id ORDER BY l.created_at DESC,l.id DESC LIMIT $1",
        )
        .bind(limit)
        .fetch_all(&mut *self.unfiltered().await?)
        .await?)
    }
}

fn check_reason(reason: &str) -> Result<(), AppError> {
    if reason.trim().is_empty() || reason.chars().count() > 4000 {
        return Err(bad("a reason has 1 to 4000 characters"));
    }
    Ok(())
}
/// Write a decision of the operator about records to the log.
async fn log(
    conn: &mut PgConnection,
    action: &str,
    ids: &[Uuid],
    reason: &str,
) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO storage.moderation_log(id,action,record_ids,reason) VALUES($1,$2,$3,$4)",
    )
    .bind(Uuid::new_v4())
    .bind(action)
    .bind(ids)
    .bind(reason.trim())
    .execute(conn)
    .await?;
    Ok(())
}

/// Records without an owner, with those that they refer to.
async fn select(conn: &mut PgConnection, what: &Unowned) -> Result<Vec<Uuid>, AppError> {
    let open = "owner_id IS NULL AND published_at IS NULL";
    let ids = match what {
        Unowned::All => {
            let sql = format!("SELECT id FROM storage.records WHERE {open} FOR UPDATE");
            sqlx::query_scalar(&sql).fetch_all(conn).await?
        }
        Unowned::Records(ids) => {
            let sql = format!(
                "WITH RECURSIVE found(id) AS (SELECT id FROM storage.records WHERE id=ANY($1) AND {open} \
                 UNION SELECT l.target FROM found f JOIN storage.links l ON l.source=f.id \
                 JOIN storage.records r ON r.id=l.target WHERE {open}) \
                 SELECT r.id FROM storage.records r WHERE r.id IN (SELECT id FROM found) FOR UPDATE"
            );
            let found: Vec<Uuid> = sqlx::query_scalar(&sql).bind(ids).fetch_all(conn).await?;
            if let Some(id) = ids.iter().find(|id| !found.contains(id)) {
                return Err(bad(format!("{id} is not a record without an owner")));
            }
            found
        }
    };
    if ids.is_empty() {
        return Err(bad("there is no record without an owner"));
    }
    Ok(ids)
}
