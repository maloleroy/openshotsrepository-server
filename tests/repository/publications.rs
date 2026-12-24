//! Requests for publication: what is approved is exactly what was reviewed, whatever happens at
//! the same time.
use crate::common::*;
use osr_server::{
    access::{Database, Role},
    operator::Unowned,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::collections::BTreeSet;
use uuid::Uuid;

struct Actors {
    http: Http,
    db: Database,
    owner: User,
    other: User,
    judge: User,
}
async fn actors(pool: &PgPool) -> Actors {
    let db = Database::new(pool.clone());
    Actors {
        http: Http::new(&db),
        owner: account(&db, "owner", Role::User).await,
        other: account(&db, "other", Role::User).await,
        judge: account(&db, "judge", Role::Moderator).await,
        db,
    }
}
impl Actors {
    async fn status(&self, user: Option<&User>, path: &str) -> u16 {
        self.http.get(user.map(|u| &*u.key), path).await.status
    }
    async fn bundle(&self, name: &str) -> Bundle {
        bundle(&self.http, &self.owner.key, name).await
    }
    /// Ask for the publication of some records, as they are.
    async fn request(&self, user: &User, ids: &[&str]) -> Answer {
        let ids: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
        let input = submission(&self.http, &user.key, &ids).await;
        self.http
            .post(Some(&user.key), "/publications", input)
            .await
    }
    async fn decide(&self, request: &Value, decision: &str) -> Answer {
        let path = format!(
            "/moderation/requests/{}/{decision}",
            request["id"].as_str().unwrap()
        );
        let body = match decision {
            "approve" => json!({"digest": request["digest"]}),
            _ => json!({"reason": "not enough metadata"}),
        };
        self.http.post(Some(&self.judge.key), &path, body).await
    }
    async fn publish(&self, user: &User, ids: &[&str]) -> Value {
        let request = self.request(user, ids).await.ok();
        self.decide(&request, "approve").await.ok()
    }
    async fn retract(&self, ids: &[&str], leave_dependents: bool) -> Answer {
        let body = json!({"records": ids, "reason": "wrong device",
            "leave_dependents": leave_dependents});
        let key = Some(&*self.judge.key);
        self.http.post(key, "/moderation/withdrawals", body).await
    }
}
fn ids(list: &Value) -> BTreeSet<String> {
    let items = list.as_array().unwrap_or_else(|| panic!("{list}")).iter();
    items
        .map(|item| item["id"].as_str().or(item.as_str()).unwrap().to_owned())
        .collect()
}
fn set(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(|id| id.to_string()).collect()
}
async fn public(pool: &PgPool) -> BTreeSet<String> {
    let ids: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM storage.records WHERE published_at IS NOT NULL")
            .fetch_all(pool)
            .await
            .unwrap();
    ids.iter().map(Uuid::to_string).collect()
}
/// Paths where a record of the given kind can be read.
fn paths(kind: &str, id: &str) -> Vec<String> {
    match kind {
        "collections" => vec![
            format!("/records/{id}"),
            format!("/collections/{id}"),
            format!("/collections/{id}/chunks/0"),
            format!("/shots/{id}"),
        ],
        _ => vec![format!("/records/{id}"), format!("/{kind}/{id}")],
    }
}

/// The request lists what becomes public, and nothing else does.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn an_approval_publishes_exactly_the_reviewed_list(pool: PgPool) {
    let a = actors(&pool).await;
    let (owner, judge) = (Some(&*a.owner.key), Some(&*a.judge.key));
    let b = a.bundle("device").await;
    let unrelated = a.bundle("unrelated").await;
    let chosen = [b.id("collections")];
    let needed = [
        "artifacts",
        "form",
        "file",
        "sources",
        "problems",
        "circuits",
        "calibrations",
        "executions",
        "parent",
        "collections",
    ]
    .map(|kind| b.id(kind));

    let preview = a
        .http
        .post(owner, "/publications/preview", json!({"records": chosen}))
        .await
        .ok();
    assert_eq!(ids(&preview["records"]), set(&needed));
    assert_eq!(ids(&preview["requested"]), set(&chosen));
    assert_eq!(
        ids(&preview["solutions_left_out"]),
        set(&[b.id("solutions")])
    );
    assert_eq!(preview["public_references"], json!([]));
    assert_eq!(preview["licence"], "CC-BY-4.0");
    let all = preview["records"].as_array().unwrap();
    let execution = all.iter().find(|r| r["kind"] == "executions").unwrap();
    assert_eq!(execution["summary"]["job_id"], "job device");
    assert_eq!(execution["access"]["state"], "private");
    let problem = all.iter().find(|r| r["kind"] == "problems").unwrap();
    assert_eq!(problem["metadata_fields"], json!(["name", "edges"]));
    // A preview changes nothing.
    assert_eq!(
        a.http.get(owner, "/publications").await.ok()["items"],
        json!([])
    );

    let with_solutions = json!({"records": chosen, "include_solutions": true});
    let more = a
        .http
        .post(owner, "/publications/preview", with_solutions)
        .await
        .ok();
    let mut everything = needed.to_vec();
    everything.push(b.id("solutions"));
    assert_eq!(ids(&more["records"]), set(&everything));
    assert_eq!(more["solutions_left_out"], json!([]));
    assert_ne!(more["digest"], preview["digest"]);

    let request = a.request(&a.owner, &chosen).await.ok();
    assert_eq!(request["state"], "pending");
    assert_eq!(request["digest"], preview["digest"]);
    assert_eq!(ids(&request["records"]), set(&needed));
    let review = format!("/moderation/requests/{}", request["id"].as_str().unwrap());
    let reviewed = a.http.get(judge, &review).await.ok();
    assert_eq!(ids(&reviewed["records"]), set(&needed));
    assert_eq!(reviewed["digest"], preview["digest"]);

    // The moderator reads all of it, and nothing else.
    let mut read = Vec::new();
    for record in reviewed["records"].as_array().unwrap() {
        let (kind, id) = (
            record["kind"].as_str().unwrap(),
            record["id"].as_str().unwrap(),
        );
        for path in paths(kind, id) {
            assert_eq!(a.status(Some(&a.owner), &path).await, 200);
            for reader in [None, Some(&a.other), Some(&a.judge)] {
                assert_eq!(a.status(reader, &path).await, 404, "{path}");
            }
            if !path.starts_with("/shots") {
                let content = a.http.get(judge, &format!("{review}/content{path}")).await;
                assert_eq!(content.status, 200, "{path}");
                read.push((path, content));
            }
        }
    }
    let others = [
        ("solutions", b.id("solutions")),
        ("collections", unrelated.id("collections")),
    ];
    for (kind, id) in others {
        for path in paths(kind, id) {
            assert_eq!(
                a.status(Some(&a.judge), &format!("{review}/content{path}"))
                    .await,
                404
            );
        }
    }
    let equivalents = format!("{review}/content/problems/{}/equivalents", b.id("problems"));
    assert_eq!(a.status(Some(&a.judge), &equivalents).await, 404);

    // The owner keeps using them, and what they add stays out.
    let shots = json!({"backend":"device","circuit_hash":b.circuit_hash,"n_qubits":2,"shots":1,
        "sampler_options":options()});
    let sample = a
        .http
        .post(owner, "/cache/sample", shots.clone())
        .await
        .ok();
    assert_eq!(sample["available_shots"], 10);
    let late = json!({"n_qubits":2,"backend":"late","counts":{"00":1},"problem_id":b.id("problems"),
        "circuit_id":b.id("circuits"),"circuit_hash":b.circuit_hash});
    let late = a.http.post(owner, "/collections", late).await.id();
    let late_solution = json!({"problem_id":b.id("problems"),"state":"000","status":"feasible"});
    let late_solution = a.http.post(owner, "/solutions", late_solution).await.id();

    let wrong = json!({"digest": more["digest"]});
    let refused = a
        .http
        .post(judge, &format!("{review}/approve"), wrong)
        .await;
    assert_eq!(refused.status, 409);
    assert_eq!(public(&pool).await, BTreeSet::new());
    let approved = a.decide(&request, "approve").await.ok();
    assert_eq!(approved["state"], "approved");
    assert_eq!(approved["decided_by_contributor"], false);
    assert_eq!(public(&pool).await, set(&needed));

    // Anyone can now read what was reviewed, unchanged but for its state.
    for (path, before) in read {
        let after = a.http.get(None, &path).await;
        let cut = |answer: &Answer| {
            let mut value = answer.json();
            let access = value["access"].take();
            (value, access)
        };
        if path.starts_with("/artifacts") || path.ends_with("/chunks/0") {
            assert_eq!(after.text, before.text);
        } else {
            let ((before, pending), (after, access)) = (cut(&before), cut(&after));
            assert_eq!(before, after);
            assert_eq!(pending["state"], "pending");
            assert_eq!(access["state"], "public");
            assert_eq!(access["contributor"], "owner");
            assert_eq!(access["published_at"], approved["decided_at"]);
            assert_eq!(access.as_object().unwrap().len(), 3);
        }
    }
    let sample = a.http.post(None, "/cache/sample", shots).await.ok();
    assert_eq!(sample["available_shots"], 10);
    assert_eq!(a.http.list(None, "/collections").await.len(), 2);
    assert_eq!(a.http.list(None, "/solutions").await.len(), 0);
    for path in [
        format!("/collections/{late}"),
        format!("/solutions/{late_solution}"),
    ] {
        assert_eq!(a.status(None, &path).await, 404);
        assert_eq!(a.status(Some(&a.owner), &path).await, 200);
    }
    let log = a.http.get(judge, "/moderation/log").await.ok();
    assert_eq!(log["items"].as_array().unwrap().len(), 1);
    assert_eq!(log["items"][0]["action"], "approve");
    assert_eq!(log["items"][0]["actor"], "judge");
    assert_eq!(log["items"][0]["contributor"], "owner");
    assert_eq!(log["items"][0]["own_request"], false);
}

/// The database itself refuses to change what is reviewed, even to code that forgets the rule.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn a_pending_request_is_frozen_in_the_database(pool: PgPool) {
    let a = actors(&pool).await;
    let key = Some(&*a.owner.key);
    let mut b = a.bundle("device").await;
    let spare = a.bundle("spare").await;
    // A second circuit without a physical form.
    let plain = store_file(&a.http, key, "qasm3", "plain").await.ok();
    let circuit = json!({"circuit_hash":plain["sha256"],"fingerprint_scheme":"qasm3-sha256-v1",
        "fingerprint_artifact_id":plain["id"],"n_qubits":2,"n_clbits":2,"data":{"bound":true}});
    let again = [("idempotency-key", "plain")];
    let send = async |body: &Value| {
        let body = Body::Json(body.clone());
        a.http
            .send_with(key, "POST", "/circuits", body, &again)
            .await
    };
    let circuit_id = send(&circuit).await.id();
    b.ids.insert("plain", circuit_id.clone());
    b.ids
        .insert("plain file", plain["id"].as_str().unwrap().into());
    let old = submission(&a.http, &a.owner.key, &b.records()).await;
    b.digest = old["digest"].as_str().unwrap().into();
    let mut with_form = circuit;
    with_form["physical"] = json!({"scheme":"osr-physical-v1","hash":spare.form_hash,
        "artifact_id":spare.id("form"),"outputs":[null,null]});
    submit(&a.http, &a.owner.key, &mut b).await;

    // Through the API.
    let refused = send(&with_form).await;
    assert_eq!(refused.status, 409);
    assert!(
        refused.text.contains("cannot change any more"),
        "{refused:?}"
    );
    for id in b.records() {
        let answer = a
            .http
            .delete(key, &format!("/records/{id}?unused=true"))
            .await;
        assert_eq!(answer.status, 409);
        assert!(
            answer.text.contains("withdraw the request first"),
            "{answer:?}"
        );
    }
    // Deleting a private record that uses a pending one leaves the latter.
    let user = json!({"n_qubits":2,"backend":"device","counts":{"00":1},"calibration_id":b.id("calibrations")});
    let user = a.http.post(key, "/collections", user).await.id();
    let deleted = a
        .http
        .delete(key, &format!("/records/{user}?unused=true"))
        .await
        .ok();
    assert_eq!(deleted["deleted"], json!([user]));

    // Directly, with all the rights on the database.
    let (request, item, circuit) = (&b.request, b.id("collections"), &*circuit_id);
    let (form, form_hash, out) = (spare.id("form"), &spare.form_hash, spare.id("collections"));
    let (parent, source) = (spare.id("parent"), spare.id("sources"));
    let decided = "decided_at=now(),decided_by=owner_id";
    let attempts = [
        format!("DELETE FROM storage.records WHERE id='{item}'"),
        format!("DELETE FROM storage.collections WHERE id='{item}'"),
        format!(
            "INSERT INTO storage.circuit_forms(circuit_id,scheme,hash,artifact_id,outputs) VALUES('{circuit}','osr-physical-v1','{form_hash}','{form}','[]')"
        ),
        format!(
            "INSERT INTO storage.collection_parents(collection_id,parent_id) VALUES('{item}','{parent}')"
        ),
        format!(
            "INSERT INTO storage.collection_sources(collection_id,source_id,locator) VALUES('{item}','{source}','{{}}')"
        ),
        format!(
            "INSERT INTO storage.collection_chunks SELECT collection_id,7,payload,sha256,entries,shots,weight_sum FROM storage.collection_chunks WHERE collection_id='{item}'"
        ),
        format!("UPDATE storage.collections SET backend='other' WHERE id='{item}'"),
        format!("UPDATE storage.records SET published_at=now() WHERE id='{item}'"),
        format!("UPDATE storage.records SET published_at=now() WHERE id='{out}'"),
        format!("UPDATE storage.records SET publication_id=NULL WHERE id='{item}'"),
        format!("UPDATE storage.records SET publication_id='{request}' WHERE id='{out}'"),
        format!(
            "UPDATE storage.publications SET record_ids=record_ids||'{out}'::uuid WHERE id='{request}'"
        ),
        format!("UPDATE storage.publications SET note='other' WHERE id='{request}'"),
        format!("UPDATE storage.publications SET state='approved',{decided} WHERE id='{request}'"),
        format!("UPDATE storage.publications SET state='withdrawn',{decided} WHERE id='{request}'"),
        format!("DELETE FROM storage.publications WHERE id='{request}'"),
        "TRUNCATE storage.publications CASCADE".into(),
        // A request without its records.
        format!(
            "INSERT INTO storage.publications(id,owner_id,note,licence,confirms_rights,requested,record_ids,digest) \
            SELECT id,owner_id,'','CC-BY-4.0',TRUE,ARRAY[id],ARRAY[id],storage.digest(ARRAY[id]) FROM storage.records WHERE id='{form}'"
        ),
    ];
    for sql in attempts {
        let mut tx = pool.begin().await.unwrap();
        let done = sqlx::raw_sql(&sql).execute(&mut *tx).await;
        let done = match done {
            Ok(_) => tx.commit().await,
            Err(error) => Err(error),
        };
        let error = done.expect_err(&sql).into_database_error().expect(&sql);
        assert_eq!(error.code().as_deref(), Some("55000"), "{sql}: {error}");
    }
    // A list that misses what its records refer to is refused, and so is another digest.
    let file = spare.id("file");
    for (id, digest, accepted) in [
        (out, "storage.digest(ARRAY[id])", false),
        (file, "'0'", false),
        (file, "storage.digest(ARRAY[id])", true),
    ] {
        let mut tx = pool.begin().await.unwrap();
        for sql in [
            format!(
                "INSERT INTO storage.publications(id,owner_id,note,licence,confirms_rights,requested,record_ids,digest) \
                SELECT id,owner_id,'','CC-BY-4.0',TRUE,ARRAY[id],ARRAY[id],{digest} FROM storage.records WHERE id='{id}'"
            ),
            format!("UPDATE storage.records SET publication_id=id WHERE id='{id}'"),
        ] {
            sqlx::raw_sql(&sql).execute(&mut *tx).await.unwrap();
        }
        let end = sqlx::raw_sql("SET CONSTRAINTS ALL IMMEDIATE")
            .execute(&mut *tx)
            .await;
        assert_eq!(end.is_ok(), accepted, "{id} {digest}");
        if let Err(error) = end {
            assert!(
                error.to_string().contains("differs from its records"),
                "{error}"
            );
        }
        tx.rollback().await.unwrap();
    }

    let dumped = a
        .http
        .get(
            Some(&a.judge.key),
            &format!("/moderation/requests/{request}"),
        )
        .await
        .ok();
    assert_eq!(dumped["digest"], json!(b.digest));
    // Once the request is withdrawn, its owner can change everything again, and has to look again.
    a.http
        .post(key, &format!("/publications/{request}/withdraw"), json!({}))
        .await
        .ok();
    // The second list already has the document of the form, but not that the circuit has it.
    let both = [circuit_id, spare.id("form").into()];
    let same_list = submission(&a.http, &a.owner.key, &both).await;
    assert!(!send(&with_form).await.ok()["physical"].is_null());
    for outdated in [old, same_list] {
        let refused = a.http.post(key, "/publications", outdated).await;
        assert_eq!(refused.status, 409);
        assert!(refused.text.contains("preview them again"), "{refused:?}");
    }
    let new = submission(&a.http, &a.owner.key, &b.records()).await;
    let request = a.http.post(key, "/publications", new).await.ok();
    assert!(ids(&request["records"]).contains(spare.id("form")));
}

/// Wait until someone has the lock on decisions, or waits for it if it is not `granted`.
async fn decision_lock(pool: &PgPool, granted: bool) {
    let sql = "SELECT EXISTS(SELECT 1 FROM pg_locks l JOIN pg_database d ON d.oid=l.database \
               WHERE d.datname=current_database() AND l.locktype='advisory' AND l.granted=$1)";
    for _ in 0..3000 {
        let lock = sqlx::query_scalar(sql).bind(granted).fetch_one(pool);
        if lock.await.unwrap() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("no lock on decisions");
}
/// A request that is sent during a decision takes it into account.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn requests_wait_for_the_current_decision(pool: PgPool) {
    let a = actors(&pool).await;
    let b = a.bundle("device").await;
    let public = b.id("calibrations");
    a.publish(&a.owner, &[public]).await;
    let input = submission(&a.http, &a.owner.key, &[b.id("executions").to_owned()]).await;

    // As when a moderator withdraws what the request refers to.
    let mut tx = pool.begin().await.unwrap();
    for sql in [
        "SELECT pg_advisory_xact_lock(hashtext('osr moderation'))".into(),
        format!(
            "UPDATE storage.records SET withdrawn_at=now(),withdrawal_reason='x' WHERE id='{public}'"
        ),
    ] {
        sqlx::raw_sql(&sql).execute(&mut *tx).await.unwrap();
    }
    let decided = std::sync::atomic::AtomicBool::new(false);
    let decision = async {
        decision_lock(&pool, false).await;
        decided.store(true, std::sync::atomic::Ordering::SeqCst);
        tx.commit().await.unwrap();
    };
    let request = async {
        let key = Some(&*a.owner.key);
        let answer = a.http.post(key, "/publications", input).await;
        assert!(decided.load(std::sync::atomic::Ordering::SeqCst));
        answer
    };
    let ((), refused) = tokio::join!(decision, request);
    assert_eq!(refused.status, 409);
    assert!(refused.text.contains(public), "{refused:?}");
}

/// What was not approved is private again, for the moderators as well, and can be sent again.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn rejected_data_is_private_again(pool: PgPool) {
    let a = actors(&pool).await;
    let (owner, judge) = (Some(&*a.owner.key), Some(&*a.judge.key));
    let b = a.bundle("device").await;
    let item = b.id("collections");
    let request = a.request(&a.owner, &[item]).await.ok();
    let id = request["id"].as_str().unwrap();
    let review = format!("/moderation/requests/{id}");

    // One record is part of one pending request at most, even if it is not chosen.
    for chosen in [item, b.id("parent"), b.id("circuits")] {
        let body = json!({"records":[chosen]});
        let again = a.http.post(owner, "/publications/preview", body).await;
        assert_eq!(again.status, 409);
        assert!(again.text.contains(id), "{again:?}");
    }
    for bad in [
        json!({}),
        json!({"reason":""}),
        json!({"reason":" "}),
        json!({"reason":"x".repeat(4001)}),
    ] {
        let answer = a.http.post(judge, &format!("{review}/reject"), bad).await;
        assert!([400, 422].contains(&answer.status), "{answer:?}");
    }
    let rejected = a.decide(&request, "reject").await.ok();
    assert_eq!(rejected["state"], "rejected");
    for hidden in ["note", "records", "record_ids", "requested"] {
        assert!(rejected[hidden].is_null(), "{hidden}");
    }
    let mine = a.http.get(owner, &format!("/publications/{id}")).await.ok();
    assert_eq!(mine["reason"], "not enough metadata");
    assert_eq!(ids(&mine["records"]).len(), 10);
    let content = format!("{review}/content/collections/{item}");
    assert_eq!(a.status(Some(&a.judge), &content).await, 404);
    let state = a.http.get(owner, &format!("/records/{item}")).await.ok();
    assert_eq!(
        state["access"],
        json!({"state":"private","contributor":"owner","published_at":null})
    );

    // Neither decision can be taken twice.
    for decision in ["approve", "reject"] {
        assert_eq!(a.decide(&request, decision).await.status, 409);
    }
    let withdraw = format!("/publications/{id}/withdraw");
    assert_eq!(a.http.post(owner, &withdraw, json!({})).await.status, 409);

    // The owner can improve them, delete some, and ask again.
    let approved = a.publish(&a.owner, &[item]).await;
    assert_eq!(approved["state"], "approved");
    let solution = b.id("solutions");
    a.http
        .delete(owner, &format!("/records/{solution}"))
        .await
        .ok();
    let lists = [
        ("pending", 0),
        ("approved", 1),
        ("rejected", 1),
        ("withdrawn", 0),
    ];
    for (state, count) in lists {
        for (key, path) in [(owner, "/publications"), (judge, "/moderation/requests")] {
            let found = a.http.list(key, &format!("{path}?state={state}")).await;
            assert_eq!(found.len(), count, "{state}");
        }
    }
}

/// What a request must say, and its limits.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn requests_are_validated(pool: PgPool) {
    let a = actors(&pool).await;
    let key = Some(&*a.owner.key);
    let b = a.bundle("device").await;
    let theirs = bundle(&a.http, &a.other.key, "theirs").await;
    let good = submission(&a.http, &a.owner.key, &[b.id("collections").into()]).await;
    let long = "x".repeat(4001);
    for (field, value, status) in [
        ("licence", json!("MIT"), 400),
        ("licence", json!(null), 422),
        ("confirms_rights", json!(false), 400),
        ("confirms_rights", json!(null), 422),
        ("note", json!(long), 400),
        ("note", json!("a\u{0}b"), 400),
        ("records", json!([]), 400),
        ("records", json!(vec![Uuid::new_v4(); 1001]), 400),
        (
            "records",
            json!([b.id("collections"), theirs.id("artifacts")]),
            400,
        ),
        ("records", json!([Uuid::new_v4()]), 400),
        ("digest", json!("0"), 409),
        ("other", json!(1), 422),
    ] {
        let mut input = good.clone();
        input[field] = value;
        let answer = a.http.post(key, "/publications", input).await;
        // The library decides between the two for a body that it cannot read.
        let malformed = status == 422 && answer.status == 400;
        assert!(answer.status == status || malformed, "{field}: {answer:?}");
    }
    assert_eq!(a.http.list(key, "/publications").await.len(), 0);

    // Requests cannot bury those of the others.
    let mut last = Value::Null;
    for number in 0..100 {
        let file = store_file(&a.http, key, "text", &format!("{number}"))
            .await
            .ok();
        last = a
            .request(&a.owner, &[file["id"].as_str().unwrap()])
            .await
            .ok();
    }
    let full = a.request(&a.owner, &[b.id("collections")]).await;
    assert_eq!(full.status, 409);
    a.decide(&last, "reject").await.ok();
    a.request(&a.owner, &[b.id("collections")]).await.ok();

    // The records that the chosen ones refer to are counted.
    let many = "INSERT INTO storage.records(id,kind,owner_id,bytes) SELECT gen_random_uuid(),'collections',$1,1 FROM generate_series(1,10001) RETURNING id";
    let mut tx = pool.begin().await.unwrap();
    let parents: Vec<Uuid> = sqlx::query_scalar(many)
        .bind(a.other.id)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    let copy = "INSERT INTO storage.collections SELECT (jsonb_populate_record(c,jsonb_build_object('id',p,'circuit_id',NULL,\
        'execution_id',NULL,'calibration_id',NULL,'problem_id',NULL))).* FROM storage.collections c, unnest($1::uuid[]) p WHERE c.id=$2::uuid";
    sqlx::query(copy)
        .bind(&parents)
        .bind(theirs.id("parent"))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let other = Some(&*a.other.key);
    let mut children = Vec::new();
    for parents in parents.chunks(1000) {
        let child = json!({"n_qubits":2,"backend":"x","counts":{"00":1},"parents":parents});
        children.push(a.http.post(other, "/collections", child).await.id());
    }
    let children: Vec<&str> = children.iter().map(String::as_str).collect();
    let body = json!({"records": children});
    let refused = a.http.post(other, "/publications/preview", body).await;
    assert_eq!(refused.status, 400);
    assert!(
        refused.text.contains("at most 10000 records"),
        "{refused:?}"
    );
    let start = std::time::Instant::now();
    let request = a.request(&a.other, &children[..9]).await.ok();
    assert_eq!(request["n_records"], 9009);
    let approved = a.decide(&request, "approve").await.ok();
    assert_eq!(approved["n_records"], 9009);
    println!(
        "9009 records submitted and approved in {:?}",
        start.elapsed()
    );
}

/// Both servers of a race, each with its own connections.
async fn servers(pool: &PgPool) -> [Http; 2] {
    let options = pool.connect_options();
    let mut servers = Vec::new();
    for _ in 0..2 {
        let pool = PgPool::connect_with((*options).clone()).await.unwrap();
        servers.push(Http::new(&Database::new(pool)));
    }
    servers.try_into().unwrap_or_else(|_| panic!())
}

/// One decision per request, whoever is first, and all its records follow it.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn decisions_are_taken_once(pool: PgPool) {
    let a = actors(&pool).await;
    let second = account(&a.db, "second judge", Role::Moderator).await;
    let [one, two] = servers(&pool).await;
    let mut races = [Race::new(), Race::new(), Race::new()];
    for round in 0..24 {
        let race = &mut races[round % 3];
        let mut b = a.bundle(&format!("device {round}")).await;
        submit(&a.http, &a.owner.key, &mut b).await;
        let approve = json!({"digest":b.digest});
        let path = |what: &str| format!("/moderation/requests/{}/{what}", b.request);
        let (judge, second) = (Some(&*a.judge.key), Some(&*second.key));
        let withdraw = format!("/publications/{}/withdraw", b.request);
        let (approve_path, reject_path) = (path("approve"), path("reject"));
        let against = async {
            race.second().await;
            match round % 3 {
                0 => two.post(second, &approve_path, approve.clone()).await,
                1 => two.post(second, &reject_path, json!({"reason":"no"})).await,
                _ => two.post(Some(&a.owner.key), &withdraw, json!({})).await,
            }
        };
        // Give each side a chance to be first.
        let first = async {
            race.first().await;
            one.post(judge, &approve_path, approve.clone()).await
        };
        let (first, against) = tokio::join!(first, against);
        let mut statuses = [first.status, against.status];
        let approved = first.status == 200 || round % 3 == 0;
        race.end(first.status == 200);
        statuses.sort();
        assert_eq!(statuses, [200, 409], "{first:?} {against:?}");
        let all: BTreeSet<_> = b.records().into_iter().collect();
        let public = public(&pool).await;
        match approved {
            true => assert!(all.is_subset(&public)),
            false => assert!(all.is_disjoint(&public)),
        }
        let logged: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM storage.moderation_log WHERE publication_id=$1::uuid",
        )
        .bind(&b.request)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(logged, 1);
    }
    for race in races {
        race.check_both_orders();
    }
}

/// A record is either deleted or submitted, and never submitted without what it refers to.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn deletion_and_submission_are_ordered(pool: PgPool) {
    let a = actors(&pool).await;
    let key = Some(&*a.owner.key);
    let [one, two] = servers(&pool).await;
    let mut race = Race::new();
    for round in 0..16 {
        let b = a.bundle(&format!("device {round}")).await;
        let input = submission(&a.http, &a.owner.key, &[b.id("collections").into()]).await;
        let path = format!("/records/{}?unused=true", b.id("collections"));
        let submitting = async {
            race.first().await;
            one.post(key, "/publications", input).await
        };
        let deleting = async {
            race.second().await;
            two.delete(key, &path).await
        };
        let (sent, removed) = tokio::join!(submitting, deleting);
        race.end(sent.status == 200);
        match (sent.status, removed.status) {
            (200, 409) => {
                let request = sent.ok();
                assert_eq!(ids(&request["records"]).len(), 10);
                a.decide(&request, "approve").await.ok();
            }
            (400, 200) => {}
            _ => panic!("{sent:?} {removed:?}"),
        }
    }
    race.check_both_orders();
}

/// The key and the account of the owner and of the moderator are checked again when it matters.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn accounts_can_change_while_a_request_waits(pool: PgPool) {
    let a = actors(&pool).await;
    let b = a.bundle("device").await;
    let request = a.request(&a.owner, &[b.id("collections")]).await.ok();
    a.db.set_active(a.owner.id, false).await.unwrap();
    let refused = a.decide(&request, "approve").await;
    assert_eq!(refused.status, 409);
    assert!(refused.text.contains("is disabled"), "{refused:?}");
    a.db.set_active(a.owner.id, true).await.unwrap();

    // A moderator can decide about their own request, and everyone can see it.
    a.db.set_role(a.owner.id, Role::Moderator).await.unwrap();
    let path = format!(
        "/moderation/requests/{}/approve",
        request["id"].as_str().unwrap()
    );
    let body = json!({"digest":request["digest"],"reason":"calibration run"});
    let approved = a.http.post(Some(&a.owner.key), &path, body).await.ok();
    assert_eq!(approved["decided_by_contributor"], true);
    let shown = a
        .http
        .get(None, &format!("/collections/{}", b.id("collections")))
        .await
        .ok();
    assert_eq!(shown["access"]["approved_by_contributor"], true);
    let log = a.http.get(Some(&a.judge.key), "/moderation/log").await.ok();
    let line = &log["items"][0];
    assert_eq!(
        (&line["actor"], &line["own_request"]),
        (&json!("owner"), &json!(true))
    );
    assert_eq!(line["reason"], "calibration run");

    // Without the role, there is nothing left of its rights.
    let request = a.request(&a.owner, &[b.id("solutions")]).await.ok();
    a.db.set_role(a.owner.id, Role::User).await.unwrap();
    let review = format!("/moderation/requests/{}", request["id"].as_str().unwrap());
    for path in [
        &*review,
        "/moderation/requests",
        "/moderation/log",
        "/moderation/requests/x",
    ] {
        let refused = a.http.get(Some(&a.owner.key), path).await;
        assert_eq!(refused.status, 403);
        assert!(refused.text.contains("only for moderators"));
    }
}

/// The log and the decided requests only grow, even for the owner of the database.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn the_log_is_append_only(pool: PgPool) {
    let a = actors(&pool).await;
    let b = a.bundle("device").await;
    a.publish(&a.owner, &[b.id("collections")]).await;
    let taken_back = a.request(&a.owner, &[b.id("solutions")]).await.ok();
    let path = format!(
        "/publications/{}/withdraw",
        taken_back["id"].as_str().unwrap()
    );
    a.http.post(Some(&a.owner.key), &path, json!({})).await.ok();
    a.retract(&[b.id("collections")], false).await.ok();
    for sql in [
        "UPDATE storage.moderation_log SET reason='x'",
        "DELETE FROM storage.moderation_log",
        "TRUNCATE storage.moderation_log",
        "UPDATE storage.publications SET state='pending',decided_at=NULL,decided_by=NULL",
        "UPDATE storage.publications SET reason='x'",
        "DELETE FROM storage.publications",
        "UPDATE storage.records SET withdrawn_at=NULL,withdrawal_reason=NULL WHERE withdrawn_at IS NOT NULL",
        "UPDATE storage.records SET withdrawal_reason='x' WHERE withdrawn_at IS NOT NULL",
        "UPDATE storage.records SET published_at=now() WHERE published_at IS NOT NULL",
        "UPDATE storage.records SET published_at=NULL WHERE published_at IS NOT NULL",
        "DELETE FROM storage.records WHERE published_at IS NOT NULL",
    ] {
        let error = sqlx::raw_sql(sql).execute(&pool).await.expect_err(sql);
        let code = error
            .into_database_error()
            .expect(sql)
            .code()
            .unwrap()
            .into_owned();
        assert_eq!(code, "55000", "{sql}");
    }
    let log = a.http.get(Some(&a.judge.key), "/moderation/log").await.ok();
    let items = log["items"].as_array().unwrap();
    let lines: Vec<_> = items
        .iter()
        .map(|l| (l["action"].as_str().unwrap(), l["actor"].as_str().unwrap()))
        .collect();
    assert_eq!(
        lines,
        [
            ("withdraw", "judge"),
            ("cancel", "owner"),
            ("approve", "judge")
        ]
    );
    assert_eq!(items[0]["record_ids"], json!([b.id("collections")]));
    assert_eq!(items[0]["reason"], "wrong device");
    assert_eq!(a.db.moderation_log(2).await.unwrap().len(), 2);
}

/// Records that stay public can refer to one that was withdrawn.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn what_refers_to_a_withdrawn_record_stays_readable(pool: PgPool) {
    let a = actors(&pool).await;
    let b = a.bundle("device").await;
    let item = b.id("collections");
    a.publish(&a.owner, &[item]).await;
    let readers = [None, Some(&a.owner), Some(&a.other), Some(&a.judge)];
    let shots = json!({"backend":"device","circuit_hash":b.circuit_hash,"n_qubits":2,"shots":1,
        "sampler_options":options()});
    let circuit = b.id("circuits");
    let by_circuit = format!("/collections?circuit_id={circuit}");

    // The moderator is told what else would be affected, and has to choose.
    let refused = a.retract(&[circuit], false).await;
    assert_eq!(refused.status, 409);
    assert!(refused.text.contains(item) && refused.text.contains(b.id("executions")));
    assert_eq!(a.status(None, &format!("/circuits/{circuit}")).await, 200);
    let done = a.retract(&[circuit], true).await.ok();
    assert_eq!(ids(&done["dependents"]), set(&[item, b.id("executions")]));

    for reader in readers {
        let key = reader.map(|user| &*user.key);
        // The record itself says why.
        for path in [
            format!("/circuits/{circuit}"),
            format!("/records/{circuit}"),
        ] {
            let gone = a.http.get(key, &path).await;
            assert_eq!(gone.status, 410, "{path}");
            assert_eq!(gone.json()["reason"], "wrong device");
            assert!(!gone.text.contains(&b.circuit_hash));
        }
        // What refers to it is unchanged, and still found by this reference.
        for path in paths("collections", item) {
            assert_eq!(a.status(reader, &path).await, 200, "{path}");
        }
        let stored = a.http.get(key, &format!("/collections/{item}")).await.ok();
        assert_eq!(stored["circuit_id"], json!(circuit));
        assert_eq!(a.http.list(key, &by_circuit).await, [item]);
        assert_eq!(a.http.list(key, "/circuits").await, [""; 0]);
        // Shots of a circuit that was withdrawn are not reused.
        let sample = a.http.post(key, "/cache/sample", shots.clone()).await.ok();
        assert_eq!(
            (&sample["hit"], &sample["available_shots"]),
            (&json!(false), &json!(0))
        );
        // Nothing new can refer to it, whoever asks.
        let Some(key) = key else { continue };
        let new = json!({"n_qubits":2,"backend":"x","counts":{"00":1},"circuit_id":circuit,
            "circuit_hash":b.circuit_hash});
        assert_eq!(
            a.http.post(Some(key), "/collections", new).await.status,
            400
        );
    }
    // Its content stays in the database, for the operator.
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM storage.circuits WHERE id=$1::uuid")
        .bind(circuit)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(kept, 1);

    // The owner sees it in the request, without its content.
    let requests = a.http.list(Some(&a.owner.key), "/publications").await;
    let path = format!("/publications/{}", requests[0]);
    let request = a.http.get(Some(&a.owner.key), &path).await.ok();
    assert_eq!(request["records"].as_array().unwrap().len(), 9);
    assert_eq!(request["withdrawn_records"][0]["id"], json!(circuit));
    assert_eq!(request["withdrawn_records"][0]["reason"], "wrong device");

    // Twice, or with a record that is not public: nothing happens.
    let solution = b.id("solutions");
    for list in [vec![circuit], vec![item, solution], vec![item, circuit]] {
        assert_eq!(a.retract(&list, true).await.status, 400);
    }
    assert_eq!(a.status(None, &format!("/collections/{item}")).await, 200);
    let done = a.retract(&[item], false).await.ok();
    let left = [
        "sources",
        "problems",
        "calibrations",
        "executions",
        "parent",
    ];
    assert_eq!(
        ids(&done["references_still_public"]),
        set(&left.map(|kind| b.id(kind)))
    );
    for path in paths("collections", item) {
        assert_eq!(a.status(None, &path).await, 410, "{path}");
    }
    assert_eq!(a.http.list(None, &by_circuit).await, [""; 0]);
}

/// The private records of an account can refer to a public record of another one.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn private_records_survive_the_withdrawal_of_what_they_use(pool: PgPool) {
    let a = actors(&pool).await;
    let b = a.bundle("device").await;
    let (problem, item) = (b.id("problems"), b.id("collections"));
    let approved = a.publish(&a.owner, &[item]).await;
    let other = Some(&*a.other.key);
    let mine = |backend: &str| json!({"n_qubits":2,"backend":backend,"counts":{"00":1},"problem_id":problem});
    let first = a.http.post(other, "/collections", mine("first")).await.id();
    let second = a
        .http
        .post(other, "/collections", mine("second"))
        .await
        .id();
    let request = a.request(&a.other, &[&first]).await.ok();
    // What is already public is not part of the request, but the moderator is told.
    assert_eq!(ids(&request["records"]), set(&[&first]));
    assert_eq!(request["public_references"], json!([problem]));

    // The moderator is not told that private records use it, only about the public ones.
    let refused = a.retract(&[problem], false).await;
    assert!(refused.text.contains(item));
    assert!(!refused.text.contains(&first) && !refused.text.contains(&second));
    let all: Vec<String> = ids(&approved["record_ids"]).into_iter().collect();
    let all: Vec<&str> = all.iter().map(String::as_str).collect();
    let done = a.retract(&all, false).await.ok();
    assert_eq!(done["dependents"], json!([]));

    // Too late to approve it: it would refer to something that nobody can read.
    let refused = a.decide(&request, "approve").await;
    assert_eq!(refused.status, 409);
    assert!(
        refused.text.contains(problem) && refused.text.contains("withdrawn"),
        "{refused:?}"
    );
    assert_eq!(a.status(None, &format!("/collections/{first}")).await, 404);
    a.decide(&request, "reject").await.ok();

    for id in [&first, &second] {
        let found = a.http.get(other, &format!("/collections/{id}")).await.ok();
        assert_eq!(found["problem_id"], json!(problem));
        assert_eq!(a.status(Some(&a.other), &format!("/shots/{id}")).await, 200);
        let body = json!({"records":[id]});
        let refused = a.http.post(other, "/publications/preview", body).await;
        assert_eq!(refused.status, 409);
        assert!(refused.text.contains(problem) && refused.text.contains("withdrawn"));
    }
    assert_eq!(
        a.http
            .list(other, &format!("/collections?problem_id={problem}"))
            .await
            .len(),
        2
    );
    a.http
        .delete(other, &format!("/records/{first}?unused=true"))
        .await
        .ok();
    assert_eq!(
        a.status(Some(&a.other), &format!("/collections/{first}"))
            .await,
        404
    );
}

/// The same race on two servers: nothing public ever refers to a record withdrawn before.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn withdrawal_and_new_references_are_ordered(pool: PgPool) {
    let a = actors(&pool).await;
    let [one, two] = servers(&pool).await;
    let other = Some(&*a.other.key);
    let mut race = Race::new();
    for round in 0..16 {
        let b = a.bundle(&format!("device {round}")).await;
        let calibration = b.id("calibrations");
        a.publish(&a.owner, &[calibration]).await;
        let user =
            json!({"n_qubits":2,"backend":b.name,"counts":{"00":1},"calibration_id":calibration});
        let user = a.http.post(other, "/collections", user).await.id();
        let input = submission(&a.http, &a.other.key, std::slice::from_ref(&user)).await;
        let withdraw = json!({"records":[calibration],"reason":"no"});
        let judge = Some(&*a.judge.key);
        let approving = async {
            let sent = one.post(other, "/publications", input).await;
            if sent.status != 200 {
                return sent;
            }
            let request = sent.ok();
            let path = format!(
                "/moderation/requests/{}/approve",
                request["id"].as_str().unwrap()
            );
            one.post(judge, &path, json!({"digest":request["digest"]}))
                .await
        };
        let withdrawing = async {
            race.second().await;
            two.post(judge, "/moderation/withdrawals", withdraw).await
        };
        let (approved, withdrawn) = tokio::join!(approving, withdrawing);
        // Each refuses if the other one was first.
        let mut statuses = [approved.status, withdrawn.status];
        statuses.sort();
        assert_eq!(statuses, [200, 409], "{approved:?} {withdrawn:?}");
        let public = public(&pool).await.contains(&user);
        assert_eq!(public, approved.status == 200);
        race.end(public);
    }
    race.check_both_orders();
}

/// The same, at the worst moment: the approval has started when the withdrawal arrives.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn a_decision_waits_for_the_one_before(pool: PgPool) {
    let a = actors(&pool).await;
    let [one, two] = servers(&pool).await;
    let b = a.bundle("device").await;
    let problem = b.id("problems");
    a.publish(&a.owner, &[problem]).await;
    let user = json!({"n_qubits":2,"backend":"x","counts":{"00":1},"problem_id":problem});
    let user = a
        .http
        .post(Some(&a.other.key), "/collections", user)
        .await
        .id();
    let request = a.request(&a.other, &[&user]).await.ok();
    let second = account(&a.db, "second judge", Role::Moderator).await;

    // The approval has to wait for the account of the contributor.
    let mut busy = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM storage.accounts WHERE id=$1 FOR UPDATE")
        .bind(a.other.id)
        .execute(&mut *busy)
        .await
        .unwrap();
    let path = format!(
        "/moderation/requests/{}/approve",
        request["id"].as_str().unwrap()
    );
    let approve = json!({"digest":request["digest"]});
    let withdraw = json!({"records":[problem],"reason":"no"});
    let second = Some(&*second.key);
    let approving = one.post(Some(&a.judge.key), &path, approve);
    let withdrawing = async {
        decision_lock(&pool, true).await;
        two.post(second, "/moderation/withdrawals", withdraw).await
    };
    let release = async {
        decision_lock(&pool, false).await;
        busy.rollback().await.unwrap();
    };
    let (approved, withdrawn, ()) = tokio::join!(approving, withdrawing, release);
    assert_eq!(approved.status, 200, "{approved:?}");
    // It knows of the record that has just become public.
    assert_eq!(withdrawn.status, 409, "{withdrawn:?}");
    assert!(withdrawn.text.contains(&user));
}

/// A correction of a public result replaces it for the others once it is approved.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn corrections_wait_for_their_approval(pool: PgPool) {
    let a = actors(&pool).await;
    let b = a.bundle("device").await;
    let old = b.id("collections");
    a.publish(&a.owner, &[old]).await;
    let new = json!({"n_qubits":2,"backend":"device","counts":{"00":7},"supersedes_id":old,
        "circuit_hash":b.circuit_hash,"circuit_association":"confirmed","sampler_options":options()});
    let new = a
        .http
        .post(Some(&a.owner.key), "/collections", new)
        .await
        .id();
    let shots = json!({"backend":"device","circuit_hash":b.circuit_hash,"n_qubits":2,"shots":1,
        "sampler_options":options()});
    let current = async |user: Option<&User>| {
        let key = user.map(|user| &*user.key);
        let listed = a.http.list(key, "/collections?backend=device").await;
        let sample = a.http.post(key, "/cache/sample", shots.clone()).await.ok();
        let shown = [old, &new].map(|id| listed.iter().any(|found| found == id));
        assert_ne!(shown[0], shown[1]);
        (shown[1], sample["available_shots"].as_i64().unwrap())
    };
    let others = [None, Some(&a.other), Some(&a.judge)];
    let request = a.request(&a.owner, &[&new]).await.ok();
    assert_eq!(
        request["records"][0]["summary"]["supersedes_id"],
        json!(old)
    );
    for reader in others {
        assert_eq!(current(reader).await, (false, 10));
    }
    assert_eq!(current(Some(&a.owner)).await, (true, 7));
    a.decide(&request, "approve").await.ok();
    for reader in others {
        assert_eq!(current(reader).await, (true, 7));
        // The earlier version keeps its address.
        assert_eq!(a.status(reader, &format!("/collections/{old}")).await, 200);
    }
    // Withdrawing the correction brings the earlier version back, and the moderator is told.
    let done = a.retract(&[&new], false).await.ok();
    assert_eq!(done["current_again"], json!([old]));
    for reader in others {
        assert_eq!(current(reader).await, (false, 10));
    }
}

/// Records from before accounts existed can become public without an owner, and nothing else can.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn the_operator_publishes_records_without_an_owner(pool: PgPool) {
    let a = actors(&pool).await;
    let old = a.bundle("old").await;
    let kept = a.bundle("kept").await;
    let mut tx = pool.begin().await.unwrap();
    let forget = "UPDATE storage.records SET owner_id=NULL WHERE id<>ALL($1)";
    let keep: Vec<Uuid> = kept
        .records()
        .iter()
        .map(|id| id.parse().unwrap())
        .collect();
    sqlx::raw_sql("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(forget)
        .bind(&keep)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let item = Unowned::Records(vec![old.id("collections").parse().unwrap()]);
    for reason in ["", " "] {
        assert!(a.db.publish(&item, reason).await.is_err());
    }
    let owned = Unowned::Records(vec![keep[0]]);
    assert!(a.db.publish(&owned, "no").await.is_err());
    assert_eq!(a.db.publish(&item, "known sources").await.unwrap(), 10);
    let shown = a
        .http
        .get(None, &format!("/collections/{}", old.id("collections")))
        .await
        .ok();
    assert_eq!(shown["access"]["contributor"], json!(null));
    assert_eq!(shown["access"]["state"], "public");
    assert_eq!(
        a.status(None, &format!("/solutions/{}", old.id("solutions")))
            .await,
        404
    );
    assert_eq!(a.db.publish(&Unowned::All, "the rest").await.unwrap(), 1);
    assert!(a.db.publish(&Unowned::All, "nothing left").await.is_err());
    assert!(a.db.assign(a.other.id, &item).await.is_err());
    assert_eq!(public(&pool).await, old.records().into_iter().collect());
    let log = a.http.get(Some(&a.judge.key), "/moderation/log").await.ok();
    let line = &log["items"][1];
    assert_eq!(
        (&line["action"], &line["actor"]),
        (&json!("publish"), &json!(null))
    );
    assert_eq!(line["reason"], "known sources");
    // Like any public record, it can be withdrawn.
    a.retract(&[old.id("collections")], false).await.ok();
    assert_eq!(
        a.status(None, &format!("/collections/{}", old.id("collections")))
            .await,
        410
    );
}

/// Tables of the database where a text is, as text or as bytes.
async fn traces(pool: &PgPool, text: &str) -> BTreeSet<String> {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT tablename::text FROM pg_tables WHERE schemaname IN ('storage','public','visible')",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let hex: String = text.bytes().map(|byte| format!("{byte:02x}")).collect();
    let mut found = BTreeSet::new();
    for table in tables {
        let sql = format!(
            "SELECT EXISTS(SELECT 1 FROM storage.{table} t WHERE t::text LIKE $1 OR t::text LIKE $2)"
        );
        let sql = match &*table {
            "_sqlx_migrations" => continue,
            _ => sql,
        };
        let query = sqlx::query_scalar(&sql).bind(format!("%{text}%"));
        if query
            .bind(format!("%{hex}%"))
            .fetch_one(pool)
            .await
            .unwrap()
        {
            found.insert(table);
        }
    }
    found
}

/// An erasure leaves nothing of the content, in any table, and nothing else changes.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn erased_content_is_nowhere(pool: PgPool) {
    let a = actors(&pool).await;
    let owner = Some(&*a.owner.key);
    let mut b = a.bundle("personal").await;
    let mut kept = a.bundle("harmless").await;
    let key = [("idempotency-key", "a personal key")];
    let body = Body::Json(json!({"backend":"device","data":{}}));
    let keyed = a
        .http
        .send_with(owner, "POST", "/calibrations", body, &key)
        .await
        .id();
    a.http
        .delete(owner, &format!("/uploads/{}", b.id("upload")))
        .await;
    b.ids.remove("upload");
    b.ids.insert("keyed", keyed.clone());
    b.digest = submission(&a.http, &a.owner.key, &b.records()).await["digest"]
        .as_str()
        .unwrap()
        .into();
    publish(&a.http, &a.owner.key, &a.judge.key, &mut b).await;
    publish(&a.http, &a.owner.key, &a.judge.key, &mut kept).await;
    assert!(traces(&pool, "personal").await.len() > 10);
    let all: Vec<Uuid> = b.records().iter().map(|id| id.parse().unwrap()).collect();
    // One of them was withdrawn before, for a reason that stays.
    a.retract(&[&keyed], false).await.ok();

    // Nothing happens without a confirmation.
    let shown = a.db.erase(&all, "legal request", false).await.unwrap();
    assert_eq!(shown.records.len(), all.len());
    assert!(shown.dependents.is_empty() && shown.references.is_empty());
    assert_eq!(a.status(None, "/health").await, 200);
    let path = format!("/collections/{}", b.id("collections"));
    assert_eq!(a.status(None, &path).await, 200);

    a.db.erase(&all, "legal request", true).await.unwrap();
    // What its owner wrote about the request is not a record.
    assert_eq!(
        traces(&pool, "personal").await,
        set(&["publications"]),
        "content is left"
    );
    for id in b.records() {
        for reader in [None, Some(&a.owner), Some(&a.judge)] {
            let answer = a
                .http
                .get(reader.map(|u| &*u.key), &format!("/records/{id}"))
                .await;
            let why = if id == keyed {
                "wrong device"
            } else {
                "legal request"
            };
            assert_eq!(
                (answer.status, &answer.json()["reason"]),
                (410, &json!(why))
            );
        }
    }
    let other = format!("/collections/{}", kept.id("collections"));
    assert_eq!(a.status(None, &other).await, 200);
    assert_eq!(a.http.list(None, "/collections").await.len(), 2);
    let request = a
        .http
        .get(owner, &format!("/publications/{}", b.request))
        .await
        .ok();
    assert_eq!(request["records"], json!([]));
    assert_eq!(ids(&request["withdrawn_records"]).len(), all.len());
    let log = a.http.get(Some(&a.judge.key), "/moderation/log").await.ok();
    assert_eq!(log["items"][0]["action"], "erase");
    assert_eq!(log["items"][0]["actor"], json!(null));

    // Only once, and only public records.
    let private = a.bundle("private").await.id("collections").parse().unwrap();
    for id in [all[0], private, Uuid::new_v4()] {
        let refused = a.db.erase(&[id], "again", true).await.unwrap_err();
        assert!(refused.to_string().contains("is not public"), "{refused}");
    }
    assert!(a.db.erase(&all, " ", true).await.is_err());
}

/// The records that refer to an erased one stay as they are, like after a withdrawal.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn records_survive_the_erasure_of_what_they_use(pool: PgPool) {
    let a = actors(&pool).await;
    let mut b = a.bundle("device").await;
    publish(&a.http, &a.owner.key, &a.judge.key, &mut b).await;
    let circuit = b.id("circuits");
    let mine = json!({"n_qubits":2,"backend":"device","counts":{"00":1},"circuit_id":circuit,
        "circuit_hash":b.circuit_hash});
    let key = Some(&*a.other.key);
    let mine = a.http.post(key, "/collections", mine).await.id();
    let path = format!("/collections/{}", b.id("collections"));
    let before = a.http.get(None, &path).await.ok();

    let id: Uuid = circuit.parse().unwrap();
    let erasure = a.db.erase(&[id], "legal request", true).await.unwrap();
    let mut dependents = [b.id("collections"), b.id("executions")];
    dependents.sort();
    let found: Vec<_> = erasure.dependents.iter().map(Uuid::to_string).collect();
    assert_eq!(found, dependents, "private records are not mentioned");
    assert_eq!(erasure.references.len(), 3); // problem, fingerprint and form
    assert_eq!(a.http.get(None, &path).await.ok(), before);
    assert_eq!(a.status(None, &format!("{path}/chunks/0")).await, 200);
    assert_eq!(a.status(None, &format!("/circuits/{circuit}")).await, 410);
    let using = format!("/collections?circuit_id={circuit}");
    assert_eq!(a.http.list(None, &using).await, [b.id("collections")]);
    assert_eq!(
        a.status(Some(&a.other), &format!("/collections/{mine}"))
            .await,
        200
    );
    let sample = json!({"backend":"device","circuit_hash":b.circuit_hash,"n_qubits":2,"shots":1,
        "sampler_options":options()});
    let sample = a.http.post(None, "/cache/sample", sample).await.ok();
    assert_eq!(sample["available_shots"], 0);

    // Nobody can fill the place that is left, undo the erasure, or erase what is public.
    let public = b.id("problems");
    for (sql, code) in [
        (
            format!("UPDATE storage.records SET erased_at=NULL WHERE id='{circuit}'"),
            "55000",
        ),
        (
            format!("UPDATE storage.records SET erased_at=now() WHERE id='{circuit}'"),
            "55000",
        ),
        (
            format!("UPDATE storage.records SET erased_at=now() WHERE id='{public}'"),
            "23514",
        ),
        (
            format!("DELETE FROM storage.records WHERE id='{circuit}'"),
            "55000",
        ),
        (
            format!("DELETE FROM storage.problems WHERE id='{public}'"),
            "55000",
        ),
        (
            format!(
                "INSERT INTO storage.circuits SELECT '{circuit}',circuit_hash,'x',artifact_id,1,1 \
                FROM (SELECT repeat('a',64) circuit_hash, id artifact_id FROM storage.artifacts LIMIT 1) x"
            ),
            "55000",
        ),
    ] {
        let error = sqlx::raw_sql(&sql).execute(&pool).await.expect_err(&sql);
        let error = error.into_database_error().expect(&sql);
        assert_eq!(error.code().as_deref(), Some(code), "{sql}: {error}");
    }
    // A reference must still be to a record of the right kind.
    let wrong = json!({"n_qubits":2,"backend":"device","counts":{"00":1},"parents":[public]});
    let refused = a.http.post(key, "/collections", wrong).await;
    assert_eq!(
        (refused.status, refused.json()["error"].as_str().unwrap()),
        (400, "unknown parent_id")
    );
}
