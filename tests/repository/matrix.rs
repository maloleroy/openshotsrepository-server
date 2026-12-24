//! Who can do what: every route, for every kind of caller, on a record in every state.
//!
//! `cases` has no default. A new route fails this test until someone decides who can use it.
use crate::common::*;
use axum::http::Method;
use osr_server::{
    AppState,
    access::{Database, Role},
    routes,
    routes::{Access, Route},
};
use serde_json::json;
use sqlx::PgPool;
use std::{collections::BTreeSet, sync::Arc};
use uuid::Uuid;

/// How a record came to be what it is.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum State {
    Private,
    Public,
    /// Public, then withdrawn by a moderator.
    Retracted,
    /// Stored before accounts existed.
    Unowned,
}
const STATES: [State; 4] = [
    State::Private,
    State::Public,
    State::Retracted,
    State::Unowned,
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Caller {
    Anonymous,
    WrongKey,
    RevokedKey,
    ExpiredKey,
    Disabled,
    Other,
    Moderator,
    /// Last, because it can delete the record.
    Owner,
}
use Caller::*;
const CALLERS: [Caller; 8] = [
    Anonymous, WrongKey, RevokedKey, ExpiredKey, Disabled, Other, Moderator, Owner,
];
impl Caller {
    fn has_valid_key(self) -> bool {
        [Other, Moderator, Owner].contains(&self)
    }
}

/// THE decision: who can read a record.
fn can_read(caller: Caller, state: State) -> bool {
    match state {
        State::Private => caller == Owner,
        State::Public => caller == Anonymous || caller.has_valid_key(),
        State::Retracted | State::Unowned => false,
    }
}

/// What a request does with the record of the test.
#[derive(Clone, Copy, Debug)]
enum Use {
    /// Nothing: the answer cannot depend on it.
    None,
    /// List the records of the caller, or what is in progress.
    ListOwn(&'static str),
    /// List what the caller can read.
    List(&'static str),
    Read,
    /// Read or continue the upload, which only its owner ever sees.
    Upload,
    /// Store something that refers to it.
    Refer,
    /// Correct it, which only its owner can.
    Correct,
    Delete,
    /// Take shots from it.
    Sample,
    /// Store the same bytes: only an account that has them already is told so.
    StoreAgain,
}
struct Case {
    path: String,
    body: Body,
    does: Use,
}
fn plain(path: impl Into<String>, does: Use) -> Case {
    Case {
        path: path.into(),
        body: Body::Empty,
        does,
    }
}
fn send(path: impl Into<String>, body: serde_json::Value, does: Use) -> Case {
    Case {
        path: path.into(),
        body: Body::Json(body),
        does,
    }
}

/// Requests that use the records of `b`. Whatever else they need comes from `mine`, which belongs
/// to the caller.
fn cases(route: &Route, b: &Bundle, mine: &Bundle) -> Vec<Case> {
    let id = |kind: &str| b.id(kind);
    let kinds = [
        "sources",
        "problems",
        "solutions",
        "circuits",
        "calibrations",
        "executions",
    ];
    let counts = |fields: serde_json::Value| {
        let mut input = json!({"n_qubits":2,"backend":b.name,"counts":{"00":1}});
        input
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        input
    };
    let name = &b.name;
    match (route.method.as_str(), route.path.as_str()) {
        ("GET", "/health" | "/account" | "/keys") => vec![plain(&route.path, Use::None)],
        ("POST", "/keys") => vec![send("/keys", json!({"label":"new"}), Use::None)],
        ("DELETE", "/keys/{id}") => vec![], // see `keys_belong_to_their_account`
        ("GET", "/records") => vec![
            plain("/records?limit=1000", Use::ListOwn("collections")),
            plain("/records?kind=artifacts&limit=1000", Use::ListOwn("form")),
        ],
        ("GET", "/records/{id}") => {
            let records = b.records().into_iter();
            records
                .map(|id| plain(format!("/records/{id}"), Use::Read))
                .collect()
        }
        ("DELETE", "/records/{id}") => {
            vec![plain(
                format!("/records/{}", id("collections")),
                Use::Delete,
            )]
        }
        ("POST", "/artifacts") => vec![Case {
            path: "/artifacts?format=text&media_type=text/plain".into(),
            body: Body::Bytes(format!("file {name}").into()),
            does: Use::StoreAgain,
        }],
        ("GET", "/artifacts/{id}") => vec![
            plain(format!("/artifacts/{}", id("artifacts")), Use::Read),
            plain(format!("/artifacts/{}", id("form")), Use::Read),
            plain(format!("/artifacts/{}", id("file")), Use::Read),
        ],
        ("GET", "/collections") => {
            let filters = [
                "limit=1000".into(),
                format!("backend={name}"),
                format!("circuit_hash={}", b.circuit_hash),
                format!("physical_hash={}", b.form_hash),
                format!("problem_id={}", id("problems")),
                format!("execution_id={}", id("executions")),
                format!("circuit_id={}", id("circuits")),
                format!("calibration_id={}", id("calibrations")),
            ];
            let list = |filter| plain(format!("/collections?{filter}"), Use::List("collections"));
            filters.into_iter().map(list).collect()
        }
        ("POST", "/collections") => vec![
            send(
                "/collections",
                counts(json!({"backend":"device","circuit_hash":b.circuit_hash})),
                Use::None,
            ),
            send(
                "/collections",
                counts(json!({"problem_id":id("problems")})),
                Use::Refer,
            ),
            send(
                "/collections",
                counts(json!({"calibration_id":id("calibrations")})),
                Use::Refer,
            ),
            send(
                "/collections",
                counts(json!({"circuit_id":id("circuits"),"circuit_hash":b.circuit_hash})),
                Use::Refer,
            ),
            send(
                "/collections",
                counts(
                    json!({"circuit_id":id("circuits"),"circuit_hash":b.circuit_hash,
                    "execution_id":id("executions"),"calibration_id":id("calibrations")}),
                ),
                Use::Refer,
            ),
            send(
                "/collections",
                counts(json!({"sources":[{"source_id":id("sources")}]})),
                Use::Refer,
            ),
            send(
                "/collections",
                counts(json!({"parents":[id("parent")]})),
                Use::Refer,
            ),
            send(
                "/collections",
                counts(json!({"supersedes_id":id("parent")})),
                Use::Correct,
            ),
        ],
        ("GET", "/collections/{id}") => {
            vec![plain(
                format!("/collections/{}", id("collections")),
                Use::Read,
            )]
        }
        ("GET", "/collections/{id}/chunks/{index}") => vec![plain(
            format!("/collections/{}/chunks/0", id("collections")),
            Use::Read,
        )],
        ("GET", "/uploads") => vec![plain("/uploads", Use::ListOwn("upload"))],
        ("POST", "/uploads") => vec![send(
            "/uploads",
            // Only checked when the upload is completed.
            json!({"n_qubits":2,"backend":"device","problem_id":id("problems")}),
            Use::None,
        )],
        ("GET", "/uploads/{id}") => vec![plain(format!("/uploads/{}", id("upload")), Use::Upload)],
        ("PUT", "/uploads/{id}/chunks/{index}") => vec![Case {
            path: format!("/uploads/{}/chunks/0", id("upload")),
            body: Body::Bytes(block()),
            does: Use::Upload,
        }],
        ("DELETE", "/uploads/{id}") => {
            vec![plain(format!("/uploads/{}", id("upload")), Use::Upload)]
        }
        ("POST", "/uploads/{id}/finalize") => vec![plain(
            format!("/uploads/{}/finalize?expected_chunks=9", id("upload")),
            Use::Upload,
        )],
        ("POST", "/cache/sample") => vec![send(
            "/cache/sample",
            json!({"backend":name,"circuit_hash":b.circuit_hash,"n_qubits":2,"shots":5,
                "sampler_options":options()}),
            Use::Sample,
        )],
        ("GET", "/shots") => vec![plain(
            format!("/shots?backend={name}"),
            Use::List("collections"),
        )],
        ("POST", "/shots") => vec![send(
            "/shots",
            json!({"n_qubits":2,"backend":"device","counts":{"00":1},"circuit_hash":b.circuit_hash}),
            Use::None,
        )],
        ("GET", "/shots/{id}") => vec![plain(format!("/shots/{}", id("collections")), Use::Read)],
        ("GET", "/problems/{id}/equivalents") => vec![plain(
            format!("/problems/{}/equivalents", id("problems")),
            Use::Read,
        )],
        ("GET", "/{resource}") => {
            let mut cases: Vec<_> = kinds
                .iter()
                .map(|kind| plain(format!("/{kind}?limit=1000"), Use::List(kind)))
                .collect();
            for (kind, filter) in [
                ("solutions", format!("problem_id={}", id("problems"))),
                ("circuits", format!("circuit_hash={}", b.circuit_hash)),
                ("circuits", format!("physical_hash={}", b.form_hash)),
                ("circuits", format!("problem_id={}", id("problems"))),
                ("problems", format!("canonical_hash={}", b.canonical_hash)),
                ("calibrations", format!("backend={name}")),
                ("executions", format!("backend={name}")),
            ] {
                cases.push(plain(format!("/{kind}?{filter}"), Use::List(kind)));
            }
            cases
        }
        ("POST", "/{resource}") => {
            let circuit = |print: &Bundle, fields: serde_json::Value| {
                let mut input = json!({"circuit_hash":print.circuit_hash,"n_qubits":2,"n_clbits":2,
                    "fingerprint_scheme":"qasm3-sha256-v1","data":{"bound":true},
                    "fingerprint_artifact_id":print.id("artifacts")});
                let input_fields = input.as_object_mut().unwrap();
                input_fields.extend(fields.as_object().unwrap().clone());
                input
            };
            vec![
                send("/calibrations", json!({"backend":"device"}), Use::None),
                send(
                    "/sources",
                    json!({"uri":"x","sha256":b.circuit_hash,"artifact_id":id("artifacts")}),
                    Use::Refer,
                ),
                send(
                    "/solutions",
                    json!({"problem_id":id("problems"),"state":"000","status":"optimal"}),
                    Use::Refer,
                ),
                send("/circuits", circuit(b, json!({})), Use::Refer),
                send(
                    "/circuits",
                    circuit(mine, json!({"problem_id":id("problems")})),
                    Use::Refer,
                ),
                send(
                    "/circuits",
                    circuit(
                        mine,
                        json!({"physical":{"scheme":"osr-physical-v1","hash":b.form_hash,
                            "artifact_id":id("form"),"outputs":[null,null]}}),
                    ),
                    Use::Refer,
                ),
                send(
                    "/executions",
                    json!({"backend":name,"circuit_id":id("circuits")}),
                    Use::Refer,
                ),
                send(
                    "/executions",
                    json!({"backend":name,"calibration_id":id("calibrations")}),
                    Use::Refer,
                ),
            ]
        }
        ("GET", "/{resource}/{id}") => kinds
            .iter()
            .map(|kind| plain(format!("/{kind}/{}", id(kind)), Use::Read))
            .collect(),
        (method, path) => panic!("decide who can use {method} {path}"),
    }
}

/// Status of a request, and whether it shows the record.
fn expected(route: &Route, does: Use, caller: Caller, state: State) -> (u16, bool) {
    if caller != Anonymous && !caller.has_valid_key() {
        return (401, false);
    }
    if route.access == Access::Account && caller == Anonymous {
        return (401, false);
    }
    let readable = can_read(caller, state);
    let public = [State::Public, State::Retracted].contains(&state);
    // What only its owner may know, whatever the state.
    let owned = caller == Owner && state != State::Unowned;
    let unreadable = if state == State::Retracted { 410 } else { 404 };
    let success = if route.method == Method::PUT || route.path == "/uploads/{id}" {
        204
    } else {
        200
    };
    match does {
        Use::None => (200, false),
        Use::StoreAgain => (200, owned && readable),
        Use::List(_) => (200, readable),
        Use::ListOwn("upload") => (200, owned),
        Use::ListOwn(_) => (200, owned && readable),
        Use::Sample => (200, readable),
        Use::Read if readable => (200, true),
        Use::Read => (unreadable, false),
        Use::Upload if !owned => (404, false),
        Use::Upload if route.method == Method::GET => (200, true),
        // Completing it needs all the records that it refers to.
        Use::Upload if route.path.ends_with("finalize") => match state {
            State::Retracted => (400, true),
            _ => (409, true),
        },
        Use::Upload => (success, true),
        Use::Refer if readable => (200, true),
        Use::Refer => (400, false),
        Use::Correct if readable && owned => (200, true),
        Use::Correct if readable => (403, true),
        Use::Correct => (400, false),
        Use::Delete if readable && public => (409, true),
        Use::Delete if readable => (200, true),
        Use::Delete => (unreadable, false),
    }
}

struct World {
    http: Http,
    /// One account of each kind, with its key.
    keys: Vec<(Caller, String)>,
    /// What each account with a valid key can use in its requests.
    mine: Vec<(Caller, Bundle)>,
}
impl World {
    async fn new(pool: &PgPool, db: &Database) -> Self {
        let http = Http::new(db);
        let mut keys = Vec::new();
        let mut mine = Vec::new();
        for caller in CALLERS {
            let role = match caller {
                Moderator => Role::Moderator,
                _ => Role::User,
            };
            let user = account(db, &format!("{caller:?}"), role).await;
            let id = user.key[41..73].parse::<Uuid>().unwrap();
            match caller {
                RevokedKey => db.revoke_key(id).await.unwrap(),
                Disabled => db.set_active(user.id, false).await.unwrap(),
                ExpiredKey => {
                    sqlx::query("UPDATE storage.api_keys SET expires_at=now() WHERE id=$1")
                        .bind(id)
                        .execute(pool)
                        .await
                        .unwrap();
                }
                _ => {}
            }
            let key = match caller {
                // Everything is right but the secret.
                WrongKey => format!("{}{}", &user.key[..74], "0".repeat(64)),
                _ => user.key,
            };
            if caller.has_valid_key() {
                mine.push((
                    caller,
                    bundle(&http, &key, &format!("own-{caller:?}")).await,
                ));
            }
            keys.push((caller, key));
        }
        Self { http, keys, mine }
    }
    fn key(&self, caller: Caller) -> Option<&str> {
        let known = self.keys.iter().find(|(kind, _)| *kind == caller);
        known
            .filter(|_| caller != Anonymous)
            .map(|(_, key)| key.as_str())
    }
    /// New records of the owner, in the given state.
    async fn bundle(&self, pool: &PgPool, state: State, name: &str) -> Bundle {
        let records = bundle(&self.http, self.key(Owner).unwrap(), name).await;
        set_state(pool, &records, state).await;
        records
    }
}
async fn set_state(pool: &PgPool, records: &Bundle, state: State) {
    let change = match state {
        State::Private => return,
        State::Public => "UPDATE storage.records SET published_at=now() WHERE id=ANY($1)",
        State::Retracted => {
            "UPDATE storage.records SET published_at=now(),withdrawn_at=now(),withdrawal_reason='wrong' WHERE id=ANY($1)"
        }
        State::Unowned => "UPDATE storage.records SET owner_id=NULL WHERE id=ANY($1)",
    };
    let ids: Vec<Uuid> = records.ids.values().map(|id| id.parse().unwrap()).collect();
    let mut tx = pool.begin().await.unwrap();
    // No account can lose a record: this imitates what the migration found.
    if state == State::Unowned {
        let before = "SET LOCAL session_replication_role=replica";
        sqlx::query(before).execute(&mut *tx).await.unwrap();
        sqlx::query("UPDATE storage.uploads SET owner_id=NULL WHERE id=ANY($1)")
            .bind(&ids)
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    sqlx::query(change)
        .bind(&ids)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}
/// Records that were never stored, but look like those of `like`.
fn ghost(like: &Bundle) -> Bundle {
    let ids = like.ids.keys();
    let hash = || format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    Bundle {
        name: like.name.replace("target", "nobody"),
        ids: ids
            .map(|kind| (*kind, Uuid::new_v4().to_string()))
            .collect(),
        circuit_hash: hash(),
        form_hash: hash(),
        canonical_hash: hash(),
    }
}

#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn every_route_has_the_access_that_was_decided(pool: PgPool) {
    let db = Database::new(pool.clone());
    let world = World::new(&pool, &db).await;
    let routes = routes(AppState { db: Arc::new(db) });
    let mut failures = Vec::new();
    let mut requests = 0;
    for state in STATES {
        // Reading and referring do not change a record, so these share one.
        let shared = world
            .bundle(&pool, state, &format!("target-{state:?}"))
            .await;
        for route in &routes {
            for caller in CALLERS {
                let destroys = route.method == Method::DELETE && caller.has_valid_key();
                let target = match destroys {
                    true => {
                        let name =
                            format!("target-{state:?}-{caller:?}-{}", Uuid::new_v4().simple());
                        world.bundle(&pool, state, &name).await
                    }
                    false => shared.clone(),
                };
                let ghost = ghost(&target);
                let own = world.mine.iter().find(|(kind, _)| *kind == caller);
                let own = own.map_or(&shared, |(_, own)| own);
                let real = cases(route, &target, own);
                for (case, unknown) in real.into_iter().zip(cases(route, &ghost, own)) {
                    requests += 1;
                    let key = world.key(caller);
                    let method = route.method.as_str();
                    let answer = world.http.send(key, method, &case.path, case.body).await;
                    let (status, shows) = expected(route, case.does, caller, state);
                    let mut wrong = Vec::new();
                    if answer.status != status {
                        wrong.push(format!("expected {status}"));
                    }
                    if !shows {
                        if !matches!(case.does, Use::None) && answer.text.contains(&target.name) {
                            wrong.push("shows its content".into());
                        }
                        // Then nothing distinguishes it from a record that does not exist.
                        let unknown = world
                            .http
                            .send(key, method, &unknown.path, unknown.body)
                            .await;
                        let (real, unknown) =
                            (anonymised(&answer, &target), anonymised(&unknown, &ghost));
                        if status != 410 && real != unknown {
                            wrong.push(format!("differs from {unknown:?}"));
                        }
                    }
                    match case.does {
                        Use::List(kind) | Use::ListOwn(kind)
                            if status == 200 && answer.text.contains(target.id(kind)) != shows =>
                        {
                            wrong.push(format!("list should show it: {shows}"));
                        }
                        Use::Sample if status == 200 => {
                            let shots = answer.json()["available_shots"] == json!(10);
                            let hit = answer.json()["hit"] == json!(true);
                            if (hit, hit || shots) != (shows, shows) {
                                wrong.push(format!("should be sampled: {shows}"));
                            }
                        }
                        _ => {}
                    }
                    if !wrong.is_empty() {
                        failures.push(format!(
                            "{method} {} as {caller:?} on {state:?}: {} but got {answer:?}",
                            case.path,
                            wrong.join(", ")
                        ));
                    }
                }
            }
        }
    }
    println!("{requests} requests, {} failures", failures.len());
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(requests > 2000);
}
/// An answer without what the caller sent, nor the ID and dates of what it creates.
fn anonymised(answer: &Answer, sent: &Bundle) -> Answer {
    let mut texts: Vec<&str> = sent.ids.values().map(String::as_str).collect();
    texts.extend([&*sent.name, &sent.circuit_hash, &sent.form_hash]);
    texts.push(&sent.canonical_hash);
    let mut answer = answer.clone().without(&texts);
    if answer.status == 200 && answer.text.starts_with('{') {
        let mut value = answer.json();
        if value["items"].is_null() {
            forget(&mut value);
        }
        answer.text = value.to_string();
    }
    answer
        .headers
        .retain(|(name, _)| !["content-length", "x-content-sha256"].contains(&name.as_str()));
    answer
}
fn forget(value: &mut serde_json::Value) {
    for field in [
        "id",
        "created_at",
        "timestamp",
        "key",
        "sha256",
        "used_bytes",
    ] {
        if !value[field].is_null() {
            value[field] = json!("...");
        }
    }
}

/// The router cannot have a route that the list does not have.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn no_route_escapes_the_list(pool: PgPool) {
    let db = Database::new(pool);
    let http = Http::new(&db);
    let routes = routes(AppState { db: Arc::new(db) });
    let known: BTreeSet<_> = routes
        .iter()
        .map(|r| (r.method.as_str(), &r.path))
        .collect();
    assert_eq!(known.len(), routes.len());
    // The source has no other way to add one.
    for (file, text) in sources() {
        let adds = [".route(", ".nest(", ".merge(", ".fallback(", "_service("];
        if file != "routes.rs" {
            assert!(!adds.iter().any(|call| text.contains(call)), "{file}");
        }
    }
    for path in ["/", "/admin", "/collections/x/y/z", "/records/a/b"] {
        let answer = http.send(None, "POST", path, Body::Empty).await;
        assert!(
            [401, 404, 405].contains(&answer.status),
            "{path} {answer:?}"
        );
    }
}
