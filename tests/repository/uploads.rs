//! Uploads for everyone: their owner uses them at once, and they become public after a review that
//! the owner does not have to ask for.
use crate::common::*;
use osr_server::access::{Database, Role};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::collections::BTreeSet;
use uuid::Uuid;

struct World {
    http: Http,
    db: Database,
    owner: User,
    other: User,
    judge: User,
}
async fn world(pool: &PgPool) -> World {
    let db = Database::new(pool.clone());
    World {
        http: Http::new(&db),
        owner: account(&db, "owner", Role::User).await,
        other: account(&db, "other", Role::User).await,
        judge: account(&db, "judge", Role::Moderator).await,
        db,
    }
}
impl World {
    /// Store something for everyone.
    async fn share(&self, path: &str, body: Value) -> Answer {
        let path = format!("{path}?private=false");
        self.http.post(Some(&self.owner.key), &path, body).await
    }
    async fn keep(&self, path: &str, body: Value) -> Answer {
        self.http.post(Some(&self.owner.key), path, body).await
    }
    async fn collect(&self) -> Vec<Value> {
        let judge = Some(&*self.judge.key);
        let made = self.http.post(judge, "/moderation/requests", json!({}));
        let mut requests = Vec::new();
        for id in made.await.ok()["requests"].as_array().unwrap() {
            let path = format!("/moderation/requests/{}", id.as_str().unwrap());
            requests.push(self.http.get(judge, &path).await.ok());
        }
        requests
    }
    async fn decide(&self, request: &Value, decision: &str) -> Value {
        let path = format!(
            "/moderation/requests/{}/{decision}",
            request["id"].as_str().unwrap()
        );
        let body = match decision {
            "approve" => json!({"digest": request["digest"]}),
            _ => json!({"reason": "no"}),
        };
        let key = Some(&*self.judge.key);
        self.http.post(key, &path, body).await.ok()
    }
    /// State of a record for its owner, and whether it is part of a request.
    async fn state(&self, id: &str) -> (String, bool) {
        let path = format!("/records/{id}");
        let record = self.http.get(Some(&self.owner.key), &path).await.ok();
        let access = &record["access"];
        let state = access["state"].as_str().unwrap().into();
        (state, access.get("request_id").is_some())
    }
    async fn status(&self, user: Option<&User>, path: &str) -> u16 {
        self.http.get(user.map(|u| &*u.key), path).await.status
    }
}
fn ids(records: &Value) -> BTreeSet<String> {
    let records = records.as_array().unwrap().iter();
    records
        .map(|record| record["id"].as_str().unwrap().to_owned())
        .collect()
}
fn set(ids: impl IntoIterator<Item = impl Into<String>>) -> BTreeSet<String> {
    ids.into_iter().map(Into::into).collect()
}
fn waiting() -> (String, bool) {
    ("pending".into(), false)
}
fn private() -> (String, bool) {
    ("private".into(), false)
}
fn counts(fields: Value) -> Value {
    let mut input = json!({"n_qubits":2,"backend":"device","counts":{"00":1}});
    let known = input.as_object_mut().unwrap();
    known.extend(fields.as_object().unwrap().clone());
    input
}

#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn uploads_are_for_everyone_after_a_review(pool: PgPool) {
    let w = world(&pool).await;
    let owner = Some(&*w.owner.key);
    // Nothing in this request asks for a publication.
    let plain = server_with(&w.db, Some(&w.owner.key));
    let stored = plain
        .post("/calibrations")
        .json(&json!({"backend":"device"}))
        .await
        .json::<Value>();
    assert_eq!(
        stored["access"],
        json!({"state":"pending","contributor":"owner","published_at":null})
    );
    let shared = bundle_for(&w.http, &w.owner.key, "device", false).await;
    let mine = bundle(&w.http, &w.owner.key, "mine").await;
    let theirs = bundle_for(&w.http, &w.other.key, "theirs", false).await;
    let mut all = set(shared.records());
    all.insert(stored["id"].as_str().unwrap().into());

    // The owner uses all of it without waiting for anyone, and nobody else sees it.
    let sample = json!({"backend":"device","circuit_hash":shared.circuit_hash,"n_qubits":2,
        "shots":10,"sampler_options":options()});
    let sampled = w.http.post(owner, "/cache/sample", sample.clone()).await;
    assert_eq!(sampled.ok()["hit"], true);
    for id in &all {
        assert_eq!(w.state(id).await, waiting());
        for reader in [None, Some(&w.other), Some(&w.judge)] {
            assert_eq!(w.status(reader, &format!("/records/{id}")).await, 404);
        }
    }
    let listed = w.http.list(owner, "/records?state=pending").await;
    assert_eq!(set(listed), all);

    // Only a moderator starts a review. There is one request for each account.
    for key in [None, owner] {
        let refused = w.http.post(key, "/moderation/requests", json!({})).await;
        assert_eq!(refused.status, if key.is_none() { 401 } else { 403 });
    }
    let requests = w.collect().await;
    assert_eq!(requests.len(), 2);
    let find = |name: &str| requests.iter().find(|r| r["contributor"] == name).unwrap();
    let request = find("owner");
    assert_eq!(ids(&request["records"]), all);
    assert_eq!(ids(&find("other")["records"]), set(theirs.records()));
    assert_eq!(request["automatic"], true);
    assert_eq!(
        (&request["state"], &request["licence"], &request["note"]),
        (&json!("pending"), &json!("CC-BY-4.0"), &json!(""))
    );
    let seen = w.http.get(owner, "/publications").await.ok();
    assert_eq!(seen["items"][0]["id"], request["id"]);

    // What is uploaded during the review waits for the next one.
    let late = w.share(
        "/solutions",
        json!({"problem_id":shared.id("problems"),"state":"000","status":"feasible"}),
    );
    let late = late.await.id();
    assert_eq!(
        w.state(shared.id("problems")).await,
        ("pending".into(), true)
    );
    assert!(w.collect().await.is_empty());
    let approved = w.decide(request, "approve").await;
    assert_eq!(approved["n_records"], all.len());
    for id in &all {
        assert_eq!(w.status(None, &format!("/records/{id}")).await, 200);
    }
    assert_eq!(
        w.http.post(None, "/cache/sample", sample).await.ok()["hit"],
        true
    );
    assert_eq!(w.status(None, &format!("/records/{late}")).await, 404);
    let next = w.collect().await;
    assert_eq!(next.len(), 1);
    assert_eq!(ids(&next[0]["records"]), set([late]));
    // What was kept private is still private, and nobody was told about it.
    for id in mine.records() {
        assert_eq!(w.state(&id).await, private());
    }
    // The limit on requests is for those that owners send.
    let sent: i64 = sqlx::query_scalar("SELECT count(*) FROM storage.publications WHERE automatic")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(sent, 3);
}

/// What everyone can read cannot refer to what its owner keeps private.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn uploads_cannot_expose_private_records(pool: PgPool) {
    let w = world(&pool).await;
    let owner = Some(&*w.owner.key);
    let mine = bundle(&w.http, &w.owner.key, "mine").await;
    let theirs = bundle_for(&w.http, &w.other.key, "theirs", false).await;
    let before = w.http.list(owner, "/records").await;
    let refer = |b: &Bundle| {
        let id = |kind: &str| b.id(kind).to_owned();
        vec![
            (
                "/solutions",
                json!({"problem_id":id("problems"),"state":"000","status":"optimal"}),
                id("problems"),
            ),
            (
                "/sources",
                json!({"uri":"x","sha256":b.circuit_hash,"artifact_id":id("artifacts")}),
                id("artifacts"),
            ),
            (
                "/executions",
                json!({"backend":b.name,"calibration_id":id("calibrations")}),
                id("calibrations"),
            ),
            (
                "/collections",
                counts(json!({"problem_id":id("problems")})),
                id("problems"),
            ),
            (
                "/collections",
                counts(json!({"parents":[id("parent")]})),
                id("parent"),
            ),
            (
                "/collections",
                counts(json!({"supersedes_id":id("parent")})),
                id("parent"),
            ),
            (
                "/collections",
                counts(json!({"sources":[{"source_id":id("sources")}]})),
                id("sources"),
            ),
        ]
    };
    for (path, body, private) in refer(&mine) {
        let refused = w.share(path, body.clone()).await;
        assert_eq!(refused.status, 409, "{path} {body}");
        assert!(refused.text.contains(&private), "{refused:?}");
        assert!(
            refused.text.contains("keep this private too"),
            "{refused:?}"
        );
    }
    // Those of someone else do not exist, even if they will be public.
    for (path, body, unknown) in refer(&theirs) {
        let refused = w.share(path, body.clone()).await;
        assert_eq!(refused.status, 400, "{path} {body}");
        assert!(!refused.text.contains(&unknown), "{refused:?}");
    }
    assert_eq!(w.http.list(owner, "/records").await, before);
    for (path, body, _) in refer(&mine) {
        w.keep(path, body).await.ok();
    }

    // The same bytes are stored once. They wait for a review as soon as they are for everyone.
    let (file, text) = (mine.id("artifacts"), "circuit mine");
    let again = store_file_for(&w.http, owner, "qasm3", text, false)
        .await
        .ok();
    assert_eq!(
        (&again["id"], &again["access"]["state"]),
        (&json!(file), &json!("pending"))
    );
    let again = store_file_for(&w.http, owner, "qasm3", text, true)
        .await
        .ok();
    assert_eq!(
        (&again["id"], &again["access"]["state"]),
        (&json!(file), &json!("pending"))
    );
    let circuit = json!({"circuit_hash":mine.circuit_hash,"fingerprint_scheme":"qasm3-sha256-v1",
        "fingerprint_artifact_id":file,"n_qubits":2,"n_clbits":2,"data":{"bound":true}});
    let circuit = w.share("/circuits", circuit).await.id();
    // A private record can use what will be public, and stays private.
    let user = counts(json!({"circuit_id":circuit,"circuit_hash":mine.circuit_hash}));
    let user = w.keep("/collections", user).await.id();
    let requests = w.collect().await;
    let request = requests
        .iter()
        .find(|r| r["contributor"] == "owner")
        .unwrap();
    assert_eq!(ids(&request["records"]), set([file.to_owned(), circuit]));
    w.decide(request, "approve").await;
    assert_eq!(w.state(&user).await, private());
    assert_eq!(w.state(mine.id("circuits")).await, private());
}

/// A record that cannot be public any more does not wait, and neither does what refers to it.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn a_refusal_covers_what_depends_on_it(pool: PgPool) {
    let w = world(&pool).await;
    let owner = Some(&*w.owner.key);
    for refusal in ["reject", "withdraw", "keep-private"] {
        let problem = json!({"kind":"maxcut","n_variables":3,"data":{"edges":[]}});
        let problem = w.share("/problems", problem).await.id();
        let request = match refusal {
            "keep-private" => json!(null),
            _ => w.collect().await.remove(0),
        };
        let first = w
            .share("/collections", counts(json!({"problem_id":problem})))
            .await
            .id();
        let second = w
            .share("/collections", counts(json!({"parents":[first]})))
            .await
            .id();
        let unrelated = w
            .share("/calibrations", json!({"backend":"device"}))
            .await
            .id();
        for id in [&first, &second, &unrelated] {
            assert_eq!(w.state(id).await, waiting());
        }
        let choice = json!({"records":[problem]});
        match refusal {
            "reject" => {
                // The request is frozen for its owner too.
                let refused = w.keep("/publications/keep-private", choice).await;
                assert_eq!(refused.status, 409);
                assert!(refused.text.contains(request["id"].as_str().unwrap()));
                w.decide(&request, "reject").await;
            }
            "withdraw" => {
                let path = format!("/publications/{}/withdraw", request["id"].as_str().unwrap());
                w.keep(&path, json!({})).await.ok();
            }
            _ => {
                let kept = w
                    .keep("/publications/keep-private", choice.clone())
                    .await
                    .ok();
                let kept = kept["kept_private"].as_array().unwrap().iter();
                let kept: Vec<_> = kept.map(|id| id.as_str().unwrap()).collect();
                assert_eq!(
                    set(kept),
                    set([&problem, &first, &second].map(String::as_str))
                );
                let again = w.keep("/publications/keep-private", choice).await.ok();
                assert_eq!(again["kept_private"], json!([]));
            }
        }
        for id in [&problem, &first, &second] {
            assert_eq!(w.state(id).await, private(), "{refusal}");
        }
        assert_eq!(w.state(&unrelated).await, waiting());
        let next = w.collect().await;
        assert_eq!(ids(&next[0]["records"]), set([unrelated.clone()]));
        w.decide(&next[0], "approve").await;
        let public = w
            .keep("/publications/keep-private", json!({"records":[unrelated]}))
            .await;
        assert_eq!(public.status, 409);
        // The owner can still ask for the publication.
        let input = submission(&w.http, &w.owner.key, &[second]).await;
        let sent = w.http.post(owner, "/publications", input).await.ok();
        assert_eq!(
            (&sent["n_records"], &sent["automatic"]),
            (&json!(3), &json!(false))
        );
        w.decide(&sent, "approve").await;
    }
    let foreign = bundle_for(&w.http, &w.other.key, "theirs", false).await;
    let unknown = Uuid::new_v4().to_string();
    let ask = async |id: &str| {
        let answer = w
            .keep("/publications/keep-private", json!({"records":[id]}))
            .await;
        assert_eq!(answer.status, 400);
        answer.without(&[id])
    };
    assert_eq!(ask(foreign.id("problems")).await, ask(&unknown).await);
}

/// A request has all that its records need, so some have to wait for another decision.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn uploads_wait_for_the_requests_that_they_need(pool: PgPool) {
    let w = world(&pool).await;
    let owner = Some(&*w.owner.key);
    let mine = bundle(&w.http, &w.owner.key, "mine").await;
    // The owner asks for the publication of a private problem, and uploads results about it.
    let asked = [mine.id("problems").to_owned()];
    let input = submission(&w.http, &w.owner.key, &asked).await;
    let asked = w.http.post(owner, "/publications", input).await.ok();
    let about = counts(json!({"problem_id":mine.id("problems")}));
    let first = w.share("/collections", about).await.id();
    let second = w
        .share("/collections", counts(json!({"parents":[first]})))
        .await
        .id();
    assert!(w.collect().await.is_empty());
    let free = w
        .share("/calibrations", json!({"backend":"device"}))
        .await
        .id();
    let request = w.collect().await.remove(0);
    assert_eq!(ids(&request["records"]), set([free]));
    w.decide(&request, "approve").await;
    assert!(w.collect().await.is_empty());
    assert_eq!(w.state(&second).await, waiting());
    w.decide(&asked, "approve").await;
    let request = w.collect().await.remove(0);
    assert_eq!(
        ids(&request["records"]),
        set([&first, &second].map(String::as_str))
    );
    w.decide(&request, "approve").await;

    // What refers to a record that was withdrawn cannot be public any more.
    let public = first;
    let user = w
        .share("/collections", counts(json!({"parents":[public]})))
        .await
        .id();
    let last = w
        .share("/collections", counts(json!({"parents":[user]})))
        .await
        .id();
    let free = w
        .share("/calibrations", json!({"backend":"device"}))
        .await
        .id();
    let reason = json!({"records":[public],"reason":"wrong","leave_dependents":true});
    let judge = Some(&*w.judge.key);
    w.http
        .post(judge, "/moderation/withdrawals", reason)
        .await
        .ok();
    let request = w.collect().await.remove(0);
    assert_eq!(ids(&request["records"]), set([free]));
    for id in [user, last] {
        assert_eq!(w.state(&id).await, private());
    }
}

/// One mistake does not hold back all the rest of what an account uploaded.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn a_request_can_be_approved_in_part(pool: PgPool) {
    let w = world(&pool).await;
    let (owner, judge) = (Some(&*w.owner.key), Some(&*w.judge.key));
    let good = bundle_for(&w.http, &w.owner.key, "good", false).await;
    let bad = bundle_for(&w.http, &w.owner.key, "bad", false).await;
    let request = w.collect().await.remove(0);
    let id = request["id"].as_str().unwrap();
    let late = counts(json!({"parents":[bad.id("collections")]}));
    let late = w.share("/collections", late).await.id();
    let approve = async |leave_out: Value, reason: Option<&str>| {
        let path = format!("/moderation/requests/{id}/approve");
        let body = json!({"digest":request["digest"],"leave_out":leave_out,"reason":reason});
        w.http.post(judge, &path, body).await
    };
    let refused = [
        (json!([bad.id("circuits")]), None, "give a reason"),
        (json!([late]), Some("no"), "not part of this request"),
        (
            json!([Uuid::new_v4()]),
            Some("no"),
            "not part of this request",
        ),
        (
            json!(ids(&request["records"])),
            Some("no"),
            "nothing is left",
        ),
    ];
    for (leave_out, reason, message) in refused {
        let answer = approve(leave_out, reason).await;
        assert_eq!(answer.status, 400);
        assert!(answer.text.contains(message), "{answer:?}");
    }

    // The circuit takes with it all that refers to it.
    let approved = approve(json!([bad.id("circuits")]), Some("wrong circuit"))
        .await
        .ok();
    let left_out: BTreeSet<_> = [
        bad.id("circuits"),
        bad.id("executions"),
        bad.id("collections"),
    ]
    .map(String::from)
    .into();
    let all = set(good.records().into_iter().chain(bad.records()));
    let kept: BTreeSet<_> = all.difference(&left_out).cloned().collect();
    assert_eq!(ids(&approved["records"]), kept);
    assert_eq!(
        (&approved["n_records"], &approved["n_left_out"]),
        (&json!(kept.len()), &json!(3))
    );
    for id in &kept {
        assert_eq!(w.status(None, &format!("/records/{id}")).await, 200);
    }
    for id in left_out.iter().chain([&late]) {
        assert_eq!(w.state(id).await, private());
        assert_eq!(
            w.status(Some(&w.judge), &format!("/records/{id}")).await,
            404
        );
        let content = format!(
            "/moderation/requests/{}/content/records/{id}",
            request["id"].as_str().unwrap()
        );
        assert_eq!(w.status(Some(&w.judge), &content).await, 404);
        // What is private again is only named to its owner.
        assert!(!approved.to_string().contains(id.as_str()), "{approved}");
    }
    let path = format!("/publications/{id}");
    let mine = w.http.get(owner, &path).await.ok();
    let named = mine["left_out"].as_array().unwrap().iter();
    assert_eq!(set(named.map(|id| id.as_str().unwrap())), left_out);
    assert_eq!(
        (&mine["state"], &mine["reason"]),
        (&json!("approved"), &json!("wrong circuit"))
    );
    assert_eq!(ids(&mine["records"]), kept);

    // The owner can use, ask again and delete.
    let again = submission(&w.http, &w.owner.key, &[bad.id("collections").to_owned()]).await;
    let sent = w.http.post(owner, "/publications", again).await.ok();
    assert_eq!(ids(&sent["records"]), left_out);
    w.decide(&sent, "reject").await;
    for id in [&late, bad.id("collections"), bad.id("executions")] {
        w.http.delete(owner, &format!("/records/{id}")).await.ok();
    }
    assert_eq!(w.http.get(owner, &path).await.ok()["n_left_out"], 3);

    // The database checks it too.
    let circuit = bad.id("circuits");
    let public = good.id("circuits");
    for sql in [
        format!("UPDATE storage.records SET publication_id='{id}' WHERE id='{circuit}'"),
        format!(
            "UPDATE storage.records SET publication_id='{id}',published_at=now() WHERE id='{circuit}'"
        ),
        format!(
            "UPDATE storage.records SET publication_id=NULL,published_at=NULL WHERE id='{public}'"
        ),
        format!("UPDATE storage.publications SET left_out='{{}}' WHERE id='{id}'"),
    ] {
        let error = sqlx::raw_sql(&sql).execute(&pool).await.expect_err(&sql);
        assert_eq!(
            error.into_database_error().unwrap().code().unwrap(),
            "55000",
            "{sql}"
        );
    }
}

/// A reference that was withdrawn during the review only holds back what refers to it.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn a_withdrawn_reference_can_be_left_out(pool: PgPool) {
    let w = world(&pool).await;
    let judge = Some(&*w.judge.key);
    let public = w.share("/collections", counts(json!({}))).await.id();
    w.decide(&w.collect().await[0], "approve").await;
    let user = w
        .share("/collections", counts(json!({"parents":[public]})))
        .await
        .id();
    let last = w
        .share("/collections", counts(json!({"parents":[user]})))
        .await
        .id();
    let free = w
        .share("/calibrations", json!({"backend":"device"}))
        .await
        .id();
    let request = w.collect().await.remove(0);
    let withdrawal = json!({"records":[public],"reason":"wrong","leave_dependents":true});
    w.http
        .post(judge, "/moderation/withdrawals", withdrawal)
        .await
        .ok();
    let path = format!(
        "/moderation/requests/{}/approve",
        request["id"].as_str().unwrap()
    );
    let digest = &request["digest"];
    let refused = w.http.post(judge, &path, json!({"digest":digest})).await;
    assert_eq!(refused.status, 409);
    for id in [&public, &user, &last] {
        assert!(refused.text.contains(id), "{refused:?}");
    }
    let body = json!({"digest":digest,"leave_out":[user],"reason":"withdrawn"});
    let approved = w.http.post(judge, &path, body).await.ok();
    assert_eq!(ids(&approved["records"]), set([free]));
    assert_eq!(
        (w.state(&user).await, w.state(&last).await),
        (private(), private())
    );
}

/// A retry must ask for the same thing, and never changes who can read a record.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn retries_keep_the_choice_of_the_owner(pool: PgPool) {
    let w = world(&pool).await;
    let key = Some(&*w.owner.key);
    let kinds = [
        ("/calibrations", json!({"backend":"device"})),
        ("/uploads", json!({"n_qubits":2,"backend":"device"})),
        ("/collections", counts(json!({}))),
    ];
    for (path, body) in kinds {
        for private in [true, false] {
            let name = format!("{path} {private}");
            let head = [("idempotency-key", &*name)];
            let send = async |private: bool| {
                let path = format!("{path}?private={private}");
                let body = Body::Json(body.clone());
                w.http.send_with(key, "POST", &path, body, &head).await
            };
            let id = send(private).await.id();
            assert_eq!(send(private).await.id(), id);
            let other = send(!private).await;
            assert_eq!(other.status, 409);
            assert!(other.text.contains("another value of private"), "{other:?}");
            if path == "/uploads" {
                let chunk = format!("/uploads/{id}/chunks/0");
                w.http.send(key, "PUT", &chunk, Body::Bytes(block())).await;
                let upload = w.http.get(key, &format!("/uploads/{id}")).await.ok();
                assert_eq!(upload["private"], private);
                w.http
                    .post(key, &format!("/uploads/{id}/finalize"), json!({}))
                    .await
                    .ok();
            }
            let expected = if private {
                crate::uploads::private()
            } else {
                waiting()
            };
            assert_eq!(w.state(&id).await, expected);
            // Once refused, a retry does not send it again.
            if !private {
                let kept = w
                    .keep("/publications/keep-private", json!({"records":[id]}))
                    .await;
                kept.ok();
                assert_eq!(send(false).await.id(), id);
                assert_eq!(w.state(&id).await, crate::uploads::private());
            }
        }
    }
    let wrong = w
        .http
        .post(key, "/calibrations?privat=true", json!({"backend":"d"}))
        .await;
    assert_eq!(wrong.status, 400);
}

/// Requests stay small enough to be reviewed, and nothing is lost between them.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn many_uploads_become_several_requests(pool: PgPool) {
    let w = world(&pool).await;
    // Each execution uses the calibration that comes after it, but the last one.
    let rows = [
        "INSERT INTO storage.records(id,kind,owner_id,bytes,waiting,created_at) \
         SELECT md5(n::text)::uuid,CASE n%2 WHEN 0 THEN 'calibrations' ELSE 'executions' END,$1,1024,TRUE,now()+n*interval '1 ms' \
         FROM generate_series(0,11999) n",
        "INSERT INTO storage.calibrations(id,backend,data) SELECT md5(n::text)::uuid,'device',jsonb_build_object('owner',$1) \
         FROM generate_series(0,11999,2) n",
        "INSERT INTO storage.executions(id,backend,calibration_id,data) \
         SELECT md5(n::text)::uuid,'device',md5(((n+1)%12000)::text)::uuid,jsonb_build_object('owner',$1) FROM generate_series(1,11999,2) n",
    ];
    assert_eq!(review_all(&w, &pool, &rows).await, [5001, 5000, 1999]);
}
/// What needs more records than a request can have waits until they are public. This takes a clock
/// that went backwards, since a record is newer than what it refers to.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn a_record_can_need_more_than_a_request(pool: PgPool) {
    let w = world(&pool).await;
    let rows = [
        "INSERT INTO storage.records(id,kind,owner_id,bytes,waiting,created_at) \
         SELECT md5(n::text)::uuid,'collections',$1,1024,TRUE,now()+n*interval '1 ms' FROM generate_series(0,10500) n",
        "INSERT INTO storage.collections(id,result_kind,n_qubits,circuit_association,metadata,entries,shots,chunks) \
         SELECT md5(n::text)::uuid,'hardware_counts',2,'unknown',jsonb_build_object('owner',$1),1,1,1 FROM generate_series(0,10500) n",
        "INSERT INTO storage.collection_parents(collection_id,parent_id) \
         SELECT md5('0')::uuid,md5(n::text)::uuid FROM generate_series(1,10500) n WHERE $1 IS NOT NULL",
    ];
    assert_eq!(review_all(&w, &pool, &rows).await, [5000, 5501]);
}
/// Store rows of the owner that wait, approve them all, and return the sizes of the requests.
async fn review_all(w: &World, pool: &PgPool, rows: &[&str]) -> Vec<usize> {
    let mut tx = pool.begin().await.unwrap();
    for sql in rows {
        let insert = sqlx::query(sql).bind(w.owner.id);
        insert.execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();
    let mut seen = BTreeSet::new();
    let mut sizes = Vec::new();
    loop {
        // Two moderators at once do not make two requests.
        let (requests, others) = tokio::join!(w.collect(), w.collect());
        let made: Vec<_> = requests.into_iter().chain(others).collect();
        assert!(made.len() <= 1);
        let Some(request) = made.first() else { break };
        let records = ids(&request["records"]);
        assert!(records.is_disjoint(&seen));
        sizes.push(records.len());
        seen.extend(records);
        w.decide(request, "approve").await;
    }
    let count =
        "SELECT count(*) FROM storage.records WHERE published_at IS NOT NULL AND NOT waiting";
    let public: i64 = sqlx::query_scalar(count).fetch_one(pool).await.unwrap();
    assert_eq!(public as usize, seen.len());
    sizes
}

/// The uploads of a disabled account wait, and the database refuses what the server never does.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn waiting_is_checked_by_the_database(pool: PgPool) {
    let w = world(&pool).await;
    let shared = w
        .share("/calibrations", json!({"backend":"device"}))
        .await
        .id();
    w.db.set_active(w.owner.id, false).await.unwrap();
    assert!(w.collect().await.is_empty());
    w.db.set_active(w.owner.id, true).await.unwrap();
    let request = w.collect().await.remove(0);
    let update = |set: &str| format!("UPDATE storage.records SET {set} WHERE id='{shared}'");
    let refused = async |sql: String| {
        let error = sqlx::raw_sql(&sql).execute(&pool).await.expect_err(&sql);
        let error = error.into_database_error().unwrap();
        assert!(
            ["55000", "23514"].contains(&&*error.code().unwrap()),
            "{sql} {error}"
        );
    };
    refused(update("waiting=TRUE")).await;
    refused(update("waiting=TRUE,publication_id=NULL")).await;
    w.decide(&request, "approve").await;
    refused(update("waiting=TRUE")).await;
    let again = w
        .share("/calibrations", json!({"backend":"device"}))
        .await
        .id();
    let shared = again;
    refused(format!(
        "UPDATE storage.records SET published_at=now() WHERE id='{shared}'"
    ))
    .await;
    refused(format!(
        "UPDATE storage.records SET published_at=now(),waiting=FALSE WHERE id='{shared}'"
    ))
    .await;
}
