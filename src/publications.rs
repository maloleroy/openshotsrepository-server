//! Publication after a review: requests for publication, decisions of the moderators.
//!
//! What is uploaded for everyone waits for a review. When moderators look for work, the server
//! makes a request with what each account uploaded. Owners can also ask for the publication of
//! records that they first kept private.
//!
//! A request lists every record that would become public. From its creation to the decision,
//! these records are frozen, and the approval publishes exactly this list. The triggers of
//! migration 0008 enforce it again when the transaction ends.
use crate::{
    access::{Scoped, Session, Writer},
    db::{page, page_limit},
    error::{AppError, bad},
    models::{Cursor, PageQuery},
    records::KINDS,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{Postgres, QueryBuilder};
use std::collections::BTreeSet;
use uuid::Uuid;

/// The licence that contributors accept, with a request or with an upload that is not private.
pub const LICENCE: &str = "CC-BY-4.0";
/// Records that an owner can choose for one request.
const MAX_CHOSEN: usize = 1000;
/// Records that one request can cover, with those that they refer to.
const MAX_RECORDS: usize = 10_000;
/// Pending requests that an account can have, so that nobody can bury the others.
const MAX_PENDING: i64 = 100;
/// Requests that an account can send in a day. They are kept, and do not count in the quota.
const MAX_DAILY: i64 = 200;
const MAX_TEXT: usize = 4000;
/// Accounts whose uploads are collected at a time.
const MAX_COLLECTED: i64 = 1000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    pub records: Vec<Uuid>,
    /// Also publish the solutions of the problems, among the private records of the caller.
    #[serde(default)]
    pub include_solutions: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Submission {
    pub records: Vec<Uuid>,
    #[serde(default)]
    pub include_solutions: bool,
    #[serde(default)]
    pub note: String,
    pub licence: String,
    pub confirms_rights: bool,
    /// That of the preview: what is submitted is what its owner saw.
    pub digest: String,
}
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicationQuery {
    pub state: Option<String>,
    pub cursor: Option<Cursor>,
    pub limit: Option<i64>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Choice {
    pub records: Vec<Uuid>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Approval {
    /// That of the request that was reviewed.
    pub digest: String,
    pub reason: Option<String>,
    /// Records that stay private, with those that refer to them.
    #[serde(default)]
    pub leave_out: Vec<Uuid>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rejection {
    pub reason: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Withdrawal {
    pub records: Vec<Uuid>,
    /// Shown to everyone who asks for these records.
    pub reason: String,
    /// Accept that public records that are not in this list keep referring to them.
    #[serde(default)]
    pub leave_dependents: bool,
}

/// What a request would publish.
struct Selected {
    chosen: Vec<Uuid>,
    /// All the records, by increasing ID.
    records: Vec<Uuid>,
    /// Public records that these refer to.
    public: Vec<Uuid>,
    /// Private solutions of these problems that are not included.
    left_out: Vec<Uuid>,
    digest: String,
}

fn reason(text: &str) -> Result<&str, AppError> {
    let text = text.trim();
    if text.is_empty() || text.chars().count() > MAX_TEXT || text.contains('\0') {
        return Err(bad(format!("a reason has 1 to {MAX_TEXT} characters")));
    }
    Ok(text)
}
fn already_requested(id: Uuid, request: Uuid) -> AppError {
    AppError::Conflict(format!(
        "{id} is already part of the pending request {request}: wait for its decision, or withdraw \
         it"
    ))
}
fn names(ids: &[Uuid]) -> String {
    let more = if ids.len() > 10 { " and others" } else { "" };
    let names: Vec<_> = ids.iter().take(10).map(Uuid::to_string).collect();
    names.join(", ") + more
}
/// SQL for what a person should look at in a record `t`, without its content. Texts are cut,
/// because a list can have thousands of them.
fn summary(kind: &str) -> &'static str {
    match kind {
        "artifacts" => {
            "'format',left(t.format,200),'media_type',left(t.media_type,200),'size',t.size,'sha256',t.sha256"
        }
        "sources" => "'uri',left(t.uri,500),'sha256',t.sha256,'artifact_id',t.artifact_id",
        "problems" => "'problem_kind',left(t.kind,200),'n_variables',t.n_variables",
        "solutions" => {
            "'problem_id',t.problem_id,'status',left(t.status,200),'objective',t.objective"
        }
        "circuits" => {
            "'circuit_hash',t.circuit_hash,'n_qubits',t.n_qubits,'n_clbits',t.n_clbits,\
             'problem_id',t.problem_id,'fingerprint_artifact_id',t.fingerprint_artifact_id,\
             'physical_artifact_id',(SELECT min(f.artifact_id::text) FROM circuit_forms f WHERE f.circuit_id=t.id)"
        }
        "calibrations" => "'backend',left(t.backend,200),'measured_at',t.measured_at",
        "executions" => {
            "'backend',left(t.backend,200),'job_id',left(t.job_id,200),'executed_at',t.executed_at,\
             'circuit_id',t.circuit_id,'calibration_id',t.calibration_id"
        }
        _ => {
            "'result_kind',t.result_kind,'backend',left(t.backend,200),'n_qubits',t.n_qubits,\
             'shots',t.shots,'entries',t.entries,'executed_at',t.executed_at,'circuit_id',t.circuit_id,\
             'problem_id',t.problem_id,'execution_id',t.execution_id,\
             'calibration_id',t.calibration_id,'supersedes_id',t.supersedes_id"
        }
    }
}

impl Scoped {
    /// Describe records that the viewer can read, by kind and age. The free fields of a record can
    /// be large: only their names are given.
    async fn describe(&mut self, ids: &[Uuid]) -> Result<Vec<Value>, AppError> {
        let mut found = Vec::new();
        for kind in KINDS {
            let free = match kind {
                "artifacts" => "NULL::jsonb",
                "collections" => "t.metadata",
                _ => "t.data",
            };
            let sql = format!(
                "SELECT jsonb_build_object('id',r.id,'kind',r.kind,'bytes',r.bytes,'created_at',r.created_at,\
                 'access',t.access,'summary',jsonb_build_object({}),'metadata_fields',\
                 (SELECT jsonb_agg(left(f.name,200)) FROM (SELECT jsonb_object_keys(CASE jsonb_typeof({free}) WHEN 'object' THEN {free} END) AS name LIMIT 100) f)) \
                 FROM {kind} t JOIN records r ON r.id=t.id WHERE r.id=ANY($1) ORDER BY r.created_at,r.id",
                summary(kind)
            );
            let items: Vec<Value> = sqlx::query_scalar(&sql)
                .bind(ids)
                .fetch_all(&mut **self)
                .await?;
            found.extend(items);
        }
        Ok(found)
    }
    /// Find everything that publishing some private records of an account would make public.
    async fn select(
        &mut self,
        account: Uuid,
        chosen: &[Uuid],
        solutions: bool,
    ) -> Result<Selected, AppError> {
        if !(1..=MAX_CHOSEN).contains(&chosen.len()) {
            return Err(bad(format!("choose 1 to {MAX_CHOSEN} records")));
        }
        let mut chosen = chosen.to_vec();
        chosen.sort();
        chosen.dedup();
        let mut records = BTreeSet::new();
        let mut public = BTreeSet::new();
        let mut next = chosen.clone();
        while !next.is_empty() {
            for (id, owned, state, request) in self.states(account, &next).await? {
                match (state.as_str(), owned) {
                    ("private" | "pending", true) => match request {
                        Some(request) => return Err(already_requested(id, request)),
                        None => {
                            records.insert(id);
                        }
                    },
                    ("public", _) if chosen.contains(&id) => {
                        return Err(AppError::Conflict(format!("{id} is already public")));
                    }
                    ("public", _) => {
                        public.insert(id);
                    }
                    _ => return Err(AppError::NotFound),
                }
            }
            // Only what is already public can have been withdrawn.
            let seen = |id: &&Uuid| !records.contains(id) && !public.contains(id);
            if let Some(id) = next.iter().find(seen) {
                if chosen.contains(id) {
                    return Err(bad(format!("unknown record {id}")));
                }
                return Err(AppError::Conflict(format!(
                    "these records refer to {id}, which was withdrawn: store them again without \
                     it, or with another record"
                )));
            }
            if records.len() > MAX_RECORDS {
                return Err(bad(format!(
                    "a request covers at most {MAX_RECORDS} records, with those that they refer \
                     to: choose fewer"
                )));
            }
            let mut sources: Vec<_> = next.into_iter().filter(|id| records.contains(id)).collect();
            if solutions {
                sources.extend(self.solutions(account, &sources, &records).await?);
            }
            next = self.targets(&sources).await?;
            next.extend(sources.iter().filter(|id| !records.contains(id)));
            next.retain(|id| !records.contains(id) && !public.contains(id));
            next.sort();
            next.dedup();
        }
        let records: Vec<_> = records.into_iter().collect();
        let kept = records.iter().copied().collect();
        let left_out = self.solutions(account, &records, &kept).await?;
        let left_out = self.private(&left_out).await?;
        Ok(Selected {
            digest: self.digest(&records).await?,
            chosen,
            records,
            public: public.into_iter().collect(),
            left_out,
        })
    }
    /// Owner, state and request of the given records, for those that the viewer can read.
    async fn states(
        &mut self,
        account: Uuid,
        ids: &[Uuid],
    ) -> Result<Vec<(Uuid, bool, String, Option<Uuid>)>, AppError> {
        Ok(sqlx::query_as(
            "SELECT r.id,COALESCE(r.owner_id=$2,FALSE),a.access->>'state',r.publication_id \
             FROM records r JOIN access a ON a.id=r.id WHERE r.id=ANY($1)",
        )
        .bind(ids)
        .bind(account)
        .fetch_all(&mut **self)
        .await?)
    }
    /// Private solutions of an account for some problems, except those already `known`.
    async fn solutions(
        &mut self,
        account: Uuid,
        problems: &[Uuid],
        known: &BTreeSet<Uuid>,
    ) -> Result<Vec<Uuid>, AppError> {
        let found: Vec<Uuid> = sqlx::query_scalar(
            "SELECT s.id FROM solutions s JOIN records r ON r.id=s.id WHERE s.problem_id=ANY($1) \
             AND r.owner_id=$2 AND r.published_at IS NULL AND r.publication_id IS NULL ORDER BY s.id LIMIT $3",
        )
        .bind(problems)
        .bind(account)
        .bind((MAX_RECORDS + known.len() + 1) as i64)
        .fetch_all(&mut **self)
        .await?;
        Ok(found.into_iter().filter(|id| !known.contains(id)).collect())
    }
    /// Those of some unpublished records that do not wait for a review.
    async fn private(&mut self, ids: &[Uuid]) -> Result<Vec<Uuid>, AppError> {
        Ok(sqlx::query_scalar(
            "SELECT id FROM records WHERE id=ANY($1) AND NOT waiting ORDER BY id",
        )
        .bind(ids)
        .fetch_all(&mut **self)
        .await?)
    }
    async fn targets(&mut self, sources: &[Uuid]) -> Result<Vec<Uuid>, AppError> {
        Ok(
            sqlx::query_scalar("SELECT DISTINCT target FROM storage.links WHERE source=ANY($1)")
                .bind(sources)
                .fetch_all(&mut **self)
                .await?,
        )
    }
    async fn digest(&mut self, ids: &[Uuid]) -> Result<String, AppError> {
        Ok(sqlx::query_scalar("SELECT storage.digest($1)")
            .bind(ids)
            .fetch_one(&mut **self)
            .await?)
    }
    /// A request that the viewer can see, with its records if they are still those of the request.
    async fn publication(&mut self, id: Uuid) -> Result<Value, AppError> {
        let found: Option<Value> = sqlx::query_scalar(&format!(
            "SELECT {PUBLICATION}||jsonb_build_object('digest',p.digest,'requested',p.requested,\
             'record_ids',p.record_ids,'left_out',p.left_out) FROM publications p WHERE id=$1"
        ))
        .bind(id)
        .fetch_optional(&mut **self)
        .await?;
        let mut request = found.ok_or(AppError::NotFound)?;
        if let Some(ids) = request["record_ids"].as_array() {
            let ids: Vec<Uuid> = serde_json::from_value(json!(ids))?;
            let items = self.describe(&ids).await?;
            request["public_references"] = json!(self.public_references(&ids).await?);
            request["records"] = json!(items);
            // They answer 410 to everyone, and are not in this list any more.
            let withdrawn: Vec<Value> = sqlx::query_scalar(
                "SELECT jsonb_build_object('id',id,'kind',kind,'withdrawn_at',withdrawn_at,\
                 'reason',withdrawal_reason) FROM storage.records \
                 WHERE id=ANY($1) AND withdrawn_at IS NOT NULL ORDER BY id",
            )
            .bind(&ids)
            .fetch_all(&mut **self)
            .await?;
            request["withdrawn_records"] = json!(withdrawn);
        }
        request["computed_by_the_server"] = json!(COMPUTED);
        Ok(request)
    }
    async fn public_references(&mut self, ids: &[Uuid]) -> Result<Vec<Uuid>, AppError> {
        Ok(sqlx::query_scalar(
            "SELECT DISTINCT target FROM storage.links WHERE source=ANY($1) AND target<>ALL($1) ORDER BY target",
        )
        .bind(ids)
        .fetch_all(&mut **self)
        .await?)
    }
}
/// Summary of a request `p`.
const PUBLICATION: &str = "jsonb_build_object('id',p.id,'state',p.state,'contributor',p.contributor,\
    'automatic',p.automatic,'note',p.note,'licence',p.licence,'n_records',p.n_records,'n_left_out',p.n_left_out,'created_at',p.created_at,\
    'decided_at',p.decided_at,'decided_by_contributor',p.decided_by_contributor,'reason',p.reason)";
/// Said with every list of records, because it is the only thing that can appear later.
const COMPUTED: &str = "The equivalence status of a problem is not part of the review: the server \
    computes it from the content of the problem alone, and can do so after the publication.";

impl Writer {
    /// Lock a pending request until the end of the transaction.
    async fn pending(&mut self, id: Uuid) -> Result<Pending, AppError> {
        let request: Pending = sqlx::query_as(
            "SELECT owner_id,state,digest,record_ids FROM storage.publications WHERE id=$1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut ***self)
        .await?
        .ok_or(AppError::NotFound)?;
        if request.state != "pending" {
            return Err(AppError::Conflict(format!(
                "this request was already {}",
                request.state
            )));
        }
        Ok(request)
    }
    /// Make a request with records of an account, which are frozen from now on.
    async fn submit(&mut self, new: Request<'_>) -> Result<Uuid, AppError> {
        let id = Uuid::new_v4();
        sqlx::query("INSERT INTO storage.publications(id,owner_id,note,licence,confirms_rights,requested,record_ids,digest,automatic) VALUES($1,$2,$3,$4,TRUE,$5,$6,$7,$8)")
            .bind(id)
            .bind(new.owner)
            .bind(new.note)
            .bind(LICENCE)
            .bind(new.chosen)
            .bind(new.records)
            .bind(new.digest)
            .bind(new.automatic)
            .execute(&mut ***self)
            .await?;
        sqlx::query("UPDATE storage.records SET publication_id=$1,waiting=FALSE WHERE id=ANY($2)")
            .bind(id)
            .bind(new.records)
            .execute(&mut ***self)
            .await?;
        Ok(id)
    }
    /// Stop the wait of some records for a review, and of those that refer to them, which cannot
    /// be public without them. Returns the ones that waited.
    async fn stop_waiting(&mut self, ids: &[Uuid]) -> Result<Vec<Uuid>, AppError> {
        let mut found: BTreeSet<Uuid> = ids.iter().copied().collect();
        let mut next = ids.to_vec();
        while !next.is_empty() {
            next = sqlx::query_scalar(
                "WITH users AS MATERIALIZED (SELECT DISTINCT source FROM storage.links WHERE target=ANY($1)) \
                 SELECT r.id FROM users JOIN storage.records r ON r.id=users.source WHERE r.waiting",
            )
            .bind(&next)
            .fetch_all(&mut ***self)
            .await?;
            next.retain(|id| found.insert(*id));
        }
        let found: Vec<_> = found.into_iter().collect();
        Ok(sqlx::query_scalar(
            "UPDATE storage.records SET waiting=FALSE WHERE id=ANY($1) AND waiting RETURNING id",
        )
        .bind(&found)
        .fetch_all(&mut ***self)
        .await?)
    }
    /// Make a request with what an account uploaded for everyone, the oldest first. What refers to
    /// a record of another pending request waits for its decision. What can never be public is
    /// private from now on.
    async fn collect(&mut self, owner: Uuid) -> Result<Option<Uuid>, AppError> {
        let mut limit = MAX_RECORDS / 2;
        let mut later = BTreeSet::new();
        loop {
            let oldest: Vec<Uuid> = sqlx::query_scalar(
                "SELECT id FROM storage.records WHERE owner_id=$1 AND waiting AND id<>ALL($2) \
                 ORDER BY created_at,id LIMIT $3",
            )
            .bind(owner)
            .bind(later.iter().copied().collect::<Vec<Uuid>>())
            .bind(limit as i64)
            .fetch_all(&mut ***self)
            .await?;
            if oldest.is_empty() {
                return Ok(None);
            }
            let found = self.waiting(&oldest).await?;
            if !found.hopeless.is_empty() {
                let hopeless: Vec<_> = found.hopeless.into_iter().collect();
                self.stop_waiting(&hopeless).await?;
                continue;
            }
            later.extend(found.later.iter().copied());
            let records: Vec<_> = found.records.difference(&found.later).copied().collect();
            // A few records refer to newer ones, so there can be more than `limit`. If one needs too
            // many by itself, they go first.
            if records.len() > MAX_RECORDS {
                if limit == 1 {
                    later.extend(oldest);
                    limit = MAX_RECORDS;
                }
                limit /= 2;
                continue;
            }
            if records.is_empty() {
                continue;
            }
            let digest = self.digest(&records).await?;
            let request = Request {
                owner,
                note: "",
                chosen: &records,
                records: &records,
                digest: &digest,
                automatic: true,
            };
            return Ok(Some(self.submit(request).await?));
        }
    }
    /// The given records, which wait for a review, with the waiting ones that they refer to.
    async fn waiting(&mut self, ids: &[Uuid]) -> Result<Waiting, AppError> {
        let mut found = Waiting {
            records: ids.iter().copied().collect(),
            ..Waiting::default()
        };
        let mut links = Vec::new();
        let mut next = ids.to_vec();
        while !next.is_empty() {
            let used: Vec<(Uuid, Uuid, bool, bool)> = sqlx::query_as(
                "WITH used AS MATERIALIZED (SELECT source,target FROM storage.links WHERE source=ANY($1)) \
                 SELECT used.source,used.target,r.waiting,r.publication_id IS NOT NULL AND r.published_at IS NULL \
                 FROM used JOIN storage.records r ON r.id=used.target \
                 WHERE r.published_at IS NULL OR r.withdrawn_at IS NOT NULL",
            )
            .bind(&next)
            .fetch_all(&mut ***self)
            .await?;
            next.clear();
            for (source, target, waits, requested) in used {
                if waits {
                    links.push((source, target));
                    if found.records.insert(target) {
                        next.push(target);
                    }
                } else if requested {
                    found.later.insert(source);
                } else {
                    found.hopeless.insert(source);
                }
            }
        }
        // What refers to a record that has to wait has to wait as well.
        loop {
            let before = found.later.len();
            for (source, target) in &links {
                if found.later.contains(target) {
                    found.later.insert(*source);
                }
            }
            if found.later.len() == before {
                return Ok(found);
            }
        }
    }
    /// Some records of a request, with those of the same request that refer to them.
    async fn with_dependents(
        &mut self,
        ids: &[Uuid],
        request: &[Uuid],
    ) -> Result<Vec<Uuid>, AppError> {
        let mut found: BTreeSet<Uuid> = ids.iter().copied().collect();
        let mut next: Vec<Uuid> = ids.to_vec();
        while !next.is_empty() {
            next = sqlx::query_scalar(
                "SELECT DISTINCT source FROM storage.links WHERE target=ANY($1) AND source=ANY($2)",
            )
            .bind(&next)
            .bind(request)
            .fetch_all(&mut ***self)
            .await?;
            next.retain(|id| found.insert(*id));
        }
        Ok(found.into_iter().collect())
    }
    /// End a pending request, and free its records, or those left out if it is approved.
    async fn decide(
        &mut self,
        id: Uuid,
        state: &str,
        reason: Option<&str>,
        left_out: &[Uuid],
    ) -> Result<(), AppError> {
        sqlx::query("UPDATE storage.publications SET state=$2,decided_at=transaction_timestamp(),decided_by=$3,reason=$4,left_out=$5 WHERE id=$1")
            .bind(id)
            .bind(state)
            .bind(self.caller.account)
            .bind(reason)
            .bind(left_out)
            .execute(&mut ***self)
            .await?;
        let approved = state == "approved";
        let freed: Vec<Uuid> = sqlx::query_scalar(
            "UPDATE storage.records SET publication_id=NULL \
             WHERE publication_id=$1 AND (NOT $2 OR id=ANY($3)) RETURNING id",
        )
        .bind(id)
        .bind(approved)
        .bind(left_out)
        .fetch_all(&mut ***self)
        .await?;
        self.stop_waiting(&freed).await?;
        if approved {
            sqlx::query("UPDATE storage.records SET published_at=transaction_timestamp() WHERE publication_id=$1")
                .bind(id)
                .execute(&mut ***self)
                .await?;
        }
        Ok(())
    }
    /// Write a decision of the caller to the log.
    async fn log(
        &mut self,
        action: &str,
        request: Option<(Uuid, Uuid)>,
        records: Option<&[Uuid]>,
        reason: Option<&str>,
    ) -> Result<(), AppError> {
        sqlx::query("INSERT INTO storage.moderation_log(id,action,actor_id,publication_id,record_ids,own_request,reason) VALUES($1,$2,$3,$4,$5,$6,$7)")
            .bind(Uuid::new_v4())
            .bind(action)
            .bind(self.caller.account)
            .bind(request.map(|(id, _)| id))
            .bind(records)
            .bind(request.is_some_and(|(_, owner)| owner == self.caller.account))
            .bind(reason)
            .execute(&mut ***self)
            .await?;
        Ok(())
    }
}
/// A request to make.
struct Request<'a> {
    owner: Uuid,
    note: &'a str,
    /// What its owner chose.
    chosen: &'a [Uuid],
    /// All the records, by increasing ID.
    records: &'a [Uuid],
    digest: &'a str,
    automatic: bool,
}
/// Records that wait for a review.
#[derive(Default)]
struct Waiting {
    records: BTreeSet<Uuid>,
    /// Those that refer to a record of another pending request, even through others.
    later: BTreeSet<Uuid>,
    /// Those that refer to a record that is private, or was withdrawn.
    hopeless: BTreeSet<Uuid>,
}
#[derive(sqlx::FromRow)]
struct Pending {
    owner_id: Uuid,
    state: String,
    digest: String,
    record_ids: Vec<Uuid>,
}

/// For the owners of records.
impl Session {
    /// Everything that would become public, for its owner to check before asking.
    pub async fn preview_publication(&self, input: Selection) -> Result<Value, AppError> {
        let account = self.caller()?.account;
        let mut conn = self.read().await?;
        let selected = conn
            .select(account, &input.records, input.include_solutions)
            .await?;
        Ok(json!({
            "requested": selected.chosen,
            "records": conn.describe(&selected.records).await?,
            "n_records": selected.records.len(),
            "public_references": selected.public,
            "solutions_left_out": selected.left_out,
            "computed_by_the_server": COMPUTED,
            "licence": LICENCE,
            "digest": selected.digest,
        }))
    }
    pub async fn request_publication(&self, input: Submission) -> Result<Value, AppError> {
        if input.licence != LICENCE {
            return Err(bad(format!(
                "licence must be {LICENCE}: published data can be reused by everyone, with credit"
            )));
        }
        if !input.confirms_rights {
            return Err(bad(
                "confirms_rights must be true: you must have the right to publish these data",
            ));
        }
        let note = input.note.trim();
        if note.chars().count() > MAX_TEXT || note.contains('\0') {
            return Err(bad(format!("a note has at most {MAX_TEXT} characters")));
        }
        let mut tx = self.submit().await?;
        let account = tx.caller.account;
        let (pending, recent): (i64, i64) = sqlx::query_as(
            "SELECT count(*) FILTER (WHERE state='pending'),\
             count(*) FILTER (WHERE created_at>now()-interval '1 day') FROM publications WHERE NOT automatic",
        )
        .fetch_one(&mut **tx)
        .await?;
        if pending >= MAX_PENDING || recent >= MAX_DAILY {
            return Err(AppError::Conflict(format!(
                "an account has at most {MAX_PENDING} pending requests, and sends at most \
                 {MAX_DAILY} in a day: a request can cover many records"
            )));
        }
        let selected = tx
            .select(account, &input.records, input.include_solutions)
            .await?;
        if selected.digest != input.digest {
            return Err(AppError::Conflict(
                "these records are not those of the preview any more: preview them again".into(),
            ));
        }
        let id = tx
            .submit(Request {
                owner: account,
                note,
                chosen: &selected.chosen,
                records: &selected.records,
                digest: &selected.digest,
                automatic: false,
            })
            .await?;
        let request = tx.publication(id).await?;
        tx.commit().await?;
        Ok(request)
    }
    /// Keep private some records that wait for a review, with those that refer to them.
    pub async fn keep_private(&self, input: Choice) -> Result<Value, AppError> {
        let mut ids = input.records;
        ids.sort();
        ids.dedup();
        if !(1..=MAX_CHOSEN).contains(&ids.len()) {
            return Err(bad(format!("choose 1 to {MAX_CHOSEN} records")));
        }
        let mut tx = self.write().await?;
        let account = tx.caller.account;
        let known = tx.states(account, &ids).await?;
        if let Some(id) = ids.iter().find(|id| known.iter().all(|k| k.0 != **id)) {
            return Err(bad(format!("unknown record {id}")));
        }
        for (id, _, state, request) in known {
            if state == "public" {
                return Err(AppError::Conflict(format!("{id} is already public")));
            }
            if let Some(request) = request {
                return Err(already_requested(id, request));
            }
        }
        let changed = tx.stop_waiting(&ids).await?;
        tx.commit().await?;
        Ok(json!({"kept_private": changed}))
    }
    /// Requests that the caller can see, newest first: their own, or all for a moderator.
    pub async fn publications(&self, q: PublicationQuery) -> Result<Value, AppError> {
        let limit = page_limit(q.limit)?;
        let mut b = QueryBuilder::<Postgres>::new(format!(
            "SELECT {PUBLICATION} FROM publications p WHERE TRUE"
        ));
        if let Some(state) = q.state {
            if !["pending", "approved", "rejected", "withdrawn"].contains(&state.as_str()) {
                return Err(bad("unknown state"));
            }
            b.push(" AND state=").push_bind(state);
        }
        if let Some(cursor) = q.cursor {
            cursor.push(&mut b, "");
        }
        b.push(" ORDER BY created_at DESC,id DESC LIMIT ")
            .push_bind(limit + 1);
        let mut conn = self.read().await?;
        let items = b.build_query_scalar().fetch_all(&mut *conn).await?;
        Ok(page(items, limit))
    }
    pub async fn publication(&self, id: Uuid) -> Result<Value, AppError> {
        self.read().await?.publication(id).await
    }
    /// Take back a pending request. Its records are private again, and can be submitted again.
    pub async fn withdraw_request(&self, id: Uuid) -> Result<Value, AppError> {
        let mut tx = self.write().await?;
        // Only the caller's own requests: the others do not exist for them.
        tx.publication(id).await?;
        let request = tx.pending(id).await?;
        tx.decide(id, "withdrawn", None, &[]).await?;
        tx.log("cancel", Some((id, request.owner_id)), None, None)
            .await?;
        let request = tx.publication(id).await?;
        tx.commit().await?;
        Ok(request)
    }
}

/// For moderators. The routes only let them in, and their sessions only see public records and
/// those of the request that they review.
impl Session {
    async fn owner_of(&self, request: Uuid) -> Result<Uuid, AppError> {
        sqlx::query_scalar("SELECT owner_id FROM publications WHERE id=$1")
            .bind(request)
            .fetch_optional(&mut *self.read().await?)
            .await?
            .ok_or(AppError::NotFound)
    }
    /// Make a request with what each account uploaded for everyone, unless its last one still
    /// waits for a decision. Returns the new requests.
    pub async fn collect_uploads(&self) -> Result<Value, AppError> {
        let owners: Vec<Uuid> = sqlx::query_scalar(
            "SELECT a.id FROM storage.accounts a WHERE a.active \
             AND EXISTS(SELECT 1 FROM storage.records r WHERE r.owner_id=a.id AND r.waiting) \
             AND NOT EXISTS(SELECT 1 FROM storage.publications p WHERE p.owner_id=a.id AND p.automatic AND p.state='pending') \
             ORDER BY a.id LIMIT $1",
        )
        .bind(MAX_COLLECTED)
        .fetch_all(&mut *self.read().await?)
        .await?;
        let mut requests = Vec::new();
        for owner in owners {
            let mut tx = self.moderate(&[owner]).await?;
            // Another moderator can have done it in the meantime.
            let waits: bool = sqlx::query_scalar(
                "SELECT NOT EXISTS(SELECT 1 FROM storage.publications WHERE owner_id=$1 AND automatic AND state='pending')",
            )
            .bind(owner)
            .fetch_one(&mut **tx)
            .await?;
            if waits {
                requests.extend(tx.collect(owner).await?);
            }
            tx.commit().await?;
        }
        Ok(json!({"requests": requests}))
    }
    /// Publish the records of a request, exactly as they were reviewed, but those left out.
    pub async fn approve(&self, id: Uuid, input: Approval) -> Result<Value, AppError> {
        let why = input.reason.as_deref().map(reason).transpose()?;
        let owner = self.owner_of(id).await?;
        let mut tx = self.moderate(&[owner]).await?;
        let request = tx.pending(id).await?;
        if input.digest != request.digest {
            return Err(AppError::Conflict(
                "the digest is not that of this request: review it again".into(),
            ));
        }
        let active: bool = sqlx::query_scalar("SELECT active FROM storage.accounts WHERE id=$1")
            .bind(owner)
            .fetch_one(&mut **tx)
            .await?;
        if !active {
            return Err(AppError::Conflict(
                "the account of the contributor is disabled".into(),
            ));
        }
        let unknown = |id: &&Uuid| request.record_ids.binary_search(id).is_err();
        if let Some(id) = input.leave_out.iter().find(unknown) {
            return Err(bad(format!("{id} is not part of this request")));
        }
        if !input.leave_out.is_empty() && why.is_none() {
            return Err(bad("give a reason for what is left out"));
        }
        let left_out = (tx.with_dependents(&input.leave_out, &request.record_ids)).await?;
        let mut kept = request.record_ids;
        kept.retain(|id| left_out.binary_search(id).is_err());
        if kept.is_empty() {
            return Err(bad(
                "nothing is left, because the other records refer to these: reject this request",
            ));
        }
        let outside = tx.public_references(&kept).await?;
        let known = tx.states(owner, &outside).await?;
        if let Some(gone) = outside.iter().find(|id| known.iter().all(|k| k.0 != **id)) {
            let mut users = tx.with_dependents(&[*gone], &kept).await?;
            users.retain(|id| id != gone);
            return Err(AppError::Conflict(format!(
                "{gone} was withdrawn since. Leave out what refers to it, or reject this request: \
                 {}",
                names(&users)
            )));
        }
        tx.decide(id, "approved", why, &left_out).await?;
        tx.log("approve", Some((id, owner)), None, why).await?;
        let request = tx.publication(id).await?;
        tx.commit().await?;
        Ok(request)
    }
    pub async fn reject(&self, id: Uuid, input: Rejection) -> Result<Value, AppError> {
        let why = reason(&input.reason)?;
        let owner = self.owner_of(id).await?;
        let mut tx = self.moderate(&[owner]).await?;
        tx.pending(id).await?;
        tx.decide(id, "rejected", Some(why), &[]).await?;
        tx.log("reject", Some((id, owner)), None, Some(why)).await?;
        let request = tx.publication(id).await?;
        tx.commit().await?;
        Ok(request)
    }
    /// Remove public records from what everyone can read. Their content stays in the database.
    pub async fn withdraw_records(&self, input: Withdrawal) -> Result<Value, AppError> {
        let why = reason(&input.reason)?;
        if !(1..=MAX_CHOSEN).contains(&input.records.len()) {
            return Err(bad(format!("choose 1 to {MAX_CHOSEN} records")));
        }
        let mut ids = input.records;
        ids.sort();
        ids.dedup();
        let mut tx = self.moderate(&[]).await?;
        let public: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM records WHERE id=ANY($1) AND published_at IS NOT NULL",
        )
        .bind(&ids)
        .fetch_all(&mut **tx)
        .await?;
        if let Some(id) = ids.iter().find(|id| !public.contains(id)) {
            return Err(bad(format!("{id} is not a public record")));
        }
        // Private records that refer to these are not mentioned: moderators cannot know them.
        let dependents: Vec<Uuid> = sqlx::query_scalar(
            "WITH users AS MATERIALIZED (SELECT DISTINCT source FROM storage.links \
             WHERE target=ANY($1) AND source<>ALL($1)) \
             SELECT r.id FROM users JOIN records r ON r.id=users.source \
             WHERE r.published_at IS NOT NULL ORDER BY r.id LIMIT 1001",
        )
        .bind(&ids)
        .fetch_all(&mut **tx)
        .await?;
        if !dependents.is_empty() && !input.leave_dependents {
            return Err(AppError::Conflict(format!(
                "public records refer to these: {}. Withdraw them as well, or set \
                 leave_dependents: they will stay public, and refer to an ID that answers 410",
                names(&dependents)
            )));
        }
        let restored: Vec<Uuid> = sqlx::query_scalar(
            "SELECT DISTINCT c.supersedes_id FROM collections c JOIN records r ON r.id=c.supersedes_id \
             WHERE c.id=ANY($1) AND r.id<>ALL($1) AND NOT EXISTS(SELECT 1 FROM collections o \
             WHERE o.supersedes_id=c.supersedes_id AND o.id<>ALL($1))",
        )
        .bind(&ids)
        .fetch_all(&mut **tx)
        .await?;
        sqlx::query("UPDATE storage.records SET withdrawn_at=transaction_timestamp(),withdrawal_reason=$2 WHERE id=ANY($1)")
            .bind(&ids)
            .bind(why)
            .execute(&mut **tx)
            .await?;
        tx.log("withdraw", None, Some(&ids), Some(why)).await?;
        let references = tx.public_references(&ids).await?;
        let public: Vec<Uuid> =
            sqlx::query_scalar("SELECT id FROM records WHERE id=ANY($1) ORDER BY id")
                .bind(&references)
                .fetch_all(&mut **tx)
                .await?;
        tx.commit().await?;
        Ok(json!({
            "withdrawn": ids,
            "dependents": dependents,
            "references_still_public": public,
            "current_again": restored,
        }))
    }
    /// Decisions, newest first.
    pub async fn moderation_log(&self, q: PageQuery) -> Result<Value, AppError> {
        let limit = page_limit(q.limit)?;
        let mut b =
            QueryBuilder::<Postgres>::new("SELECT to_jsonb(l) FROM moderation_log l WHERE TRUE");
        if let Some(cursor) = q.cursor {
            cursor.push(&mut b, "");
        }
        b.push(" ORDER BY created_at DESC,id DESC LIMIT ")
            .push_bind(limit + 1);
        let mut conn = self.read().await?;
        let items = b.build_query_scalar().fetch_all(&mut *conn).await?;
        Ok(page(items, limit))
    }
}
