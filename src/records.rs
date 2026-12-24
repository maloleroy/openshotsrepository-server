//! Records of any kind, by their entry in the register: state, list of one's own, deletion.
use crate::{
    access::{Scoped, Session, Writer},
    db::{page, page_limit},
    error::{AppError, bad},
    models::Cursor,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{Postgres, QueryBuilder};
use uuid::Uuid;

/// Kinds of records, which are also the names of their tables.
pub const KINDS: [&str; 8] = [
    "artifacts",
    "sources",
    "problems",
    "solutions",
    "circuits",
    "calibrations",
    "executions",
    "collections",
];

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordQuery {
    pub kind: Option<String>,
    pub state: Option<String>,
    pub cursor: Option<Cursor>,
    pub limit: Option<i64>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeleteQuery {
    /// Also delete what only this record used.
    #[serde(default)]
    pub unused: bool,
}

impl Scoped {
    /// Kind of a record that the viewer can read, if it can.
    async fn kind_of(&mut self, id: Uuid) -> Result<String, AppError> {
        let kind: Option<String> = sqlx::query_scalar("SELECT kind FROM records WHERE id=$1")
            .bind(id)
            .fetch_optional(&mut **self)
            .await?;
        if let Some(kind) = kind {
            return Ok(kind);
        }
        for kind in KINDS {
            let error = self.absent(kind, id).await;
            if !matches!(error, AppError::NotFound) {
                return Err(error);
            }
        }
        Err(AppError::NotFound)
    }
}
impl Writer {
    /// Whether a record belongs to the caller and can change.
    async fn can_delete(&mut self, id: Uuid) -> Result<bool, AppError> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM records WHERE id=$1 AND owner_id=$2) AND storage.can_change($1)",
        )
        .bind(id)
        .bind(self.caller.account)
        .fetch_one(&mut ***self)
        .await?)
    }
    /// Records that refer to a private record. They all belong to its owner.
    async fn users(&mut self, id: Uuid) -> Result<Vec<Uuid>, AppError> {
        Ok(sqlx::query_scalar(
            "SELECT DISTINCT source FROM storage.links WHERE target=$1 ORDER BY source LIMIT 11",
        )
        .bind(id)
        .fetch_all(&mut ***self)
        .await?)
    }
    /// Remove a record and all its content, which goes with its row in the register. The triggers
    /// check once more that it can change, and the foreign keys that nothing uses it.
    async fn remove(&mut self, id: Uuid) -> Result<(), AppError> {
        sqlx::query("DELETE FROM storage.records WHERE id=$1")
            .bind(id)
            .execute(&mut ***self)
            .await?;
        Ok(())
    }
    /// Records that a record refers to.
    async fn references(&mut self, id: Uuid) -> Result<Vec<Uuid>, AppError> {
        Ok(
            sqlx::query_scalar("SELECT DISTINCT target FROM storage.links WHERE source=$1")
                .bind(id)
                .fetch_all(&mut ***self)
                .await?,
        )
    }
}
impl Session {
    /// State of a record that the caller can read.
    pub async fn record(&self, id: Uuid) -> Result<Value, AppError> {
        let mut conn = self.read().await?;
        conn.kind_of(id).await?;
        Ok(sqlx::query_scalar(
            "SELECT jsonb_build_object('id',r.id,'kind',r.kind,'bytes',r.bytes,\
             'created_at',r.created_at,'access',a.access) \
             FROM records r JOIN access a ON a.id=r.id WHERE r.id=$1",
        )
        .bind(id)
        .fetch_one(&mut *conn)
        .await?)
    }
    /// Records of the caller, newest first.
    pub async fn records(&self, q: RecordQuery) -> Result<Value, AppError> {
        let caller = self.caller()?;
        let limit = page_limit(q.limit)?;
        let mut b = QueryBuilder::<Postgres>::new(
            "SELECT * FROM (SELECT jsonb_build_object('id',r.id,'kind',r.kind,'bytes',r.bytes,\
             'created_at',r.created_at,'access',a.access) AS record,r.id,r.kind,r.created_at,\
             a.access->>'state' AS state FROM records r JOIN access a ON a.id=r.id WHERE r.owner_id=",
        );
        b.push_bind(caller.account).push(") own WHERE TRUE");
        if let Some(kind) = q.kind {
            if !KINDS.contains(&kind.as_str()) {
                return Err(bad("unknown kind of record"));
            }
            b.push(" AND kind=").push_bind(kind);
        }
        if let Some(state) = q.state {
            if !["private", "pending", "public"].contains(&state.as_str()) {
                return Err(bad("unknown state"));
            }
            b.push(" AND state=").push_bind(state);
        }
        if let Some(cursor) = q.cursor {
            cursor.push(&mut b, "");
        }
        b.push(" ORDER BY created_at DESC,id DESC LIMIT ")
            .push_bind(limit + 1);
        let items = b
            .build_query_scalar()
            .fetch_all(&mut *self.read().await?)
            .await?;
        Ok(page(items, limit))
    }
    /// Delete a private record of the caller for good. Returns the IDs of what was deleted.
    pub async fn delete_record(&self, id: Uuid, q: DeleteQuery) -> Result<Value, AppError> {
        let mut tx = self.write().await?;
        tx.kind_of(id).await?;
        if !tx.can_delete(id).await? {
            let public: Option<bool> =
                sqlx::query_scalar("SELECT published_at IS NOT NULL FROM records WHERE id=$1")
                    .bind(id)
                    .fetch_optional(&mut **tx)
                    .await?;
            let Some(public) = public else {
                // A moderator has just withdrawn it.
                tx.kind_of(id).await?;
                return Err(AppError::NotFound);
            };
            return Err(AppError::Conflict(if public {
                "a public record cannot be deleted: only a moderator can withdraw it".into()
            } else {
                "this record is part of a pending request for publication: withdraw the request \
                 first"
                    .into()
            }));
        }
        let users = tx.users(id).await?;
        if !users.is_empty() {
            let more = if users.len() > 10 { " and others" } else { "" };
            let names: Vec<_> = users.iter().take(10).map(Uuid::to_string).collect();
            return Err(AppError::Conflict(format!(
                "this record is used by {}{more}: delete them first",
                names.join(", ")
            )));
        }
        let mut deleted = vec![id];
        let mut next = tx.references(id).await?;
        tx.remove(id).await?;
        while let Some(id) = next.pop().filter(|_| q.unused) {
            if deleted.contains(&id) || !tx.can_delete(id).await? || !tx.users(id).await?.is_empty()
            {
                continue;
            }
            next.extend(tx.references(id).await?);
            tx.remove(id).await?;
            deleted.push(id);
        }
        tx.commit().await?;
        Ok(json!({"deleted": deleted}))
    }
}
