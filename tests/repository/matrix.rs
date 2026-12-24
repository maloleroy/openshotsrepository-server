//! Who can do what: every route, for every kind of caller, on a record in every state.
//!
//! `cases` has no default. A new route fails this test until someone decides who can use it.
use crate::common::*;
use axum::http::Method;
use osr_server::{
    AppState,
    access::{Database, Role},
    operator::Unowned,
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
    /// Part of a request that waits for a decision.
    Pending,
    /// Public, after the approval of a request.
    Public,
    /// Part of a request that was rejected.
    Rejected,
    /// Part of a request that its owner withdrew.
    Cancelled,
    /// Public, then withdrawn by a moderator.
    Retracted,
    /// Stored before accounts existed.
    Unowned,
    /// Stored before accounts existed, then published by the operator.
    Released,
    /// Stored for everyone, and not part of a request yet.
    Waiting,
}
const STATES: [State; 9] = [
    State::Private,
    State::Pending,
    State::Public,
    State::Rejected,
    State::Cancelled,
    State::Retracted,
    State::Unowned,
    State::Released,
    State::Waiting,
];
impl State {
    fn is_public(self) -> bool {
        [State::Public, State::Released].contains(&self)
    }
    fn has_owner(self) -> bool {
        ![State::Unowned, State::Released].contains(&self)
    }
    /// Whether the records are or were part of a request.
    fn has_request(self) -> bool {
        self.has_owner() && ![State::Private, State::Waiting].contains(&self)
    }
}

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

/// THE decision: who can read a record. A moderator who reviews its request can also read it, but
/// only there.
fn can_read(caller: Caller, state: State) -> bool {
    match state {
        State::Private | State::Waiting => caller == Owner,
        State::Pending | State::Rejected | State::Cancelled => caller == Owner,
        State::Public | State::Released => caller == Anonymous || caller.has_valid_key(),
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
    /// See what a request for publication would cover, or send it.
    Submit,
    /// Stop its wait for a review.
    KeepPrivate,
    /// List requests.
    ListRequests,
    /// List decisions.
    ReadLog,
    /// Read a request for publication.
    ReadRequest,
    /// Take back a request.
    Cancel,
    /// Read it as part of its request.
    Review,
    /// Read it as part of another request, which waits for a decision.
    ReviewElsewhere,
    /// Approve or reject its request.
    Decide,
    /// Withdraw it once it is public.
    Retract,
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

/// Who can use a route, whatever the server says. A route that is not here fails the test.
fn decided(method: &str, path: &str) -> Access {
    match (method, path) {
        ("GET", "/" | "/health") => Access::Anyone,
        ("GET", "/artifacts/{id}") => Access::Anyone,
        ("GET", "/collections" | "/collections/{id}") => Access::Anyone,
        ("GET", "/collections/{id}/chunks/{index}") => Access::Anyone,
        ("GET", "/shots" | "/shots/{id}") => Access::Anyone,
        ("GET", "/problems/{id}/equivalents") => Access::Anyone,
        ("GET", "/{resource}" | "/{resource}/{id}") => Access::Anyone,
        ("GET", "/records/{id}") => Access::Anyone,
        // It changes nothing.
        ("POST", "/cache/sample") => Access::Anyone,
        ("GET" | "POST", "/keys") => Access::Account,
        ("DELETE", "/keys/{id}" | "/records/{id}" | "/uploads/{id}") => Access::Account,
        ("GET", "/account" | "/records" | "/uploads" | "/uploads/{id}") => Access::Account,
        ("POST", "/artifacts" | "/collections" | "/shots" | "/{resource}") => Access::Account,
        ("POST", "/uploads" | "/uploads/{id}/finalize") => Access::Account,
        ("PUT", "/uploads/{id}/chunks/{index}") => Access::Account,
        ("GET" | "POST", "/publications") => Access::Account,
        ("GET", "/publications/{id}") => Access::Account,
        ("POST", "/publications/preview" | "/publications/keep-private") => Access::Account,
        ("POST", "/publications/{id}/withdraw") => Access::Account,
        (_, path) if path.starts_with("/moderation/") => Access::Moderator,
        _ => panic!("decide who can use {method} {path}"),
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
        ("GET", "/" | "/health" | "/account" | "/keys") => vec![plain(&route.path, Use::None)],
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
        ("POST", "/publications/preview") => vec![
            send(&route.path, json!({"records":b.records()}), Use::Submit),
            send(
                &route.path,
                json!({"records":[id("collections")]}),
                Use::Submit,
            ),
            send(
                &route.path,
                json!({"records":[id("problems")],"include_solutions":true}),
                Use::Submit,
            ),
        ],
        ("POST", "/publications") => vec![send(
            "/publications",
            json!({"records":b.records(),"digest":b.digest,"licence":"CC-BY-4.0",
                "confirms_rights":true,"note":"again"}),
            Use::Submit,
        )],
        ("POST", "/publications/keep-private") => vec![send(
            &route.path,
            json!({"records":[id("collections")]}),
            Use::KeepPrivate,
        )],
        // See `uploads_become_one_request` for what it does when something waits.
        ("POST", "/moderation/requests") => vec![plain(&route.path, Use::None)],
        ("GET", "/moderation/log") => vec![plain("/moderation/log?limit=1000", Use::ReadLog)],
        ("GET", "/publications" | "/moderation/requests") => {
            vec![plain(
                format!("{}?limit=1000", route.path),
                Use::ListRequests,
            )]
        }
        ("GET", "/publications/{id}") => {
            vec![plain(
                format!("/publications/{}", b.request),
                Use::ReadRequest,
            )]
        }
        ("POST", "/publications/{id}/withdraw") => {
            vec![plain(
                format!("/publications/{}/withdraw", b.request),
                Use::Cancel,
            )]
        }
        ("GET", "/moderation/requests/{request}") => {
            vec![plain(
                format!("/moderation/requests/{}", b.request),
                Use::ReadRequest,
            )]
        }
        ("GET", path) if path.starts_with("/moderation/requests/{request}/content/") => {
            let (_, rest) = path.split_once("{request}").unwrap();
            let read: Vec<_> = match rest {
                "/content/records/{id}" => b.records(),
                "/content/artifacts/{id}" => ["artifacts", "form", "file"]
                    .map(|kind| id(kind).into())
                    .into(),
                "/content/collections/{id}" | "/content/collections/{id}/chunks/{index}" => {
                    vec![id("collections").into()]
                }
                "/content/{resource}/{id}" => kinds.map(String::from).into(),
                _ => panic!("decide who can read {path}"),
            };
            let path = |request: &str, item: &String| {
                let kind = rest.replace("{resource}", item);
                let of_kind = if rest.contains("{resource}") {
                    id(item)
                } else {
                    item
                };
                let rest = kind.replace("{id}", of_kind).replace("{index}", "0");
                format!("/moderation/requests/{request}{rest}")
            };
            let through = |request: &str, does: Use| {
                let paths = read.iter().map(|item| path(request, item));
                paths.map(|path| plain(path, does)).collect::<Vec<_>>()
            };
            let mut cases = through(&b.request, Use::Review);
            cases.extend(through(&mine.request, Use::ReviewElsewhere));
            cases
        }
        ("POST", "/moderation/requests/{request}/approve") => vec![send(
            format!("/moderation/requests/{}/approve", b.request),
            json!({"digest":b.digest}),
            Use::Decide,
        )],
        ("POST", "/moderation/requests/{request}/reject") => vec![send(
            format!("/moderation/requests/{}/reject", b.request),
            json!({"reason":"no"}),
            Use::Decide,
        )],
        ("POST", "/moderation/withdrawals") => vec![send(
            "/moderation/withdrawals",
            json!({"records":b.records(),"reason":"no"}),
            Use::Retract,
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
    if route.access != Access::Anyone && caller == Anonymous {
        return (401, false);
    }
    // Whatever is asked, and whether it exists or not.
    if route.access == Access::Moderator && caller != Moderator {
        return (403, false);
    }
    let readable = can_read(caller, state);
    // What only its owner may know, whatever the state.
    let owned = caller == Owner && state.has_owner();
    let requested = state.has_request() && (owned || route.access == Access::Moderator);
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
        Use::Delete if readable && (state.is_public() || state == State::Pending) => (409, true),
        Use::Delete if readable => (200, true),
        Use::Delete => (unreadable, false),
        Use::Submit if state.is_public() || owned && state == State::Pending => (409, true),
        Use::Submit if owned && readable => (200, true),
        Use::Submit => (400, false),
        Use::KeepPrivate if state.is_public() || owned && state == State::Pending => (409, true),
        Use::KeepPrivate if owned && readable => (200, true),
        Use::KeepPrivate => (400, false),
        Use::ListRequests => (200, requested),
        // Nothing was decided about the others.
        Use::ReadLog => (
            200,
            requested && state != State::Pending || state == State::Released,
        ),
        Use::ReadRequest if requested => (200, true),
        Use::ReadRequest => (404, false),
        Use::Cancel | Use::Decide if !requested => (404, false),
        Use::Cancel | Use::Decide if state == State::Pending => (200, true),
        Use::Cancel | Use::Decide => (409, true),
        // Public records can be read through any request, like everywhere else.
        Use::Review if state == State::Pending => (200, true),
        Use::Review | Use::ReviewElsewhere if state.is_public() => (200, true),
        Use::Review | Use::ReviewElsewhere => (unreadable, false),
        Use::Retract if state.is_public() => (200, true),
        Use::Retract => (400, false),
    }
}

struct World {
    db: Database,
    http: Http,
    /// Key of the moderator who decides what the state of each record needs.
    judge: String,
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
                let mut own = bundle(&http, &key, &format!("own-{caller:?}")).await;
                submit(&http, &key, &mut own).await;
                mine.push((caller, own));
            }
            keys.push((caller, key));
        }
        Self {
            db: db.clone(),
            judge: account(db, "judge", Role::Moderator).await.key,
            http,
            keys,
            mine,
        }
    }
    fn key(&self, caller: Caller) -> Option<&str> {
        let known = self.keys.iter().find(|(kind, _)| *kind == caller);
        known
            .filter(|_| caller != Anonymous)
            .map(|(_, key)| key.as_str())
    }
    /// New records of the owner, in the given state.
    async fn bundle(&self, pool: &PgPool, state: State, name: &str) -> Bundle {
        let owner = self.key(Owner).unwrap();
        let private = state != State::Waiting;
        let mut records = bundle_for(&self.http, owner, name, private).await;
        if state.has_request() {
            submit(&self.http, owner, &mut records).await;
        }
        let ids = || -> Vec<Uuid> {
            let ids = records.records().into_iter();
            ids.map(|id| id.parse().unwrap()).collect()
        };
        let decide = async |key: &str, path: &str, body| {
            let path = path.replace("{}", &records.request);
            self.http.post(Some(key), &path, body).await.ok();
        };
        let reason = json!({"reason": "wrong"});
        match state {
            State::Private | State::Pending | State::Waiting => {}
            State::Public => {
                approve(&self.http, &self.judge, &records).await.ok();
            }
            State::Rejected => decide(&self.judge, "/moderation/requests/{}/reject", reason).await,
            State::Cancelled => decide(owner, "/publications/{}/withdraw", json!({})).await,
            State::Retracted => {
                approve(&self.http, &self.judge, &records).await.ok();
                let all = json!({"records": ids(), "reason": "wrong"});
                decide(&self.judge, "/moderation/withdrawals", all).await;
            }
            State::Unowned => forget_owner(pool, &records).await,
            State::Released => {
                forget_owner(pool, &records).await;
                let what = Unowned::Records(ids());
                self.db.publish(&what, "known to be public").await.unwrap();
            }
        }
        records
    }
}
/// No account can lose a record: this imitates what the migration found.
async fn forget_owner(pool: &PgPool, records: &Bundle) {
    let ids: Vec<Uuid> = records.ids.values().map(|id| id.parse().unwrap()).collect();
    let mut tx = pool.begin().await.unwrap();
    let before = "SET LOCAL session_replication_role=replica";
    sqlx::query(before).execute(&mut *tx).await.unwrap();
    for table in ["records", "uploads"] {
        sqlx::query(&format!(
            "UPDATE storage.{table} SET owner_id=NULL WHERE id=ANY($1)"
        ))
        .bind(&ids)
        .execute(&mut *tx)
        .await
        .unwrap();
    }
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
        request: Uuid::new_v4().to_string(),
        digest: hash(),
    }
}

#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn routes_have_the_access_that_was_decided_for_owned_records(pool: PgPool) {
    check(pool, &STATES[..3]).await;
}
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn routes_have_the_access_that_was_decided_for_refused_records(pool: PgPool) {
    check(pool, &STATES[3..6]).await;
}
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn routes_have_the_access_that_was_decided_for_other_records(pool: PgPool) {
    check(pool, &STATES[6..]).await;
}
async fn check(pool: PgPool, states: &[State]) {
    let db = Database::new(pool.clone());
    let world = World::new(&pool, &db).await;
    let routes = routes(AppState { db: Arc::new(db) });
    for route in &routes {
        let decided = decided(route.method.as_str(), &route.path);
        assert_eq!(route.access, decided, "{} {}", route.method, route.path);
    }
    let mut failures = Vec::new();
    let mut requests = 0;
    for &state in states {
        // Reading and referring do not change a record, so these share one.
        let shared = world
            .bundle(&pool, state, &format!("target-{state:?}-shared"))
            .await;
        for route in &routes {
            for caller in CALLERS {
                let collects = route.method == Method::POST && route.path == "/moderation/requests";
                if state == State::Waiting && caller == Moderator && collects {
                    continue; // It would change the records that the other cases share.
                }
                let changes = [
                    "/publications",
                    "/publications/keep-private",
                    "/publications/{id}/withdraw",
                    "/moderation/requests/{request}/approve",
                    "/moderation/requests/{request}/reject",
                    "/moderation/withdrawals",
                ];
                let destroys = route.method == Method::DELETE
                    || route.method == Method::POST && changes.contains(&&*route.path);
                let target = match destroys && caller.has_valid_key() {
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
                    // A cache in front of the server gives nobody the answer of someone else.
                    let has = |name: &str, value: &str| {
                        let mut headers = answer.headers.iter();
                        headers.any(|(n, v)| n == name && v == value)
                    };
                    if !has("vary", "authorization")
                        || key.is_some() != has("cache-control", "private, no-store")
                    {
                        wrong.push("can be cached".into());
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
                        Use::ListRequests
                            if status == 200 && answer.text.contains(&target.request) != shows =>
                        {
                            wrong.push(format!("list should show its request: {shows}"));
                        }
                        Use::ReadLog if status == 200 => {
                            let known = [&*target.request, target.id("collections")];
                            if known.iter().any(|id| answer.text.contains(id)) != shows {
                                wrong.push(format!("log should show it: {shows}"));
                            }
                        }
                        // A moderator does not keep what was not approved.
                        Use::ReadRequest if status == 200 => {
                            let open = [State::Pending, State::Public].contains(&state);
                            let content = answer.text.contains(&format!("job {}", target.name));
                            let note = answer.text.contains(&format!("note {}", target.name));
                            let owned = caller == Owner;
                            let refused = [State::Rejected, State::Cancelled].contains(&state);
                            if content != (open || owned && refused) || note != (owned || !refused)
                            {
                                wrong.push("content of the request".into());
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
    assert!(requests > 700 * states.len());
}
/// An answer without what the caller sent, nor the ID and dates of what it creates.
fn anonymised(answer: &Answer, sent: &Bundle) -> Answer {
    let mut texts: Vec<&str> = sent.ids.values().map(String::as_str).collect();
    texts.extend([&*sent.name, &sent.circuit_hash, &sent.form_hash]);
    texts.extend([&*sent.canonical_hash, &sent.request, &sent.digest]);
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
