//! Accounts and servers for the tests.
use axum::http::header::AUTHORIZATION;
use osr_server::{
    AppState,
    access::{Database, Role, Session, Viewer},
    binary::{BitString, Value, encode},
    create_router,
};
use serde_json::json;
use sqlx::PgPool;
use std::{collections::BTreeMap, sync::Arc};
use uuid::Uuid;

/// An account with one key.
pub struct User {
    pub id: Uuid,
    pub key: String,
    pub session: Session,
}
pub async fn account(db: &Database, name: &str, role: Role) -> User {
    let id = db.create_account(name, role, None).await.unwrap();
    let key = db.create_key(id, "test", None).await.unwrap();
    let key = key.reveal().to_owned();
    let caller = db.authenticate(&key).await.unwrap();
    User {
        id,
        key,
        session: db.session(Viewer::Account(caller)),
    }
}
/// Access to a new database for one user.
pub async fn session(pool: &PgPool) -> Session {
    account(&Database::new(pool.clone()), "tester", Role::User)
        .await
        .session
}
/// Server that receives the given key with every request.
pub fn server_with(db: &Database, key: Option<&str>) -> axum_test::TestServer {
    let db = Arc::new(db.clone());
    let mut server = axum_test::TestServer::new(create_router(AppState { db })).unwrap();
    if let Some(key) = key {
        server.add_header(AUTHORIZATION, format!("Bearer {key}"));
    }
    server
}
/// Server used by one user.
pub async fn server(db: &Database) -> axum_test::TestServer {
    let user = account(db, "tester", Role::User).await;
    server_with(db, Some(&user.key))
}

/// What a request sends.
#[derive(Clone, Debug)]
pub enum Body {
    Empty,
    Json(serde_json::Value),
    Bytes(Vec<u8>),
}
/// Everything that a caller can see of an answer.
#[derive(Clone, Debug, PartialEq)]
pub struct Answer {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub text: String,
}
impl Answer {
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.text).unwrap_or_else(|_| panic!("not JSON: {self:?}"))
    }
    #[track_caller]
    pub fn ok(self) -> serde_json::Value {
        assert!((200..300).contains(&self.status), "{self:?}");
        self.json()
    }
    #[track_caller]
    pub fn id(self) -> String {
        self.ok()["id"].as_str().unwrap().to_owned()
    }
    /// The answer, with some texts replaced, to compare it with another one.
    pub fn without(mut self, texts: &[&str]) -> Self {
        for text in texts {
            self.text = self.text.replace(text, "...");
        }
        self
    }
}
/// The tests store private records, unless they say otherwise: what is for everyone behaves like
/// this as well, until its review.
fn privately(method: &str, path: &str) -> String {
    let (route, query) = path.split_once('?').unwrap_or((path, ""));
    let kinds = [
        "artifacts",
        "sources",
        "problems",
        "solutions",
        "circuits",
        "calibrations",
        "executions",
        "collections",
        "shots",
        "uploads",
    ];
    let stores = method == "POST" && route.strip_prefix('/').is_some_and(|r| kinds.contains(&r));
    match (stores && !query.contains("private="), query) {
        (false, _) => path.into(),
        (true, "") => format!("{route}?private=true"),
        (true, query) => format!("{route}?{query}&private=true"),
    }
}
/// A server without a default key.
pub struct Http(axum_test::TestServer);
impl Http {
    pub fn new(db: &Database) -> Self {
        Self(server_with(db, None))
    }
    pub async fn send(&self, key: Option<&str>, method: &str, path: &str, body: Body) -> Answer {
        self.send_with(key, method, path, body, &[]).await
    }
    pub async fn send_with(
        &self,
        key: Option<&str>,
        method: &str,
        path: &str,
        body: Body,
        headers: &[(&str, &str)],
    ) -> Answer {
        let path = privately(method, path);
        let method = method.parse().unwrap();
        let mut request = self.0.method(method, &path);
        if let Some(key) = key {
            request = request.add_header(AUTHORIZATION, format!("Bearer {key}"));
        }
        for (name, value) in headers {
            request = request.add_header(*name, *value);
        }
        let response = match body {
            Body::Empty => request.await,
            Body::Json(value) => request.json(&value).await,
            Body::Bytes(bytes) => request.bytes(bytes.into()).await,
        };
        let headers = response.headers().iter();
        let mut headers: Vec<_> = headers
            .map(|(name, value)| (name.to_string(), value.to_str().unwrap().to_owned()))
            .collect();
        headers.sort();
        Answer {
            status: response.status_code().as_u16(),
            headers,
            text: String::from_utf8_lossy(response.as_bytes()).into_owned(),
        }
    }
    pub async fn get(&self, key: Option<&str>, path: &str) -> Answer {
        self.send(key, "GET", path, Body::Empty).await
    }
    pub async fn post(&self, key: Option<&str>, path: &str, body: serde_json::Value) -> Answer {
        self.send(key, "POST", path, Body::Json(body)).await
    }
    pub async fn delete(&self, key: Option<&str>, path: &str) -> Answer {
        self.send(key, "DELETE", path, Body::Empty).await
    }
    /// IDs of all the items of a list, page after page.
    pub async fn list(&self, key: Option<&str>, path: &str) -> Vec<String> {
        let separator = if path.contains('?') { '&' } else { '?' };
        let mut next = format!("{path}{separator}limit=1000");
        let mut ids = Vec::new();
        loop {
            let page = self.get(key, &next).await.ok();
            for item in page["items"].as_array().unwrap() {
                ids.push(item["id"].as_str().unwrap().to_owned());
            }
            let Some(cursor) = page["next_cursor"].as_str() else {
                return ids;
            };
            next = format!("{path}{separator}limit=1000&cursor={cursor}");
        }
    }
}

pub fn options() -> serde_json::Value {
    json!({"scheme":"sampler-options-v1","sampler":"test","options":{}})
}
pub fn block() -> Vec<u8> {
    encode(
        2,
        &[
            (BitString([0; 4]), Value::Count(4)),
            (BitString([3, 0, 0, 0]), Value::Count(6)),
        ],
    )
}

/// One record of every kind, all linked to a collection, and an upload that is not complete.
/// `name` is in the content of each of them, and nowhere else.
#[derive(Clone, Debug)]
pub struct Bundle {
    pub name: String,
    /// IDs by kind: `artifacts` is the fingerprint of the circuit, `form` its physical form,
    /// `parent` another collection, `file` the original of the source, `upload` the upload.
    pub ids: BTreeMap<&'static str, String>,
    pub circuit_hash: String,
    pub form_hash: String,
    pub canonical_hash: String,
    /// The request for publication that has all these records, or an unknown one.
    pub request: String,
    /// That of a request with all these records.
    pub digest: String,
}
impl Bundle {
    pub fn id(&self, kind: &str) -> &str {
        &self.ids[kind]
    }
    /// IDs of the records, without the upload.
    pub fn records(&self) -> Vec<String> {
        let records = self.ids.iter().filter(|(kind, _)| **kind != "upload");
        records.map(|(_, id)| id.clone()).collect()
    }
}
pub async fn store_file(http: &Http, key: Option<&str>, format: &str, text: &str) -> Answer {
    store_file_for(http, key, format, text, true).await
}
pub async fn store_file_for(
    http: &Http,
    key: Option<&str>,
    format: &str,
    text: &str,
    private: bool,
) -> Answer {
    let path = format!("/artifacts?format={format}&media_type=text/plain&private={private}");
    http.send(key, "POST", &path, Body::Bytes(text.into()))
        .await
}
pub async fn bundle(http: &Http, key: &str, name: &str) -> Bundle {
    bundle_for(http, key, name, true).await
}
/// The same, `private` or for everyone.
pub async fn bundle_for(http: &Http, key: &str, name: &str, private: bool) -> Bundle {
    let key = Some(key);
    let post = async |path: &str, body| {
        let path = match path {
            "/publications/preview" => path.into(),
            _ => format!("{path}?private={private}"),
        };
        http.post(key, &path, body).await.ok()
    };
    let text = |value: &serde_json::Value| value.as_str().unwrap().to_owned();
    let print = store_file_for(http, key, "qasm3", &format!("circuit {name}"), private)
        .await
        .ok();
    let form = store_file_for(
        http,
        key,
        "osr-physical-v1",
        &format!("form {name}"),
        private,
    )
    .await
    .ok();
    let file = store_file_for(http, key, "text", &format!("file {name}"), private)
        .await
        .ok();
    let source = post(
        "/sources",
        json!({"uri":format!("file:{name}"),"sha256":file["sha256"],"artifact_id":file["id"]}),
    )
    .await;
    // Two weights give each bundle its own class of equivalence, or almost.
    let weight = Uuid::new_v4().as_u128() as u32;
    let problem = post(
        "/problems",
        json!({"kind":"maxcut","n_variables":3,"data":{"edges":[[0,1,1],[1,2,weight]],"name":name}}),
    )
    .await;
    let solution = post(
        "/solutions",
        json!({"problem_id":problem["id"],"state":"011","status":"optimal","data":{"name":name}}),
    )
    .await;
    let circuit = post(
        "/circuits",
        json!({"circuit_hash":print["sha256"],"fingerprint_scheme":"qasm3-sha256-v1",
            "fingerprint_artifact_id":print["id"],"n_qubits":2,"n_clbits":2,
            "problem_id":problem["id"],"data":{"bound":true,"name":name},
            "physical":{"scheme":"osr-physical-v1","hash":form["sha256"],"artifact_id":form["id"],
                "outputs":[[0,0],[1,0]]}}),
    )
    .await;
    let calibration = post(
        "/calibrations",
        json!({"backend":name,"data":{"name":name}}),
    )
    .await;
    let execution = post(
        "/executions",
        json!({"backend":name,"circuit_id":circuit["id"],"calibration_id":calibration["id"],
            "job_id":format!("job {name}")}),
    )
    .await;
    let parent = post(
        "/collections",
        json!({"n_qubits":2,"backend":name,"counts":{"00":1},"metadata":{"name":name}}),
    )
    .await;
    let input = json!({"n_qubits":2,"backend":name,"circuit_hash":print["sha256"],
        "circuit_association":"confirmed","circuit_id":circuit["id"],"problem_id":problem["id"],
        "execution_id":execution["id"],"calibration_id":calibration["id"],
        "sampler_options":options(),"metadata":{"name":name},
        "sources":[{"source_id":source["id"],"locator":{"name":name}}],"parents":[parent["id"]]});
    let mut collection = input.clone();
    collection["counts"] = json!({"00":4,"11":6});
    let collection = post("/collections", collection).await;
    let upload = post("/uploads", input).await;
    let path = format!("/uploads/{}/chunks/0", text(&upload["id"]));
    let sent = http.send(key, "PUT", &path, Body::Bytes(block())).await;
    assert_eq!(sent.status, 204);
    let ids = [
        ("artifacts", &print),
        ("form", &form),
        ("file", &file),
        ("sources", &source),
        ("problems", &problem),
        ("solutions", &solution),
        ("circuits", &circuit),
        ("calibrations", &calibration),
        ("executions", &execution),
        ("parent", &parent),
        ("collections", &collection),
        ("upload", &upload),
    ];
    let mut bundle = Bundle {
        name: name.into(),
        ids: ids.map(|(kind, record)| (kind, text(&record["id"]))).into(),
        circuit_hash: text(&print["sha256"]),
        form_hash: text(&form["sha256"]),
        canonical_hash: text(&problem["equivalence"]["canonical_hash"]),
        request: Uuid::new_v4().to_string(),
        digest: String::new(),
    };
    let all = json!({"records": bundle.records()});
    bundle.digest = text(&post("/publications/preview", all).await["digest"]);
    bundle
}
/// A request for the publication of records, as their owner sends it after a preview.
pub async fn submission(http: &Http, key: &str, records: &[String]) -> serde_json::Value {
    let mut input = json!({"records": records});
    let preview = http
        .post(Some(key), "/publications/preview", input.clone())
        .await
        .ok();
    input["digest"] = preview["digest"].clone();
    input["licence"] = json!("CC-BY-4.0");
    input["confirms_rights"] = json!(true);
    input
}
/// Ask for the publication of all the records of a bundle.
pub async fn submit(http: &Http, key: &str, records: &mut Bundle) {
    let mut input = submission(http, key, &records.records()).await;
    input["note"] = json!(format!("note {}", records.name));
    let request = http.post(Some(key), "/publications", input).await.ok();
    assert_eq!(request["digest"], json!(records.digest));
    records.request = request["id"].as_str().unwrap().into();
}
pub async fn approve(http: &Http, moderator: &str, records: &Bundle) -> Answer {
    let path = format!("/moderation/requests/{}/approve", records.request);
    http.post(Some(moderator), &path, json!({"digest": records.digest}))
        .await
}
/// Make all the records of a bundle public.
pub async fn publish(http: &Http, owner: &str, moderator: &str, records: &mut Bundle) {
    submit(http, owner, records).await;
    approve(http, moderator, records).await.ok();
}
/// Source files of the server.
pub fn sources() -> Vec<(String, String)> {
    let files = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/src")).unwrap();
    files
        .map(|file| file.unwrap())
        .map(|file| {
            let text = std::fs::read_to_string(file.path()).unwrap();
            (file.file_name().into_string().unwrap(), text)
        })
        .collect()
}

/// Two requests at once. The one that loses starts earlier the next time, so that both orders
/// happen, and the interesting moments in between.
pub struct Race {
    /// How much later the first side starts, in milliseconds.
    delay: f64,
    step: f64,
    wins: [u32; 2],
    last: Option<bool>,
}
impl Race {
    pub fn new() -> Self {
        Self {
            delay: 0.0,
            step: 2.0,
            wins: [0, 0],
            last: None,
        }
    }
    pub async fn first(&self) {
        Self::wait(self.delay).await;
    }
    pub async fn second(&self) {
        Self::wait(-self.delay).await;
    }
    async fn wait(milliseconds: f64) {
        let time = std::time::Duration::from_secs_f64(milliseconds.max(0.0) / 1000.0);
        tokio::time::sleep(time).await;
    }
    pub fn end(&mut self, first_won: bool) {
        self.wins[usize::from(!first_won)] += 1;
        self.step *= match self.last {
            Some(last) if last != first_won => 0.5,
            _ => 1.5,
        };
        self.last = Some(first_won);
        self.delay += if first_won { self.step } else { -self.step };
    }
    pub fn check_both_orders(&self) {
        println!("each side was first: {:?}", self.wins);
        assert!(!self.wins.contains(&0), "the order never changed");
    }
}
