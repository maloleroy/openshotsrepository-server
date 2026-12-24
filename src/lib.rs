pub mod access;
pub mod binary;
mod cache;
mod circuits;
mod db;
pub mod equivalence;
pub mod error;
pub mod keys;
pub mod labelling;
pub mod models;
pub mod objective;
pub mod operator;
mod problems;
pub mod publications;
pub mod records;
mod resources;
pub mod routes;
use crate::{
    access::{Audience, Database, Session},
    binary::{BitString, Value as SampleValue},
    error::{AppError, bad},
    keys::KeyInput,
    models::{CacheInput, CollectionInput, CollectionQuery, PageQuery, ResourceQuery, UploadQuery},
    publications::{
        Approval, Choice, PublicationQuery, Rejection, Selection, Submission, Withdrawal,
    },
    records::{DeleteQuery, RecordQuery},
    routes::{Access, Api, Route},
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, FromRequest, Path, Query, Request, State},
    http::{HeaderMap, Method, StatusCode, header::AUTHORIZATION},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgPool, migrate::Migrator, postgres::PgPoolOptions};
use std::{collections::BTreeMap, sync::Arc};
use tower_http::sensitive_headers::SetSensitiveRequestHeadersLayer;
use uuid::Uuid;
pub static MIGRATIONS: Migrator = sqlx::migrate!("./migrations/postgres");
#[derive(Clone)]
pub struct AppState {
    pub db: Arc<Database>,
}
pub async fn connect(url: &str) -> Result<PgPool, Box<dyn std::error::Error>> {
    let max = std::env::var("OSR_DB_CONNECTIONS")
        .unwrap_or("16".into())
        .parse()?;
    Ok(PgPoolOptions::new()
        .max_connections(max)
        .connect(url)
        .await?)
}
fn api(state: AppState) -> Api {
    use Access::*;
    let (get, post, put, delete) = (Method::GET, Method::POST, Method::PUT, Method::DELETE);
    Api::new(state)
        .on(Anyone, get.clone(), "/", health)
        .on(Anyone, get.clone(), "/health", health)
        .on(Account, get.clone(), "/account", account)
        .on(Account, get.clone(), "/keys", keys)
        .on(Account, post.clone(), "/keys", create_key)
        .on(Account, delete.clone(), "/keys/{id}", revoke_key)
        .on(Account, get.clone(), "/records", records)
        .on(Anyone, get.clone(), "/records/{id}", record)
        .on(Account, delete.clone(), "/records/{id}", delete_record)
        .on(Account, post.clone(), "/artifacts", artifact)
        .on(Anyone, get.clone(), "/artifacts/{id}", get_artifact)
        .on(Anyone, get.clone(), "/collections", list)
        .on(Account, post.clone(), "/collections", create_collection)
        .on(Anyone, get.clone(), "/collections/{id}", collection)
        .on(
            Anyone,
            get.clone(),
            "/collections/{id}/chunks/{index}",
            chunk,
        )
        .on(Account, get.clone(), "/uploads", uploads)
        .on(Account, post.clone(), "/uploads", start)
        .on(Account, get.clone(), "/uploads/{id}", upload)
        .on(Account, delete, "/uploads/{id}", abandon_upload)
        .on(Account, put, "/uploads/{id}/chunks/{index}", put_chunk)
        .on(Account, post.clone(), "/uploads/{id}/finalize", finalize)
        .on(Anyone, post.clone(), "/cache/sample", sample)
        .on(Anyone, get.clone(), "/shots", list_shots)
        .on(Account, post.clone(), "/shots", create_shot)
        .on(Anyone, get.clone(), "/shots/{id}", shot)
        .on(
            Anyone,
            get.clone(),
            "/problems/{id}/equivalents",
            equivalents,
        )
        .on(Account, get.clone(), "/publications", publications)
        .on(Account, post.clone(), "/publications", publish)
        .on(
            Account,
            post.clone(),
            "/publications/keep-private",
            keep_private,
        )
        .on(Account, post.clone(), "/publications/preview", preview)
        .on(Account, get.clone(), "/publications/{id}", publication)
        .on(
            Account,
            post.clone(),
            "/publications/{id}/withdraw",
            withdraw_request,
        )
        .on(Moderator, get.clone(), "/moderation/log", moderation_log)
        .on(
            Moderator,
            post.clone(),
            "/moderation/withdrawals",
            withdraw_records,
        )
        .on(Moderator, get.clone(), "/moderation/requests", publications)
        .on(
            Moderator,
            post.clone(),
            "/moderation/requests",
            collect_uploads,
        )
        .on(Moderator, get.clone(), &reviewed(""), reviewed_request)
        .on(Moderator, post.clone(), &reviewed("/approve"), approve)
        .on(Moderator, post.clone(), &reviewed("/reject"), reject)
        .on(
            Moderator,
            get.clone(),
            &reviewed("/content/records/{id}"),
            record,
        )
        .on(
            Moderator,
            get.clone(),
            &reviewed("/content/artifacts/{id}"),
            get_artifact,
        )
        .on(
            Moderator,
            get.clone(),
            &reviewed("/content/collections/{id}"),
            collection,
        )
        .on(
            Moderator,
            get.clone(),
            &reviewed("/content/collections/{id}/chunks/{index}"),
            chunk,
        )
        .on(
            Moderator,
            get.clone(),
            &reviewed("/content/{resource}/{id}"),
            resource_get,
        )
        .on(Anyone, get.clone(), "/{resource}", resource_list)
        .on(Account, post, "/{resource}", resource_create)
        .on(Anyone, get, "/{resource}/{id}", resource_get)
}
/// Path about a request that a moderator reviews.
fn reviewed(rest: &str) -> String {
    format!("/moderation/requests/{{request}}{rest}")
}
/// Every route, with who can use it.
pub fn routes(state: AppState) -> Vec<Route> {
    api(state).routes
}
pub fn create_router(state: AppState) -> Router {
    api(state.clone())
        .router
        .layer(DefaultBodyLimit::max(64 * 1024 * 1024))
        .layer(tower_http::cors::CorsLayer::permissive())
        .layer(tower_http::trace::TraceLayer::new_for_http())
        .layer(SetSensitiveRequestHeadersLayer::new([AUTHORIZATION]))
        .with_state(state)
}
/// The ID of a path. Other parameters of the path are left to the routes.
#[derive(Deserialize)]
struct Id {
    id: Uuid,
}
#[derive(Deserialize)]
struct Chunk {
    id: Uuid,
    index: i32,
}
#[derive(Deserialize)]
struct Reviewed {
    request: Uuid,
}
#[derive(Deserialize)]
struct Resource {
    resource: String,
}
#[derive(Deserialize)]
struct ResourceId {
    resource: String,
    id: Uuid,
}
async fn health(State(s): State<AppState>) -> Response {
    match s.db.is_ready().await {
        true => (
            StatusCode::OK,
            Json(json!({"status":"ok","version":env!("CARGO_PKG_VERSION")})),
        )
            .into_response(),
        false => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"status":"unavailable"})),
        )
            .into_response(),
    }
}
async fn account(s: Session) -> Result<Json<Value>, AppError> {
    Ok(Json(s.account().await?))
}
async fn keys(s: Session) -> Result<Json<Value>, AppError> {
    Ok(Json(s.keys().await?))
}
async fn create_key(s: Session, Json(v): Json<KeyInput>) -> Result<Json<Value>, AppError> {
    Ok(Json(s.create_key(v).await?))
}
async fn revoke_key(s: Session, Path(Id { id }): Path<Id>) -> Result<StatusCode, AppError> {
    s.revoke_key(id).await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn records(s: Session, Query(q): Query<RecordQuery>) -> Result<Json<Value>, AppError> {
    Ok(Json(s.records(q).await?))
}
async fn record(s: Session, Path(Id { id }): Path<Id>) -> Result<Json<Value>, AppError> {
    Ok(Json(s.record(id).await?))
}
async fn delete_record(
    s: Session,
    Path(Id { id }): Path<Id>,
    Query(q): Query<DeleteQuery>,
) -> Result<Json<Value>, AppError> {
    Ok(Json(s.delete_record(id, q).await?))
}
async fn uploads(s: Session, Query(q): Query<PageQuery>) -> Result<Json<Value>, AppError> {
    Ok(Json(s.uploads(q).await?))
}
async fn abandon_upload(s: Session, Path(Id { id }): Path<Id>) -> Result<StatusCode, AppError> {
    s.abandon_upload(id).await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn preview(s: Session, Json(v): Json<Selection>) -> Result<Json<Value>, AppError> {
    Ok(Json(s.preview_publication(v).await?))
}
async fn publish(s: Session, Json(v): Json<Submission>) -> Result<Json<Value>, AppError> {
    Ok(Json(s.request_publication(v).await?))
}
async fn keep_private(s: Session, Json(v): Json<Choice>) -> Result<Json<Value>, AppError> {
    Ok(Json(s.keep_private(v).await?))
}
async fn collect_uploads(s: Session) -> Result<Json<Value>, AppError> {
    Ok(Json(s.collect_uploads().await?))
}
async fn publications(
    s: Session,
    Query(q): Query<PublicationQuery>,
) -> Result<Json<Value>, AppError> {
    Ok(Json(s.publications(q).await?))
}
async fn publication(s: Session, Path(Id { id }): Path<Id>) -> Result<Json<Value>, AppError> {
    Ok(Json(s.publication(id).await?))
}
async fn withdraw_request(s: Session, Path(Id { id }): Path<Id>) -> Result<Json<Value>, AppError> {
    Ok(Json(s.withdraw_request(id).await?))
}
async fn reviewed_request(
    s: Session,
    Path(Reviewed { request }): Path<Reviewed>,
) -> Result<Json<Value>, AppError> {
    Ok(Json(s.publication(request).await?))
}
async fn approve(
    s: Session,
    Path(Reviewed { request }): Path<Reviewed>,
    Json(v): Json<Approval>,
) -> Result<Json<Value>, AppError> {
    Ok(Json(s.approve(request, v).await?))
}
async fn reject(
    s: Session,
    Path(Reviewed { request }): Path<Reviewed>,
    Json(v): Json<Rejection>,
) -> Result<Json<Value>, AppError> {
    Ok(Json(s.reject(request, v).await?))
}
async fn withdraw_records(s: Session, Json(v): Json<Withdrawal>) -> Result<Json<Value>, AppError> {
    Ok(Json(s.withdraw_records(v).await?))
}
async fn moderation_log(s: Session, Query(q): Query<PageQuery>) -> Result<Json<Value>, AppError> {
    Ok(Json(s.moderation_log(q).await?))
}
fn idempotency_key(headers: &HeaderMap) -> Result<Option<String>, AppError> {
    let key = headers
        .get("Idempotency-Key")
        .map(|v| {
            v.to_str()
                .map(str::to_owned)
                .map_err(|_| bad("invalid idempotency key"))
        })
        .transpose()?;
    if key.as_ref().is_some_and(|s| s.is_empty() || s.len() > 512) {
        return Err(bad("idempotency key must be 1..512 characters"));
    }
    Ok(key)
}
async fn start(
    s: Session,
    h: HeaderMap,
    Query(q): Query<UploadQuery>,
    Json(v): Json<CollectionInput>,
) -> Result<Json<Value>, AppError> {
    Ok(Json(s.start(v, idempotency_key(&h)?, q.audience()).await?))
}
async fn upload(s: Session, Path(Id { id }): Path<Id>) -> Result<Json<Value>, AppError> {
    Ok(Json(s.upload(id).await?))
}
async fn put_chunk(
    s: Session,
    Path(Chunk { id, index }): Path<Chunk>,
    body: Bytes,
) -> Result<StatusCode, AppError> {
    s.put_chunk(id, index, &body).await?;
    Ok(StatusCode::NO_CONTENT)
}
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FinalizeQuery {
    expected_chunks: Option<i32>,
}
async fn finalize(
    s: Session,
    Path(Id { id }): Path<Id>,
    Query(q): Query<FinalizeQuery>,
) -> Result<Json<Value>, AppError> {
    Ok(Json(s.finalize(id, q.expected_chunks).await?))
}
async fn collection(s: Session, Path(Id { id }): Path<Id>) -> Result<Json<Value>, AppError> {
    Ok(Json(s.collection(id).await?))
}
async fn list(s: Session, Query(q): Query<CollectionQuery>) -> Result<Json<Value>, AppError> {
    Ok(Json(s.list(q).await?))
}
fn binary_response(bytes: Vec<u8>, hash: String) -> Response {
    (
        [
            ("Content-Type", "application/vnd.osr.osb1".to_owned()),
            ("X-Content-SHA256", hash),
        ],
        bytes,
    )
        .into_response()
}
async fn chunk(s: Session, Path(Chunk { id, index }): Path<Chunk>) -> Result<Response, AppError> {
    let (bytes, hash) = s.chunk(id, index).await?;
    Ok(binary_response(bytes, hash))
}
async fn sample(s: Session, Json(v): Json<CacheInput>) -> Result<Json<Value>, AppError> {
    Ok(Json(s.sample(v).await?))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArtifactQuery {
    format: String,
    #[serde(default = "default_media")]
    media_type: String,
    #[serde(default)]
    private: bool,
}
fn default_media() -> String {
    "application/octet-stream".into()
}
async fn artifact(
    s: Session,
    Query(q): Query<ArtifactQuery>,
    bytes: Bytes,
) -> Result<Json<Value>, AppError> {
    let upload = UploadQuery { private: q.private };
    Ok(Json(
        s.artifact(&q.format, &q.media_type, &bytes, upload.audience())
            .await?,
    ))
}
async fn get_artifact(s: Session, Path(Id { id }): Path<Id>) -> Result<Response, AppError> {
    let (bytes, hash, media_type) = s.artifact_content(id).await?;
    Ok((
        [("Content-Type", media_type), ("X-Content-SHA256", hash)],
        bytes,
    )
        .into_response())
}
/// A JSON body with its text, because `Value` rounds numbers to 64 bits. Rejects the same requests
/// as `Json`, with the same responses.
struct JsonText(Value, Bytes);
impl<S: Send + Sync> FromRequest<S> for JsonText {
    type Rejection = Response;
    async fn from_request(request: Request, state: &S) -> Result<Self, Response> {
        let (parts, body) = request.into_parts();
        let request = Request::from_parts(parts.clone(), body);
        let bytes = Bytes::from_request(request, state)
            .await
            .map_err(IntoResponse::into_response)?;
        let Json(value) =
            Json::from_request(Request::from_parts(parts, bytes.clone().into()), state)
                .await
                .map_err(IntoResponse::into_response)?;
        Ok(Self(value, bytes))
    }
}
async fn resource_create(
    s: Session,
    Path(Resource { resource }): Path<Resource>,
    Query(q): Query<UploadQuery>,
    h: HeaderMap,
    JsonText(v, bytes): JsonText,
) -> Result<Json<Value>, AppError> {
    let text = std::str::from_utf8(&bytes).map_err(|_| bad("JSON must be UTF-8"))?;
    Ok(Json(
        s.create_resource_from_text(&resource, v, text, idempotency_key(&h)?, q.audience())
            .await?,
    ))
}
async fn equivalents(
    s: Session,
    Path(Id { id }): Path<Id>,
    Query(q): Query<PageQuery>,
) -> Result<Json<Value>, AppError> {
    Ok(Json(s.equivalents(id, q).await?))
}
async fn resource_get(
    s: Session,
    Path(ResourceId { resource, id }): Path<ResourceId>,
) -> Result<Json<Value>, AppError> {
    Ok(Json(s.resource(&resource, id).await?))
}
async fn resource_list(
    s: Session,
    Path(Resource { resource }): Path<Resource>,
    Query(q): Query<ResourceQuery>,
) -> Result<Json<Value>, AppError> {
    Ok(Json(s.resources(&resource, q).await?))
}
async fn create_collection(
    s: Session,
    Query(q): Query<UploadQuery>,
    h: HeaderMap,
    Json(v): Json<Value>,
) -> Result<Json<Value>, AppError> {
    Ok(Json(
        store_collection(&s, v, idempotency_key(&h)?, q.audience()).await?,
    ))
}
/// Store a collection whose values are in the JSON.
async fn store_collection(
    s: &Session,
    mut v: Value,
    key: Option<String>,
    audience: Audience,
) -> Result<Value, AppError> {
    let counts = v
        .as_object_mut()
        .ok_or_else(|| bad("expected JSON object"))?
        .remove("counts");
    let weights = v.as_object_mut().unwrap().remove("weights");
    let input: CollectionInput = serde_json::from_value(v)?;
    input.validate()?;
    let weighted = !input.counts();
    if counts.is_some() == weights.is_some() || weighted != weights.is_some() {
        return Err(bad(
            "supply exactly one counts or weights matching result_kind",
        ));
    }
    let values = counts.or(weights).unwrap();
    let values = values
        .as_object()
        .ok_or_else(|| bad("counts/weights must be an object"))?;
    if values.len() > 100_000 {
        return Err(AppError::TooLarge(
            "use binary chunk uploads for large collections".into(),
        ));
    }
    let mut entries = BTreeMap::new();
    for (k, v) in values {
        let state = BitString::parse(
            k,
            input
                .n_qubits
                .try_into()
                .map_err(|_| bad("invalid width"))?,
        )?;
        let value = if weighted {
            SampleValue::Weight(v.as_f64().ok_or_else(|| bad("numeric weights required"))?)
        } else {
            SampleValue::Count(
                v.as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or_else(|| bad("counts must fit u32"))?,
            )
        };
        entries.insert(state, value);
    }
    if entries.is_empty() {
        return Err(bad("empty collection"));
    }
    let entries: Vec<_> = entries.into_iter().collect();
    let chunks: Vec<_> = entries
        .chunks(binary::MAX_ENTRIES)
        .map(|chunk| binary::encode(input.n_qubits as u16, chunk))
        .collect();
    s.store(input, &chunks, key, audience).await
}
async fn materialize(s: &Session, id: Uuid) -> Result<Value, AppError> {
    let meta = s.collection(id).await?;
    if !meta["result_kind"].as_str().unwrap().ends_with("_counts") {
        return Err(bad("use collection API for weighted results"));
    }
    if meta["entries"].as_u64().unwrap() > 100_000 {
        return Err(AppError::TooLarge(
            "use collection chunks for large results".into(),
        ));
    }
    let mut counts = BTreeMap::new();
    for i in 0..meta["chunks"].as_i64().unwrap() {
        let (bytes, _) = s.chunk(id, i as i32).await?;
        let b = binary::decode(&bytes)?;
        for (state, value) in b.entries {
            if let SampleValue::Count(n) = value {
                counts.insert(state.string(b.width), n);
            }
        }
    }
    Ok(
        json!({"id":id,"counts":counts,"backend":meta["backend"],"n_qubits":meta["n_qubits"],"circuit_hash":meta["circuit_hash"],"timestamp":meta["created_at"],"tags":meta["metadata"],"result_kind":meta["result_kind"],"executed_at":meta["executed_at"],"access":meta["access"]}),
    )
}
async fn shot(s: Session, Path(Id { id }): Path<Id>) -> Result<Json<Value>, AppError> {
    Ok(Json(materialize(&s, id).await?))
}
async fn list_shots(s: Session, Query(q): Query<CollectionQuery>) -> Result<Json<Value>, AppError> {
    let page = s.list(q).await?;
    let mut values = Vec::new();
    let mut budget = 0u64;
    for meta in page["items"].as_array().unwrap() {
        if !meta["result_kind"].as_str().unwrap().ends_with("_counts") {
            continue;
        }
        budget += meta["entries"].as_u64().unwrap();
        if budget > 100_000 {
            return Err(AppError::TooLarge(
                "use paginated collections and chunks".into(),
            ));
        }
        values.push(materialize(&s, meta["id"].as_str().unwrap().parse().unwrap()).await?);
    }
    Ok(Json(json!(values)))
}
async fn create_shot(
    s: Session,
    Query(q): Query<UploadQuery>,
    h: HeaderMap,
    Json(mut v): Json<Value>,
) -> Result<Json<Value>, AppError> {
    let tags = v
        .as_object_mut()
        .ok_or_else(|| bad("expected object"))?
        .remove("tags")
        .unwrap_or(json!({}));
    v["metadata"] = tags;
    v["result_kind"] = json!("hardware_counts");
    v["circuit_association"] = json!("confirmed");
    let meta = store_collection(&s, v, idempotency_key(&h)?, q.audience()).await?;
    Ok(Json(
        materialize(&s, meta["id"].as_str().unwrap().parse().unwrap()).await?,
    ))
}
