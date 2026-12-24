//! Storage and queries for the equivalence of problems.
use crate::{
    access::{Database, Session},
    db::page_limit,
    equivalence::{Analysis, SCHEME, Status, Witness},
    error::AppError,
    models::{Cursor, PageQuery},
    objective::Objective,
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json, value::RawValue};
use sqlx::{PgConnection, Row, types::Json};
use std::collections::HashMap;
use uuid::Uuid;

/// SQL for the public form of a problem `r`, with its equivalence status.
pub fn projection() -> String {
    format!(
        "to_jsonb(r)||jsonb_build_object('equivalence',COALESCE((\
         SELECT jsonb_build_object('scheme',e.scheme,'status',e.status,'canonical_hash',e.canonical_hash,'detail',e.detail) \
         FROM problem_equivalence e WHERE e.problem_id=r.id AND e.scheme='{SCHEME}' \
         ORDER BY e.status='unknown',e.work DESC LIMIT 1),\
         jsonb_build_object('scheme','{SCHEME}','status','unknown','canonical_hash',NULL,'detail','not computed yet')))"
    )
}

/// SQL condition: problem `r` has no final status in a table of equivalences.
fn undecided(equivalence: &str) -> String {
    format!(
        "NOT EXISTS(SELECT 1 FROM {equivalence} e WHERE e.problem_id=r.id AND e.scheme='{SCHEME}' AND e.status<>'unknown')"
    )
}

/// JSON text of the `data` field in the JSON text of a resource.
fn data_text(resource: &str) -> Result<String, AppError> {
    let fields: HashMap<String, &RawValue> = serde_json::from_str(resource)?;
    Ok(fields
        .get("data")
        .map_or("{}", |data| data.get())
        .to_owned())
}

/// Record one attempt. An attempt already recorded, or a decision already taken, is kept.
pub async fn insert(conn: &mut PgConnection, id: Uuid, analysis: Analysis) -> Result<(), AppError> {
    let (status, hash, witness, detail) = match analysis.status {
        Status::Canonical { hash, witness } => ("canonical", Some(hash), Some(witness), None),
        Status::NotApplicable(detail) => ("not_applicable", None, None, Some(detail)),
        Status::Unknown(detail) => ("unknown", None, None, Some(detail)),
    };
    // The problem may have been deleted during the analysis.
    sqlx::query("INSERT INTO storage.problem_equivalence(problem_id,scheme,status,canonical_hash,witness,detail,work) SELECT id,$2,$3,$4,$5,$6,$7 FROM storage.problems WHERE id=$1 FOR KEY SHARE ON CONFLICT DO NOTHING")
        .bind(id)
        .bind(SCHEME)
        .bind(status)
        .bind(hash)
        .bind(witness.map(Json))
        .bind(detail)
        .bind(analysis.work as i64)
        .execute(conn)
        .await?;
    Ok(())
}

impl Session {
    /// Objective of a validated problem; `text` is the JSON that `value` was parsed from.
    pub(crate) async fn objective(&self, value: &Value, text: &str) -> Result<Objective, AppError> {
        let kind = value["kind"].as_str().unwrap_or_default().to_owned();
        let variables = value["n_variables"].as_u64().unwrap_or_default() as usize;
        self.db
            .analyser
            .read(kind, variables, data_text(text)?)
            .await
    }

    /// Problems equivalent to `id`, each with the mapping from the states of `id` to its states.
    pub async fn equivalents(&self, id: Uuid, page: PageQuery) -> Result<Value, AppError> {
        let limit = page_limit(page.limit)?;
        let mut conn = self.read().await?;
        let problem = conn.resource("problems", id).await?;
        let mut response = json!({
            "problem_id": id,
            "equivalence": problem["equivalence"],
            "complete": false,
            "items": [],
            "next_cursor": null,
        });
        let Some(hash) = problem["equivalence"]["canonical_hash"].as_str() else {
            return Ok(response);
        };
        let Json(source): Json<Witness> = sqlx::query_scalar(
            "SELECT witness FROM problem_equivalence WHERE problem_id=$1 AND canonical_hash=$2",
        )
        .bind(id)
        .bind(hash)
        .fetch_one(&mut *conn)
        .await?;
        // Undecided problems of the same size might be equivalent too. As everywhere, this only
        // covers the problems that the caller can read.
        let complete: bool = sqlx::query_scalar(&format!(
            "SELECT NOT EXISTS(SELECT 1 FROM problems r WHERE r.n_variables=$1 AND {})",
            undecided("problem_equivalence")
        ))
        .bind(source.variables.len() as i32)
        .fetch_one(&mut *conn)
        .await?;
        let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new(format!(
            "SELECT w.witness,{} AS problem FROM problem_equivalence w JOIN problems r ON r.id=w.problem_id WHERE w.canonical_hash=",
            projection()
        ));
        query.push_bind(hash).push(" AND r.id<>").push_bind(id);
        if let Some(cursor) = page.cursor {
            cursor.push(&mut query, "r.");
        }
        query
            .push(" ORDER BY r.created_at DESC,r.id DESC LIMIT ")
            .push_bind(limit + 1);
        let mut rows = query.build().fetch_all(&mut *conn).await?;
        let more = rows.len() > limit as usize;
        rows.truncate(limit as usize);
        let items: Vec<Value> = rows
            .iter()
            .map(|row| {
                let Json(target): Json<Witness> = row.get("witness");
                json!({"problem": row.get::<Value, _>("problem"), "mapping": source.mapping_to(&target)})
            })
            .collect();
        if more {
            let next = Cursor::after(&items[items.len() - 1]["problem"]);
            response["next_cursor"] = json!(next.map(|cursor| cursor.to_string()));
        }
        response["items"] = items.into();
        response["complete"] = complete.into();
        Ok(response)
    }
}

impl Database {
    /// Analyse the stored problems that have no final status and did not reach the work limit: those
    /// stored before this scheme, under a lower limit, or while the server was busy. Returns how
    /// many were analysed. Safe to repeat and to run concurrently.
    pub async fn backfill_equivalence(&self) -> Result<u64, AppError> {
        let next = format!(
            "SELECT r.id,r.created_at,r.kind,r.n_variables,r.data::text AS data FROM storage.problems r WHERE ($1::uuid IS NULL OR (r.created_at,r.id)>($3,$1)) AND {} AND NOT EXISTS(SELECT 1 FROM storage.problem_equivalence e WHERE e.problem_id=r.id AND e.scheme='{SCHEME}' AND e.work>=$2) ORDER BY r.created_at,r.id LIMIT 1",
            undecided("storage.problem_equivalence")
        );
        let mut last: Option<(Uuid, DateTime<Utc>)> = None;
        let mut count = 0;
        while let Some(row) = sqlx::query(&next)
            .bind(last.map(|(id, _)| id))
            .bind(self.analyser.work_limit() as i64)
            .bind(last.map(|(_, created_at)| created_at))
            .fetch_optional(&mut *self.unfiltered().await?)
            .await?
        {
            let id: Uuid = row.get("id");
            let variables = row.get::<i32, _>("n_variables") as usize;
            let objective = self
                .analyser
                .read(row.get("kind"), variables, row.get("data"))
                .await;
            // Stored before explicit objectives were validated.
            let objective = objective.or_else(|error| match error {
                AppError::BadRequest(message) => Ok(Objective::NotApplicable(message)),
                error => Err(error),
            })?;
            let analysis = self.analyser.analyse(objective, None).await;
            insert(&mut *self.unfiltered().await?, id, analysis).await?;
            last = Some((id, row.get("created_at")));
            count += 1;
        }
        Ok(count)
    }
}
