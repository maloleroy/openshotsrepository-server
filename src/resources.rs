//! The table and column allowlists are static; user input never becomes an SQL identifier.
use crate::{
    access::{Audience, Scoped, Session},
    binary::{BitString, sha},
    circuits::{self, PhysicalForm},
    db::{page, page_limit},
    equivalence::REQUEST_TIME_LIMIT,
    error::{AppError, bad},
    models::valid_hash,
    objective::Objective,
    problems,
};
use serde_json::{Value, json};
use uuid::Uuid;
fn fields(name: &str) -> Result<&'static [&'static str], AppError> {
    Ok(match name {
        "sources" => &["uri", "sha256", "artifact_id", "data"],
        "problems" => &["kind", "n_variables", "data"],
        "solutions" => &["problem_id", "state", "status", "objective", "data"],
        "circuits" => &[
            "circuit_hash",
            "fingerprint_scheme",
            "fingerprint_artifact_id",
            "n_qubits",
            "n_clbits",
            "problem_id",
            "qaoa_p",
            "data",
        ],
        "calibrations" => &["backend", "measured_at", "data"],
        "executions" => &[
            "backend",
            "circuit_id",
            "calibration_id",
            "job_id",
            "executed_at",
            "data",
        ],
        _ => return Err(AppError::NotFound),
    })
}
/// Public form of a row `r`.
fn projection(name: &str) -> String {
    match name {
        "problems" => problems::projection(),
        "circuits" => circuits::projection(),
        _ => "to_jsonb(r)".into(),
    }
}
impl Scoped {
    pub(crate) async fn resource(&mut self, name: &str, id: Uuid) -> Result<Value, AppError> {
        fields(name)?;
        let found: Option<Value> = sqlx::query_scalar(&format!(
            "SELECT {} FROM {name} r WHERE id=$1",
            projection(name)
        ))
        .bind(id)
        .fetch_optional(&mut **self)
        .await?;
        match found {
            Some(resource) => Ok(resource),
            None => Err(self.absent(name, id).await),
        }
    }
    /// The resource that an account already created with an idempotency key, if any.
    async fn replay(
        &mut self,
        account: Uuid,
        name: &str,
        key: &str,
        request_hash: &str,
        objective: Option<&Objective>,
    ) -> Result<Option<Uuid>, AppError> {
        let Some((id, stored_hash)) = self.retry_of(account, name, key).await? else {
            return Ok(None);
        };
        let mut same = stored_hash.as_deref() == Some(request_hash);
        // Request hashes only see 64-bit numbers.
        if let Some(Objective::Quadratic {
            exact,
            explicit: true,
            ..
        }) = objective
        {
            let stored: Option<bool> = sqlx::query_scalar(
                "SELECT data->'quadratic_objective'=$2::text::jsonb->'quadratic_objective' FROM problems WHERE id=$1",
            )
            .bind(id)
            .bind(exact)
            .fetch_optional(&mut **self)
            .await?;
            same = same && stored.unwrap_or(true);
        }
        if !same {
            return Err(AppError::Conflict(
                "idempotency key reused with different resource, or another value of private"
                    .into(),
            ));
        }
        Ok(Some(id))
    }
    async fn artifact(&mut self, id: Uuid) -> Result<Value, AppError> {
        let sql = format!("SELECT {ARTIFACT} FROM artifacts a WHERE id=$1");
        Ok(sqlx::query_scalar(&sql)
            .bind(id)
            .fetch_one(&mut **self)
            .await?)
    }
    async fn artifact_info(&mut self, id: Uuid) -> Result<Option<(String, String)>, AppError> {
        Ok(
            sqlx::query_as("SELECT sha256,format FROM artifacts WHERE id=$1")
                .bind(id)
                .fetch_optional(&mut **self)
                .await?,
        )
    }
}
impl Session {
    pub async fn create_resource(
        &self,
        name: &str,
        value: Value,
        key: Option<String>,
        audience: Audience,
    ) -> Result<Value, AppError> {
        let text = value.to_string();
        self.create_resource_from_text(name, value, &text, key, audience)
            .await
    }
    /// `text` is the JSON that `value` was parsed from. It keeps the exact numbers of objectives,
    /// which `value` rounds to 64 bits.
    pub async fn create_resource_from_text(
        &self,
        name: &str,
        mut value: Value,
        text: &str,
        key: Option<String>,
        audience: Audience,
    ) -> Result<Value, AppError> {
        let columns = fields(name)?;
        let data = value
            .as_object_mut()
            .ok_or_else(|| bad("expected JSON object"))?;
        // Derived from the circuit, so it does not count as different content in a retry.
        let physical = match name {
            "circuits" => data.remove("physical").unwrap_or_default(),
            _ => Value::Null,
        };
        if data.keys().any(|k| !columns.contains(&k.as_str())) {
            return Err(bad("unknown resource field"));
        }
        data.entry("data").or_insert(json!({}));
        if !data["data"].is_object() {
            return Err(bad("data must be an object"));
        }
        let request_hash = audience.request_hash(&serde_json::to_vec(&value)?);
        let account = self.caller()?.account;
        let mut conn = self.read().await?;
        match name {
            "sources" => {
                if !valid_hash(value["sha256"].as_str().unwrap_or(""))
                    || value["uri"].as_str().is_none_or(str::is_empty)
                {
                    return Err(bad("source requires URI and SHA256"));
                }
                if let Some(id) = value["artifact_id"].as_str() {
                    let artifact = conn.artifact_info(parse_uuid(id)?).await?;
                    if artifact.as_ref().map(|a| a.0.as_str()) != value["sha256"].as_str() {
                        return Err(bad("source artifact checksum differs"));
                    }
                }
            }
            "problems" => {
                if value["kind"].as_str().is_none_or(str::is_empty) {
                    return Err(bad("problem kind required"));
                }
                let n = value["n_variables"]
                    .as_i64()
                    .ok_or_else(|| bad("integer n_variables required"))?;
                if !(1..=256).contains(&n) {
                    return Err(bad("n_variables must be 1..256"));
                }
                if let Some(edges) = value["data"]["edges"].as_array() {
                    for e in edges {
                        let edge = e
                            .as_array()
                            .ok_or_else(|| bad("edge must be [u,v,weight]"))?;
                        if edge.len() != 3
                            || edge[..2]
                                .iter()
                                .any(|x| x.as_i64().is_none_or(|i| i < 0 || i >= n))
                            || edge[2].as_f64().is_none()
                        {
                            return Err(bad("invalid weighted edge"));
                        }
                    }
                }
            }
            "solutions" => {
                let pid = parse_uuid(value["problem_id"].as_str().unwrap_or(""))?;
                let n: Option<i32> =
                    sqlx::query_scalar("SELECT n_variables FROM problems WHERE id=$1")
                        .bind(pid)
                        .fetch_optional(&mut *conn)
                        .await?;
                let state = BitString::parse(
                    value["state"]
                        .as_str()
                        .ok_or_else(|| bad("solution state required"))?,
                    n.ok_or_else(|| bad("unknown problem"))? as u16,
                )?;
                value["state"] = json!(format!(
                    "\\x{}",
                    state
                        .bytes()
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<String>()
                ));
            }
            "circuits" => {
                let id = parse_uuid(value["fingerprint_artifact_id"].as_str().unwrap_or(""))?;
                let (sha256, format) = conn
                    .artifact_info(id)
                    .await?
                    .ok_or_else(|| bad("unknown fingerprint_artifact_id"))?;
                if value["circuit_hash"].as_str() != Some(sha256.as_str()) {
                    return Err(bad("circuit hash must match fingerprint artifact"));
                }
                let scheme = value["fingerprint_scheme"].as_str().unwrap_or("");
                if !["qasm3-sha256-v1", "artifact-sha256-v1"].contains(&scheme)
                    || (scheme == "qasm3-sha256-v1" && format != "qasm3")
                {
                    return Err(bad("unsupported fingerprint scheme or artifact format"));
                }
                if value["data"]["bound"] != true {
                    return Err(bad("store bound circuits; set data.bound=true"));
                }
            }
            "calibrations" => {
                if value["backend"].as_str().is_none_or(str::is_empty) {
                    return Err(bad("calibration requires backend"));
                }
            }
            "executions" => {
                if let Some(id) = value["calibration_id"].as_str() {
                    let backend: Option<String> =
                        sqlx::query_scalar("SELECT backend FROM calibrations WHERE id=$1")
                            .bind(parse_uuid(id)?)
                            .fetch_optional(&mut *conn)
                            .await?;
                    if backend.as_deref() != value["backend"].as_str() {
                        return Err(bad("execution/calibration backend mismatch"));
                    }
                }
            }
            _ => {}
        }
        let physical = PhysicalForm::read(physical, &value)?;
        let mut objective = None;
        if name == "problems" {
            objective = Some(self.objective(&value, text).await?);
            // Answer retries before spending time on the analysis; checked again before storing.
            if let Some(key) = &key {
                let id = conn
                    .replay(account, name, key, &request_hash, objective.as_ref())
                    .await?;
                if let Some(id) = id {
                    return conn.resource(name, id).await;
                }
            }
        }
        // Do not hold a connection during the analysis.
        drop(conn);
        let exact = match &objective {
            Some(Objective::Quadratic { exact, .. }) => exact.clone(),
            _ => "{}".into(),
        };
        let analysis = match objective.clone() {
            Some(objective) => Some(
                self.db
                    .analyser
                    .analyse(objective, Some(REQUEST_TIME_LIMIT))
                    .await,
            ),
            None => None,
        };
        let mut tx = self.write().await?;
        if let Some(key) = &key {
            let id = tx
                .replay(account, name, key, &request_hash, objective.as_ref())
                .await?;
            if let Some(id) = id {
                if let Some(physical) = &physical {
                    physical.attach(&mut tx, id).await?;
                }
                let resource = tx.resource(name, id).await?;
                tx.commit().await?;
                return Ok(resource);
            }
        }
        let id = Uuid::new_v4();
        let retry = key.as_deref().map(|key| (key, request_hash.as_str()));
        tx.register(name, id, text.len(), retry, audience).await?;
        let sql = format!(
            "INSERT INTO storage.{name}(id,{}) SELECT $1,{} FROM jsonb_populate_record(NULL::storage.{name},$2) r",
            columns.join(","),
            columns
                .iter()
                .map(|c| match *c {
                    "data" => "r.data||$3::text::jsonb".into(),
                    c => format!("r.{c}"),
                })
                .collect::<Vec<_>>()
                .join(",")
        );
        sqlx::query(&sql)
            .bind(id)
            .bind(value)
            .bind(exact)
            .execute(&mut **tx)
            .await?;
        if let Some(analysis) = analysis {
            problems::insert(&mut tx, id, analysis).await?;
        }
        if let Some(physical) = &physical {
            physical.attach(&mut tx, id).await?;
        }
        let resource = tx.resource(name, id).await?;
        tx.commit().await?;
        Ok(resource)
    }
    pub async fn resource(&self, name: &str, id: Uuid) -> Result<Value, AppError> {
        self.read().await?.resource(name, id).await
    }
    pub async fn resources(
        &self,
        name: &str,
        q: crate::models::ResourceQuery,
    ) -> Result<Value, AppError> {
        let columns = fields(name)?;
        let limit = page_limit(q.limit)?;
        let mut b = sqlx::QueryBuilder::<sqlx::Postgres>::new(format!(
            "SELECT {} FROM {name} r WHERE TRUE",
            projection(name)
        ));
        macro_rules! filter {
            ($field:ident) => {
                if let Some(value) = q.$field {
                    if !columns.contains(&stringify!($field)) {
                        return Err(bad(concat!(
                            "unsupported resource filter: ",
                            stringify!($field)
                        )));
                    }
                    b.push(concat!(" AND ", stringify!($field), " = "))
                        .push_bind(value);
                }
            };
        }
        filter!(problem_id);
        filter!(status);
        filter!(backend);
        filter!(kind);
        filter!(circuit_hash);
        filter!(n_variables);
        filter!(qaoa_p);
        if let Some(hash) = q.canonical_hash {
            if name != "problems" {
                return Err(bad("unsupported resource filter: canonical_hash"));
            }
            if !valid_hash(&hash) {
                return Err(bad("canonical_hash must be lowercase SHA256"));
            }
            b.push(" AND id IN (SELECT problem_id FROM problem_equivalence WHERE canonical_hash=")
                .push_bind(hash)
                .push(")");
        }
        if let Some(hash) = q.physical_hash {
            if name != "circuits" {
                return Err(bad("unsupported resource filter: physical_hash"));
            }
            if !valid_hash(&hash) {
                return Err(bad("physical_hash must be lowercase SHA256"));
            }
            b.push(format!(" AND id {}", circuits::WITH_HASH))
                .push_bind(hash)
                .push(")");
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
    /// Store bytes, or find the copy that this account already has. A private copy starts to wait
    /// for a review if the bytes are now for everyone. Nothing is said about the copies of other
    /// accounts: each one has its own.
    pub async fn artifact(
        &self,
        format: &str,
        media_type: &str,
        bytes: &[u8],
        audience: Audience,
    ) -> Result<Value, AppError> {
        if format.is_empty() || format.len() > 128 {
            return Err(bad("artifact format required (max 128 characters)"));
        }
        // It is sent back as a header.
        if media_type.len() > 256 || !media_type.bytes().all(|b| (b' '..=b'~').contains(&b)) {
            return Err(bad("media_type has at most 256 characters, all ASCII"));
        }
        let hash = sha(bytes);
        let mut tx = self.write().await?;
        let known: Option<Value> = sqlx::query_scalar(&format!(
            "SELECT {ARTIFACT} FROM artifacts a JOIN records r ON r.id=a.id \
             WHERE a.sha256=$1 AND r.owner_id=$2 ORDER BY r.created_at,r.id LIMIT 1"
        ))
        .bind(&hash)
        .bind(tx.caller.account)
        .fetch_optional(&mut **tx)
        .await?;
        if let Some(known) = known {
            if known["format"] != format || known["media_type"] != media_type {
                return Err(AppError::Conflict(
                    "you already stored these bytes with a different format or media type".into(),
                ));
            }
            if audience == Audience::Owner || known["access"]["state"] != "private" {
                return Ok(known);
            }
            let id: Uuid = serde_json::from_value(known["id"].clone())?;
            sqlx::query("UPDATE storage.records SET waiting=TRUE WHERE id=$1")
                .bind(id)
                .execute(&mut **tx)
                .await?;
            let artifact = tx.artifact(id).await?;
            tx.commit().await?;
            return Ok(artifact);
        }
        tx.reserve(bytes.len()).await?;
        let id = Uuid::new_v4();
        tx.register("artifacts", id, bytes.len(), None, audience)
            .await?;
        sqlx::query("INSERT INTO storage.artifacts(id,sha256,format,media_type,content,size) VALUES($1,$2,$3,$4,$5,$6)")
            .bind(id)
            .bind(&hash)
            .bind(format)
            .bind(media_type)
            .bind(bytes)
            .bind(bytes.len() as i64)
            .execute(&mut **tx)
            .await?;
        let artifact = tx.artifact(id).await?;
        tx.commit().await?;
        Ok(artifact)
    }
    /// Content, checksum and media type of an artifact.
    pub async fn artifact_content(&self, id: Uuid) -> Result<(Vec<u8>, String, String), AppError> {
        let mut conn = self.read().await?;
        let found: Option<(Vec<u8>, String, String)> =
            sqlx::query_as("SELECT content,sha256,media_type FROM artifacts WHERE id=$1")
                .bind(id)
                .fetch_optional(&mut *conn)
                .await?;
        let Some(artifact) = found else {
            return Err(conn.absent("artifacts", id).await);
        };
        if sha(&artifact.0) != artifact.1 {
            return Err(AppError::Conflict("artifact checksum mismatch".into()));
        }
        Ok(artifact)
    }
}
/// Public form of an artifact `a`, without its content.
const ARTIFACT: &str = "jsonb_build_object('id',a.id,'sha256',a.sha256,'format',a.format,\
    'media_type',a.media_type,'size',a.size,'created_at',a.created_at,'access',a.access)";
fn parse_uuid(s: &str) -> Result<Uuid, AppError> {
    s.parse().map_err(|_| bad("invalid UUID"))
}
