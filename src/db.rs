//! Collections and their uploads.
use crate::{
    access::{Audience, RECORD_BYTES, Scoped, Session, Writer},
    binary::{self, BitString, Value as SampleValue},
    circuits,
    error::{AppError, bad},
    models::*,
};
use serde_json::{Value, json};
use sqlx::{Postgres, QueryBuilder, Row};
use uuid::Uuid;
/// One page of a list, from the `limit + 1` first records of the rest.
pub(crate) fn page(mut items: Vec<Value>, limit: i64) -> Value {
    let more = items.len() > limit as usize;
    items.truncate(limit as usize);
    let next = items.last().filter(|_| more).and_then(Cursor::after);
    json!({"items":items,"next_cursor":next.map(|cursor| cursor.to_string())})
}
pub(crate) fn page_limit(limit: Option<i64>) -> Result<i64, AppError> {
    let limit = limit.unwrap_or(100);
    if !(1..=1000).contains(&limit) {
        return Err(bad("limit must be 1..1000"));
    }
    Ok(limit)
}
impl Scoped {
    pub(crate) async fn collection(&mut self, id: Uuid) -> Result<Value, AppError> {
        let found: Option<Value> = sqlx::query_scalar("SELECT to_jsonb(c) || jsonb_build_object('sources',COALESCE((SELECT jsonb_agg(jsonb_build_object('source_id',source_id,'locator',locator)) FROM collection_sources WHERE collection_id=c.id),'[]'::jsonb),'parents',COALESCE((SELECT jsonb_agg(parent_id) FROM collection_parents WHERE collection_id=c.id),'[]'::jsonb)) FROM collections c WHERE id=$1")
            .bind(id)
            .fetch_optional(&mut **self)
            .await?;
        match found {
            Some(collection) => Ok(collection),
            None => Err(self.absent("collections", id).await),
        }
    }
    pub(crate) async fn chunk(
        &mut self,
        id: Uuid,
        index: i32,
    ) -> Result<(Vec<u8>, String), AppError> {
        let row = sqlx::query(
            "SELECT payload,sha256 FROM collection_chunks WHERE collection_id=$1 AND chunk_index=$2",
        )
        .bind(id)
        .bind(index)
        .fetch_optional(&mut **self)
        .await?;
        let Some(row) = row else {
            return Err(self.absent("collections", id).await);
        };
        let bytes: Vec<u8> = row.get("payload");
        let hash: String = row.get("sha256");
        if binary::sha(&bytes) != hash {
            return Err(AppError::Conflict("stored chunk checksum mismatch".into()));
        }
        Ok((bytes, hash))
    }
}
impl Writer {
    pub(crate) async fn start(
        &mut self,
        input: &CollectionInput,
        key: Option<&str>,
        audience: Audience,
    ) -> Result<Value, AppError> {
        input.validate()?;
        let data = serde_json::to_value(input)?;
        let text = serde_json::to_vec(&data)?;
        let hash = audience.request_hash(&text);
        if let Some(key) = key {
            let row = sqlx::query(
                "SELECT id,request_hash,completed FROM uploads WHERE idempotency_key=$1",
            )
            .bind(key)
            .fetch_optional(&mut ***self)
            .await?;
            if let Some(row) = row {
                if row.get::<String, _>("request_hash") != hash {
                    return Err(AppError::Conflict(
                        "idempotency key reused with different metadata, or another value of private"
                            .into(),
                    ));
                }
                return Ok(
                    json!({"id":row.get::<Uuid,_>("id"),"completed":row.get::<bool,_>("completed")}),
                );
            }
        }
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO storage.uploads(id,owner_id,metadata,idempotency_key,request_hash,bytes,private) VALUES($1,$2,$3,$4,$5,$6,$7)",
        )
        .bind(id)
        .bind(self.caller.account)
        .bind(data)
        .bind(key)
        .bind(hash)
        .bind(RECORD_BYTES + text.len() as i64)
        .bind(audience == Audience::Owner)
        .execute(&mut ***self)
        .await?;
        Ok(json!({"id":id,"completed":false}))
    }
    pub(crate) async fn put_chunk(
        &mut self,
        id: Uuid,
        index: i32,
        bytes: &[u8],
        block: &binary::Block,
    ) -> Result<(), AppError> {
        if index < 0 {
            return Err(bad("negative chunk index"));
        }
        let hash = binary::sha(bytes);
        let upload = sqlx::query("SELECT metadata,completed FROM uploads WHERE id=$1")
            .bind(id)
            .fetch_optional(&mut ***self)
            .await?
            .ok_or(AppError::NotFound)?;
        let input: CollectionInput = serde_json::from_value(upload.get("metadata"))?;
        if block.width as i32 != input.n_qubits || block.weighted == input.counts() {
            return Err(bad("chunk width or encoding differs from upload"));
        }
        if input.result_kind != "quasi_probabilities"
            && block
                .entries
                .iter()
                .any(|(_, v)| matches!(v,SampleValue::Weight(x) if *x<0.))
        {
            return Err(bad("negative weights only allowed for quasi_probabilities"));
        }
        if let Some(old) = sqlx::query_scalar::<_, String>(
            "SELECT sha256 FROM upload_chunks WHERE upload_id=$1 AND chunk_index=$2",
        )
        .bind(id)
        .bind(index)
        .fetch_optional(&mut ***self)
        .await?
        {
            return if old == hash {
                Ok(())
            } else {
                Err(AppError::Conflict(
                    "chunk already exists with different content".into(),
                ))
            };
        }
        if upload.get::<bool, _>("completed") {
            let old: Option<String> = sqlx::query_scalar(
                "SELECT sha256 FROM collection_chunks WHERE collection_id=$1 AND chunk_index=$2",
            )
            .bind(id)
            .bind(index)
            .fetch_optional(&mut ***self)
            .await?;
            if old.as_deref() == Some(hash.as_str()) {
                return Ok(());
            }
            return Err(AppError::Conflict("collection is already complete".into()));
        }
        self.reserve(bytes.len()).await?;
        sqlx::query("INSERT INTO storage.upload_chunks(upload_id,chunk_index,payload,sha256,entries,shots,weight_sum,first_state,last_state) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)").bind(id).bind(index).bind(bytes).bind(hash).bind(block.entries.len() as i32).bind(block.shots).bind(block.weight_sum).bind(block.entries[0].0.bytes()).bind(block.entries.last().unwrap().0.bytes()).execute(&mut ***self).await?;
        Ok(())
    }
    pub(crate) async fn finalize(
        &mut self,
        id: Uuid,
        expected_chunks: Option<i32>,
    ) -> Result<Value, AppError> {
        if expected_chunks.is_some_and(|n| n < 1) {
            return Err(bad("expected_chunks must be positive"));
        }
        let upload = sqlx::query("SELECT metadata,completed,private FROM uploads WHERE id=$1")
            .bind(id)
            .fetch_optional(&mut ***self)
            .await?
            .ok_or(AppError::NotFound)?;
        if upload.get::<bool, _>("completed") {
            let stored = self.collection(id).await?;
            if expected_chunks.is_some_and(|n| stored["chunks"] != n) {
                return Err(AppError::Conflict(
                    "retry has different number of chunks".into(),
                ));
            }
            return Ok(stored);
        }
        let input: CollectionInput = serde_json::from_value(upload.get("metadata"))?;
        input.validate()?;
        // Related records must agree. A missing value may remain unknown, never a fabricated timestamp.
        if let Some(cid) = input.circuit_id {
            let c = sqlx::query(
                "SELECT circuit_hash,n_clbits,problem_id,qaoa_p FROM circuits WHERE id=$1",
            )
            .bind(cid)
            .fetch_optional(&mut ***self)
            .await?
            .ok_or_else(|| bad("unknown circuit_id"))?;
            if input.circuit_hash.as_deref() != Some(c.get::<String, _>("circuit_hash").as_str())
                || input.n_qubits != c.get::<i32, _>("n_clbits")
                || (input.problem_id.is_some() && input.problem_id != c.get("problem_id"))
                || (input.qaoa_p.is_some()
                    && c.get::<Option<i32>, _>("qaoa_p").is_some()
                    && input.qaoa_p != c.get("qaoa_p"))
            {
                return Err(bad("collection differs from referenced circuit"));
            }
        }
        if let Some(eid) = input.execution_id {
            let e = sqlx::query(
                "SELECT backend,circuit_id,calibration_id,executed_at FROM executions WHERE id=$1",
            )
            .bind(eid)
            .fetch_optional(&mut ***self)
            .await?
            .ok_or_else(|| bad("unknown execution_id"))?;
            if input.backend != e.get("backend")
                || input.circuit_id != e.get("circuit_id")
                || input.calibration_id != e.get("calibration_id")
                || input.executed_at != e.get("executed_at")
            {
                return Err(bad("collection differs from referenced execution"));
            }
        }
        if let Some(cid) = input.calibration_id {
            let backend: Option<String> =
                sqlx::query_scalar("SELECT backend FROM calibrations WHERE id=$1")
                    .bind(cid)
                    .fetch_optional(&mut ***self)
                    .await?;
            if backend.is_none() || backend != input.backend {
                return Err(bad("calibration backend differs from collection"));
            }
        }
        if let Some(old) = input.supersedes_id {
            self.check_correction(old).await?;
        }
        let chunks=sqlx::query("SELECT octet_length(payload) AS bytes,chunk_index,entries,shots,weight_sum,first_state,last_state FROM upload_chunks WHERE upload_id=$1 ORDER BY chunk_index").bind(id).fetch_all(&mut ***self).await?;
        if expected_chunks.is_some_and(|n| n as usize != chunks.len()) {
            return Err(AppError::Conflict(
                "upload has different number of chunks".into(),
            ));
        }
        if chunks.is_empty() {
            return Err(bad("cannot store an empty collection"));
        }
        let mut last = None;
        let mut bytes = upload.get::<Value, _>("metadata").to_string().len();
        let mut entries = 0i64;
        let mut shots = 0i64;
        let mut weight = 0f64;
        for (i, c) in chunks.iter().enumerate() {
            if c.get::<i32, _>("chunk_index") != i as i32 {
                return Err(bad("chunk indices must be contiguous from zero"));
            }
            let first = BitString::from_bytes(&c.get::<Vec<u8>, _>("first_state"));
            if last.is_some_and(|v| v >= first) {
                return Err(bad("chunks must have disjoint ascending states"));
            }
            last = Some(BitString::from_bytes(&c.get::<Vec<u8>, _>("last_state")));
            bytes += c.get::<i32, _>("bytes") as usize;
            entries = entries
                .checked_add(c.get::<i32, _>("entries") as i64)
                .ok_or_else(|| bad("entry total overflow"))?;
            shots = shots
                .checked_add(c.get::<Option<i64>, _>("shots").unwrap_or(0))
                .ok_or_else(|| bad("shot total overflow"))?;
            weight += c.get::<Option<f64>, _>("weight_sum").unwrap_or(0.);
        }
        if !weight.is_finite()
            || (["probabilities", "quasi_probabilities"].contains(&input.result_kind.as_str())
                && (weight - 1.).abs() > 1e-9)
        {
            return Err(bad("probability weights must sum to one within 1e-9"));
        }
        // The same bytes are not counted twice.
        sqlx::query("UPDATE storage.uploads SET completed=TRUE WHERE id=$1")
            .bind(id)
            .execute(&mut ***self)
            .await?;
        let audience = match upload.get("private") {
            true => Audience::Owner,
            false => Audience::Everyone,
        };
        self.register("collections", id, bytes, None, audience)
            .await?;
        sqlx::query("INSERT INTO storage.collections(id,result_kind,n_qubits,backend,circuit_hash,circuit_association,circuit_id,problem_id,execution_id,calibration_id,qaoa_p,executed_at,supersedes_id,metadata,entries,shots,weight_sum,chunks,sampler_options) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19)")
            .bind(id)
            .bind(&input.result_kind)
            .bind(input.n_qubits)
            .bind(&input.backend)
            .bind(&input.circuit_hash)
            .bind(&input.circuit_association)
            .bind(input.circuit_id)
            .bind(input.problem_id)
            .bind(input.execution_id)
            .bind(input.calibration_id)
            .bind(input.qaoa_p)
            .bind(input.executed_at)
            .bind(input.supersedes_id)
            .bind(&input.metadata)
            .bind(entries)
            .bind(input.counts().then_some(shots))
            .bind((!input.counts()).then_some(weight))
            .bind(chunks.len() as i32)
            .bind(&input.sampler_options)
            .execute(&mut ***self)
            .await?;
        sqlx::query("INSERT INTO storage.collection_chunks SELECT upload_id,chunk_index,payload,sha256,entries,shots,weight_sum FROM upload_chunks WHERE upload_id=$1").bind(id).execute(&mut ***self).await?;
        for source in &input.sources {
            sqlx::query("INSERT INTO storage.collection_sources VALUES($1,$2,$3)")
                .bind(id)
                .bind(source.source_id)
                .bind(&source.locator)
                .execute(&mut ***self)
                .await?;
        }
        for parent in &input.parents {
            sqlx::query("INSERT INTO storage.collection_parents VALUES($1,$2)")
                .bind(id)
                .bind(parent)
                .execute(&mut ***self)
                .await?;
        }
        // The upload remains, to answer retries, but not a second copy of the payloads.
        sqlx::query("DELETE FROM storage.upload_chunks WHERE upload_id=$1")
            .bind(id)
            .execute(&mut ***self)
            .await?;
        self.collection(id).await
    }
    /// Only its contributor can correct a result: a correction replaces it.
    async fn check_correction(&mut self, old: Uuid) -> Result<(), AppError> {
        let owner: Option<Option<Uuid>> =
            sqlx::query_scalar("SELECT owner_id FROM records WHERE id=$1 AND kind='collections'")
                .bind(old)
                .fetch_optional(&mut ***self)
                .await?;
        match owner {
            None => Err(bad("unknown supersedes_id")),
            Some(owner) if owner == Some(self.caller.account) => Ok(()),
            Some(_) => Err(AppError::Forbidden(
                "only the contributor of a result can correct it".into(),
            )),
        }
    }
    /// Remove an upload that was not completed, with its content.
    pub(crate) async fn abandon(&mut self, id: Uuid) -> Result<(), AppError> {
        let completed: bool = sqlx::query_scalar("SELECT completed FROM uploads WHERE id=$1")
            .bind(id)
            .fetch_optional(&mut ***self)
            .await?
            .ok_or(AppError::NotFound)?;
        if completed {
            return Err(AppError::Conflict(
                "this upload is complete: delete its record instead".into(),
            ));
        }
        sqlx::query("DELETE FROM storage.uploads WHERE id=$1")
            .bind(id)
            .execute(&mut ***self)
            .await?;
        Ok(())
    }
}
impl Session {
    pub async fn collection(&self, id: Uuid) -> Result<Value, AppError> {
        self.read().await?.collection(id).await
    }
    pub async fn chunk(&self, id: Uuid, index: i32) -> Result<(Vec<u8>, String), AppError> {
        self.read().await?.chunk(id, index).await
    }
    pub async fn start(
        &self,
        input: CollectionInput,
        key: Option<String>,
        audience: Audience,
    ) -> Result<Value, AppError> {
        let mut tx = self.write().await?;
        let upload = tx.start(&input, key.as_deref(), audience).await?;
        tx.commit().await?;
        Ok(upload)
    }
    pub async fn put_chunk(&self, id: Uuid, index: i32, bytes: &[u8]) -> Result<(), AppError> {
        let block = binary::decode(bytes)?;
        let mut tx = self.write().await?;
        tx.put_chunk(id, index, bytes, &block).await?;
        tx.commit().await
    }
    /// Turn an upload into a collection. `expected_chunks` guards against leftovers.
    pub async fn finalize(
        &self,
        id: Uuid,
        expected_chunks: Option<i32>,
    ) -> Result<Value, AppError> {
        let mut tx = self.write().await?;
        let collection = tx.finalize(id, expected_chunks).await?;
        tx.commit().await?;
        Ok(collection)
    }
    /// Store a small collection at once. Nothing remains of it after an error.
    pub async fn store(
        &self,
        input: CollectionInput,
        chunks: &[Vec<u8>],
        key: Option<String>,
        audience: Audience,
    ) -> Result<Value, AppError> {
        let mut tx = self.write().await?;
        let upload = tx.start(&input, key.as_deref(), audience).await?;
        let id = serde_json::from_value(upload["id"].clone())?;
        for (index, chunk) in chunks.iter().enumerate() {
            tx.put_chunk(id, index as i32, chunk, &binary::decode(chunk)?)
                .await?;
        }
        let collection = tx.finalize(id, Some(chunks.len() as i32)).await?;
        tx.commit().await?;
        Ok(collection)
    }
    pub async fn abandon_upload(&self, id: Uuid) -> Result<(), AppError> {
        let mut tx = self.write().await?;
        tx.abandon(id).await?;
        tx.commit().await
    }
    /// Uploads of the caller that were not completed, newest first.
    pub async fn uploads(&self, q: PageQuery) -> Result<Value, AppError> {
        self.caller()?;
        let limit = page_limit(q.limit)?;
        let mut b = QueryBuilder::<Postgres>::new(
            "SELECT jsonb_build_object('id',id,'metadata',metadata,'bytes',bytes,'private',private,'created_at',created_at) \
             FROM uploads WHERE NOT completed",
        );
        if let Some(cursor) = q.cursor {
            cursor.push(&mut b, "");
        }
        b.push(" ORDER BY created_at DESC,id DESC LIMIT ")
            .push_bind(limit + 1);
        let mut conn = self.read().await?;
        let items = b.build_query_scalar().fetch_all(&mut *conn).await?;
        Ok(page(items, limit))
    }
    pub async fn upload(&self, id: Uuid) -> Result<Value, AppError> {
        let mut conn = self.read().await?;
        let row = sqlx::query("SELECT metadata,completed,private FROM uploads WHERE id=$1")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or(AppError::NotFound)?;
        if row.get("completed") {
            // It answers like its collection, which can have been withdrawn.
            conn.collection(id).await?;
        }
        let chunks: Vec<Value> = sqlx::query_scalar("SELECT jsonb_build_object('index',chunk_index,'sha256',sha256,'entries',entries,'shots',shots,'weight_sum',weight_sum) FROM (SELECT chunk_index,sha256,entries,shots,weight_sum FROM upload_chunks WHERE upload_id=$1 UNION ALL SELECT chunk_index,sha256,entries,shots,weight_sum FROM collection_chunks WHERE collection_id=$1) blocks ORDER BY chunk_index")
            .bind(id)
            .fetch_all(&mut *conn)
            .await?;
        Ok(
            json!({"id":id,"metadata":row.get::<Value,_>("metadata"),"completed":row.get::<bool,_>("completed"),"private":row.get::<bool,_>("private"),"chunks":chunks}),
        )
    }
    pub async fn list(&self, q: CollectionQuery) -> Result<Value, AppError> {
        let limit = page_limit(q.limit)?;
        let mut b =
            QueryBuilder::<Postgres>::new("SELECT to_jsonb(c) FROM collections c WHERE TRUE");
        if !q.include_superseded {
            b.push(
                " AND NOT EXISTS(SELECT 1 FROM collections newer WHERE newer.supersedes_id=c.id)",
            );
        }
        macro_rules! filter {
            ($field:ident,$column:literal) => {
                if let Some(v) = q.$field {
                    b.push(concat!(" AND ", $column, " = ")).push_bind(v);
                }
            };
        }
        filter!(backend, "backend");
        filter!(circuit_hash, "circuit_hash");
        if let Some(hash) = q.physical_hash {
            if !valid_hash(&hash) {
                return Err(bad("physical_hash must be lowercase SHA256"));
            }
            b.push(format!(" AND circuit_id {}", circuits::WITH_HASH))
                .push_bind(hash)
                .push(")");
        }
        if let Some(options) = q.sampler_options {
            let options: Value = serde_json::from_str(&options)?;
            validate_options(&options)?;
            b.push(" AND sampler_options = ").push_bind(options);
        }
        filter!(n_qubits, "n_qubits");
        if let Some(kind) = q.result_kind {
            if kind == "counts" {
                b.push(" AND result_kind LIKE '%_counts'");
            } else {
                b.push(" AND result_kind = ").push_bind(kind);
            }
        }
        filter!(circuit_association, "circuit_association");
        filter!(problem_id, "problem_id");
        filter!(execution_id, "execution_id");
        filter!(circuit_id, "circuit_id");
        filter!(supersedes_id, "supersedes_id");
        filter!(calibration_id, "calibration_id");
        filter!(qaoa_p, "qaoa_p");
        if let Some(v) = q.executed_after {
            b.push(" AND executed_at >= ").push_bind(v);
        }
        if let Some(v) = q.executed_before {
            b.push(" AND executed_at <= ").push_bind(v);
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
}
