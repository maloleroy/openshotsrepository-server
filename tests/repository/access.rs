//! Private records: what other callers can find out, deletion, storage, keys.
use crate::common::*;
use osr_server::{
    access::{Audience, Database, RECORD_BYTES, Role},
    keys::KeyInput,
};
use serde_json::{Value as Json, json};
use sqlx::{PgPool, Row};
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
};
use uuid::Uuid;

/// Replace what differs between two runs of the same requests: IDs, dates and cursors, by the
/// order in which they appear.
fn neutral(answers: &[Answer], names: &[(&str, &str)]) -> Vec<Answer> {
    let mut seen: Vec<String> = Vec::new();
    let mut replace = |word: &str| {
        let digits = word.chars().filter(char::is_ascii_digit).count();
        let looks_random = word.parse::<Uuid>().is_ok()
            || word.len() > 40 && word.contains('.')
            || word.starts_with("20") && word.contains('T') && digits > 13;
        if !looks_random {
            return word.to_owned();
        }
        let index = seen.iter().position(|old| old == word);
        let index = index.unwrap_or_else(|| {
            seen.push(word.into());
            seen.len() - 1
        });
        format!("<{index}>")
    };
    answers
        .iter()
        .map(|answer| {
            let mut answer = answer.clone();
            // It follows from the text, where dates have a variable length.
            answer.headers.retain(|(name, _)| name != "content-length");
            answer.text = answer
                .text
                .split('"')
                .map(&mut replace)
                .collect::<Vec<_>>()
                .join("\"");
            for (name, neutral) in names {
                answer.text = answer.text.replace(name, neutral);
            }
            answer
        })
        .collect()
}

/// Everything that a caller can try about content that it knows, without an ID.
async fn probe(http: &Http, key: Option<&str>, name: &str, victim: &Bundle) -> Vec<Answer> {
    let mut answers = Vec::new();
    let with_options = serde_json::to_string(&options()).unwrap();
    for path in [
        "/collections".into(),
        format!("/collections?backend={name}"),
        format!("/collections?circuit_hash={}", victim.circuit_hash),
        format!("/collections?physical_hash={}", victim.form_hash),
        format!(
            "/collections?include_superseded=true&n_qubits=2&sampler_options={}",
            with_options
                .replace('"', "%22")
                .replace('{', "%7B")
                .replace('}', "%7D")
        ),
        format!("/shots?backend={name}"),
        "/problems?kind=maxcut".into(),
        format!("/problems?canonical_hash={}", victim.canonical_hash),
        format!("/circuits?circuit_hash={}", victim.circuit_hash),
        format!("/circuits?physical_hash={}", victim.form_hash),
        "/sources".into(),
        "/solutions?status=optimal".into(),
        format!("/calibrations?backend={name}"),
        format!("/executions?backend={name}"),
        "/records".into(),
        "/uploads".into(),
        "/account".into(),
    ] {
        answers.push(http.get(key, &path).await);
    }
    // Cached runs, by their exact circuit.
    let shots = json!({"backend":name,"circuit_hash":victim.circuit_hash,"n_qubits":2,"shots":1,
        "sampler_options":options()});
    answers.push(http.post(key, "/cache/sample", shots).await);
    // The same bytes, with the same and with another description.
    for format in ["qasm3", "other"] {
        answers.push(store_file(http, key, format, &format!("circuit {name}")).await);
    }
    // The same idempotency keys, for the same and for other content.
    for (path, body) in [
        ("/calibrations", json!({"backend":name})),
        ("/calibrations", json!({"backend":"other"})),
        (
            "/collections",
            json!({"n_qubits":2,"backend":name,"counts":{"00":1}}),
        ),
        (
            "/collections",
            json!({"n_qubits":2,"backend":name,"counts":{"00":2}}),
        ),
        ("/uploads", json!({"n_qubits":2,"backend":name})),
    ] {
        let headers = [("Idempotency-Key", name)];
        let sent = http.send_with(key, "POST", path, Body::Json(body), &headers);
        answers.push(sent.await);
    }
    // A problem equivalent to the private one: the list, the mappings and the `complete` flag.
    let problem = http.post(key, "/problems", equivalent_problem()).await;
    answers.push(problem.clone());
    if problem.status == 200 {
        let path = format!("/problems/{}/equivalents", problem.id());
        answers.push(http.get(key, &path).await);
        answers.push(http.get(key, "/account").await);
    }
    // Pages: neither the number of records nor the place where a page stops.
    let mut path = "/collections?limit=1".to_owned();
    for _ in 0..3 {
        let page = http.get(key, &path).await;
        answers.push(page.clone());
        let Some(cursor) = page.json()["next_cursor"].as_str().map(str::to_owned) else {
            break;
        };
        path = format!("/collections?limit=1&cursor={cursor}");
    }
    answers
}
fn equivalent_problem() -> Json {
    json!({"kind":"maxcut","n_variables":3,"data":{"edges":[[0,2,7],[1,2,3]]}})
}

/// The same requests give the same answers before and after someone stores private records.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn private_records_change_nothing_for_others(pool: PgPool) {
    let db = Database::new(pool.clone());
    let http = Http::new(&db);
    let victim = account(&db, "victim", Role::User).await;
    // What the requests look for, as if it was known from elsewhere.
    let content = {
        let scratch = account(&db, "scratch", Role::User).await;
        bundle(&http, &scratch.key, "device").await
    };
    let callers = async |suffix: &str| {
        let user = account(&db, &format!("reader-{suffix}"), Role::User).await;
        let moderator = account(&db, &format!("judge-{suffix}"), Role::Moderator).await;
        [None, Some(user.key), Some(moderator.key)]
    };
    let mut before = Vec::new();
    for key in callers("1").await {
        before.push(probe(&http, key.as_deref(), "device", &content).await);
    }

    let key = Some(&*victim.key);
    let private = bundle(&http, &victim.key, "device").await;
    assert_eq!(private.circuit_hash, content.circuit_hash);
    http.post(key, "/problems", equivalent_problem()).await.ok();
    // Undecided problems make lists of equivalents incomplete.
    let undecided = http.post(key, "/problems", equivalent_problem()).await.id();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role=replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("DELETE FROM storage.problem_equivalence WHERE problem_id=$1")
        .bind(undecided.parse::<Uuid>().unwrap())
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    for (path, body) in [
        ("/calibrations", json!({"backend":"device"})),
        (
            "/collections",
            json!({"n_qubits":2,"backend":"device","counts":{"00":1}}),
        ),
        ("/uploads", json!({"n_qubits":2,"backend":"device"})),
    ] {
        let headers = [("Idempotency-Key", "device")];
        let sent = http.send_with(key, "POST", path, Body::Json(body), &headers);
        sent.await.ok();
    }

    for (old, key) in before.iter().zip(callers("2").await) {
        let new = probe(&http, key.as_deref(), "device", &content).await;
        let old = neutral(old, &[("reader-1", "reader"), ("judge-1", "judge")]);
        let new = neutral(&new, &[("reader-2", "reader"), ("judge-2", "judge")]);
        assert_eq!(old.len(), new.len());
        for (index, (old, new)) in old.iter().zip(&new).enumerate() {
            assert_eq!(old, new, "answer {index}, identified: {}", key.is_some());
        }
    }
    // The comparison can fail: the victim itself sees other answers.
    let own = neutral(
        &probe(&http, key, "device", &content).await,
        &[("victim", "reader")],
    );
    let others = neutral(&before[1], &[("reader-1", "reader")]);
    assert!(own.iter().zip(&others).filter(|(a, b)| a != b).count() > 15);
}

/// References, corrections and uploads of someone else, compared with IDs that do not exist.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn private_ids_look_like_unknown_ids(pool: PgPool) {
    let db = Database::new(pool);
    let http = Http::new(&db);
    let victim = account(&db, "victim", Role::User).await;
    let other = account(&db, "other", Role::User).await;
    let key = Some(&*other.key);
    let private = bundle(&http, &victim.key, "device").await;
    let mine = bundle(&http, &other.key, "device").await;

    let collection = |field: &str, id: &str| {
        let mut input = json!({"n_qubits":2,"backend":"device","counts":{"00":1}});
        // Whatever could match does, so that only the ID is wrong.
        input["circuit_hash"] = json!(private.circuit_hash);
        input[field] = match field {
            "sources" => json!([{"source_id":id}]),
            "parents" => json!([id]),
            _ => json!(id),
        };
        input
    };
    let mut requests: Vec<(String, &str, String, Json)> = Vec::new();
    for kind in private.ids.keys() {
        // Every reference, to a record of every kind: a wrong kind must not say more.
        let target = private.id(kind).to_owned();
        let mut add = |path: &str, body: Json| {
            requests.push((target.clone(), "POST", path.into(), body));
        };
        for field in [
            "circuit_id",
            "problem_id",
            "execution_id",
            "calibration_id",
            "supersedes_id",
            "sources",
            "parents",
        ] {
            add("/collections", collection(field, &target));
        }
        let hash = &private.circuit_hash;
        add(
            "/sources",
            json!({"uri":"x","sha256":hash,"artifact_id":target}),
        );
        add(
            "/solutions",
            json!({"problem_id":target,"state":"000","status":"optimal"}),
        );
        add(
            "/executions",
            json!({"backend":"device","circuit_id":target}),
        );
        add(
            "/executions",
            json!({"backend":"device","calibration_id":target}),
        );
        let circuit = |fields: &[(&str, Json)]| {
            let mut circuit = json!({"circuit_hash":hash,"fingerprint_scheme":"qasm3-sha256-v1",
                "n_qubits":2,"n_clbits":2,"fingerprint_artifact_id":mine.id("artifacts"),
                "data":{"bound":true}});
            for (field, value) in fields {
                circuit[*field] = value.clone();
            }
            circuit
        };
        add("/circuits", circuit(&[("problem_id", json!(target))]));
        add(
            "/circuits",
            circuit(&[("fingerprint_artifact_id", json!(target))]),
        );
        let form = json!({"scheme":"osr-physical-v1","hash":private.form_hash,"artifact_id":target,
            "outputs":[null,null]});
        add("/circuits", circuit(&[("physical", form)]));
        add(&format!("/uploads/{target}/finalize"), json!({}));
        for path in [
            "/records/{id}",
            "/artifacts/{id}",
            "/collections/{id}",
            "/collections/{id}/chunks/0",
            "/collections/{id}/chunks/7",
            "/uploads/{id}",
            "/shots/{id}",
            "/problems/{id}/equivalents",
            "/sources/{id}",
            "/problems/{id}",
            "/solutions/{id}",
            "/circuits/{id}",
            "/calibrations/{id}",
            "/executions/{id}",
        ] {
            requests.push((
                target.clone(),
                "GET",
                path.replace("{id}", &target),
                Json::Null,
            ));
        }
        for path in [
            "/records/{id}",
            "/records/{id}?unused=true",
            "/uploads/{id}",
            "/keys/{id}",
        ] {
            requests.push((
                target.clone(),
                "DELETE",
                path.replace("{id}", &target),
                Json::Null,
            ));
        }
    }
    let mut refused = 0;
    for (target, method, path, body) in &requests {
        let body = |id: &str| match body {
            Json::Null => Body::Empty,
            body => {
                Body::Json(serde_json::from_str(&body.to_string().replace(target, id)).unwrap())
            }
        };
        let ghost = Uuid::new_v4().to_string();
        let real = http.send(key, method, path, body(target)).await;
        let unknown = http
            .send(key, method, &path.replace(target, &ghost), body(&ghost))
            .await;
        assert!(
            [400, 404].contains(&real.status),
            "{method} {path} {real:?}"
        );
        assert_eq!(
            real.clone().without(&[target]),
            unknown.without(&[&ghost]),
            "{method} {path}"
        );
        refused += 1;
    }
    assert!(refused > 350);
    // A key of someone else, and a chunk for an upload of someone else.
    let foreign = victim.key[41..73].parse::<Uuid>().unwrap().to_string();
    let ghost = Uuid::new_v4().to_string();
    for (method, path) in [("DELETE", "/keys/{id}"), ("PUT", "/uploads/{id}/chunks/0")] {
        for index in [&foreign, private.id("upload"), private.id("collections")] {
            let send = |id: &str| (path.replace("{id}", id), Body::Bytes(block()));
            let ((real, body), (unknown, same)) = (send(index), send(&ghost));
            let real = http.send(key, method, &real, body).await;
            assert_eq!(real.status, 404);
            assert_eq!(real, http.send(key, method, &unknown, same).await);
        }
    }
    assert_eq!(http.get(Some(&victim.key), "/account").await.status, 200);
    // Nothing of the victim changed.
    for id in private.records() {
        let path = format!("/records/{id}");
        assert_eq!(http.get(Some(&victim.key), &path).await.status, 200);
    }
}

/// A correction only replaces a result for those who can read it, and only its owner can make it.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn a_private_correction_hides_nothing_from_others(pool: PgPool) {
    let db = Database::new(pool.clone());
    let http = Http::new(&db);
    let owner = account(&db, "owner", Role::User).await;
    let other = account(&db, "other", Role::User).await;
    let moderator = account(&db, "moderator", Role::Moderator).await;
    let mut public = bundle(&http, &owner.key, "device").await;
    publish(&http, &owner.key, &moderator.key, &mut public).await;
    let old = public.id("collections");
    let mut correction = json!({"n_qubits":2,"backend":"device","counts":{"00":7},"supersedes_id":old,
        "circuit_hash":public.circuit_hash,"circuit_association":"confirmed",
        "sampler_options":options()});
    let refused = http
        .post(Some(&other.key), "/collections", correction.clone())
        .await;
    assert_eq!(refused.status, 403);
    let new = http
        .post(Some(&owner.key), "/collections", correction.clone())
        .await
        .id();
    let shots = json!({"backend":"device","circuit_hash":public.circuit_hash,"n_qubits":2,"shots":100,
        "sampler_options":options()});
    for (key, found, hidden, available) in [
        (Some(&*owner.key), &*new, old, 7),
        (Some(&*other.key), old, &*new, 10),
        (None, old, &*new, 10),
    ] {
        let listed = http.list(key, "/collections?backend=device").await;
        assert!(listed.contains(&found.into()) && !listed.contains(&hidden.into()));
        let sample = http.post(key, "/cache/sample", shots.clone()).await.ok();
        assert_eq!(sample["available_shots"], available);
        let history = format!("/collections?supersedes_id={old}");
        assert_eq!(
            http.list(key, &history).await.len(),
            usize::from(found == new)
        );
    }
    // A chain of corrections works in the same way.
    correction["supersedes_id"] = json!(new);
    let last = http
        .post(Some(&owner.key), "/collections", correction)
        .await
        .id();
    let listed = http
        .list(Some(&owner.key), "/collections?backend=device")
        .await;
    assert!(listed.contains(&last) && !listed.contains(&new));
}

/// What the tables of a database contain, as text, to look for something in all of them.
async fn dump(pool: &PgPool) -> String {
    let tables = sqlx::query(
        "SELECT format('%I.%I',schemaname,tablename) FROM pg_tables \
         WHERE schemaname NOT IN ('pg_catalog','information_schema') ORDER BY 1",
    );
    let mut text = String::new();
    for table in tables.fetch_all(pool).await.unwrap() {
        let table: String = table.get(0);
        // Bytes as text, when they are text.
        let sql = format!(
            "SELECT COALESCE(string_agg(encode(convert_to(t::text,'UTF8'),'escape'),E'\\n'),'') FROM {table} t"
        );
        text += &format!("== {table}\n");
        text += &sqlx::query_scalar::<_, String>(&sql)
            .fetch_one(pool)
            .await
            .unwrap();
    }
    text
}
fn hex(text: &str) -> String {
    text.bytes().map(|b| format!("{b:02x}")).collect()
}

/// A deleted record leaves nothing behind, and the copies of others do not change.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn deletion_removes_the_content(pool: PgPool) {
    let db = Database::new(pool.clone());
    let http = Http::new(&db);
    let owner = account(&db, "owner", Role::User).await;
    let other = account(&db, "other", Role::User).await;
    let key = Some(&*owner.key);
    let kept = bundle(&http, &other.key, "shared-content").await;
    let shared = bundle(&http, &owner.key, "shared-content").await;
    let mine = bundle(&http, &owner.key, "only-mine").await;
    assert_ne!(kept.id("artifacts"), shared.id("artifacts"));
    let before = dump(&pool).await;
    assert!(before.contains("only-mine") && before.contains(&hex("circuit only-mine")));

    // Records that others use are refused, with the IDs of what uses them.
    for kind in [
        "artifacts",
        "form",
        "file",
        "sources",
        "problems",
        "circuits",
        "calibrations",
        "executions",
        "parent",
    ] {
        let answer = http
            .delete(key, &format!("/records/{}", mine.id(kind)))
            .await;
        assert_eq!(answer.status, 409, "{kind}");
        assert!(answer.text.contains("this record is used by"), "{answer:?}");
    }
    let used = http
        .delete(key, &format!("/records/{}", mine.id("parent")))
        .await;
    assert!(used.text.contains(mine.id("collections")));

    for records in [&mine, &shared] {
        let path = format!("/records/{}?unused=true", records.id("collections"));
        let deleted = http.delete(key, &path).await.ok();
        // The solution refers to the problem, which therefore stays.
        assert_eq!(deleted["deleted"].as_array().unwrap().len(), 9, "{deleted}");
        let path = format!("/records/{}?unused=true", records.id("solutions"));
        let deleted = http.delete(key, &path).await.ok();
        assert_eq!(deleted["deleted"].as_array().unwrap().len(), 2, "{deleted}");
        assert_eq!(
            http.delete(key, &format!("/uploads/{}", records.id("upload")))
                .await
                .status,
            204
        );
        for id in records.records() {
            assert_eq!(http.get(key, &format!("/records/{id}")).await.status, 404);
            assert_eq!(
                http.delete(key, &format!("/records/{id}")).await.status,
                404
            );
        }
    }
    let after = dump(&pool).await;
    assert!(!after.contains("only-mine") && !after.contains(&hex("only-mine")));
    for id in mine.ids.values().chain(shared.ids.values()) {
        assert!(!after.contains(id));
    }
    assert_eq!(http.get(key, "/account").await.ok()["used_bytes"], 0);
    for id in kept.records() {
        assert_eq!(
            http.get(Some(&other.key), &format!("/records/{id}"))
                .await
                .status,
            200
        );
    }
    let copy = http
        .get(
            Some(&other.key),
            &format!("/artifacts/{}", kept.id("artifacts")),
        )
        .await;
    assert_eq!(copy.text, "circuit shared-content");
    // The same content and the same idempotency keys can be used again.
    let again = bundle(&http, &owner.key, "only-mine").await;
    assert_ne!(again.id("artifacts"), mine.id("artifacts"));
}

/// The bytes counted for each account are always the sum over what it stores.
async fn check_usage(pool: &PgPool) {
    let wrong: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM storage.accounts a WHERE used_bytes<>\
         (SELECT COALESCE(sum(charged),0) FROM storage.records WHERE owner_id=a.id)+\
         (SELECT COALESCE(sum(charged),0) FROM storage.uploads WHERE owner_id=a.id)",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(wrong, 0);
}

#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn the_quota_bounds_private_storage(pool: PgPool) {
    let db = Database::new(pool.clone()).with_default_quota(100_000);
    let http = Http::new(&db);
    let user = account(&db, "user", Role::User).await;
    let other = account(&db, "other", Role::User).await;
    let key = Some(&*user.key);
    let mut records = bundle(&http, &user.key, "device").await;
    check_usage(&pool).await;
    let used = async || {
        http.get(key, "/account").await.ok()["used_bytes"]
            .as_i64()
            .unwrap()
    };
    let first = used().await;
    assert!(
        first > 12 * RECORD_BYTES && first < 18 * RECORD_BYTES,
        "{first}"
    );
    assert_eq!(http.get(key, "/account").await.ok()["quota_bytes"], 100_000);

    // Every way to store something stops at the quota, and leaves nothing.
    let big = "x".repeat(100_000 - first as usize - 1000);
    let upload = http
        .post(key, "/uploads", json!({"n_qubits":2,"backend":"d"}))
        .await
        .id();
    let stored = used().await;
    let headers = [];
    for (method, path, body) in [
        (
            "POST",
            "/artifacts?format=text".to_owned(),
            Body::Bytes(big.clone().into()),
        ),
        (
            "POST",
            "/calibrations".into(),
            Body::Json(json!({"backend":"d","data":{"x":big}})),
        ),
        (
            "POST",
            "/collections".into(),
            Body::Json(json!({"n_qubits":2,"backend":"d","counts":{"00":1},"metadata":{"x":big}})),
        ),
        (
            "POST",
            "/uploads".into(),
            Body::Json(json!({"n_qubits":2,"backend":"d","metadata":{"x":big}})),
        ),
    ] {
        let answer = http.send_with(key, method, &path, body, &headers).await;
        assert_eq!(answer.status, 413, "{path} {answer:?}");
        assert!(answer.text.contains("storage quota reached"));
        assert!(answer.text.contains("of its 100000 bytes"), "{answer:?}");
        assert_eq!(used().await, stored);
    }
    db.set_quota(user.id, Some(stored)).await.unwrap();
    let path = format!("/uploads/{upload}/chunks/0");
    assert_eq!(
        http.send(key, "PUT", &path, Body::Bytes(block()))
            .await
            .status,
        413
    );
    // The accounts are independent.
    bundle(&http, &other.key, "device").await;

    // An account over its quota still reads, deletes and completes nothing more.
    db.set_quota(user.id, Some(0)).await.unwrap();
    assert_eq!(
        http.get(key, &format!("/records/{}", records.id("problems")))
            .await
            .status,
        200
    );
    assert_eq!(store_file(&http, key, "text", "").await.status, 413);
    assert_eq!(
        http.delete(key, &format!("/uploads/{upload}")).await.status,
        204
    );
    assert_eq!(
        http.delete(key, &format!("/records/{}", records.id("solutions")))
            .await
            .status,
        200
    );
    assert!(used().await < first);
    db.set_quota(user.id, None).await.unwrap();
    store_file(&http, key, "text", "").await.ok();

    // Public records are free.
    let moderator = account(&db, "moderator", Role::Moderator).await;
    let input = submission(&http, &user.key, &[records.id("collections").into()]).await;
    records.digest = input["digest"].as_str().unwrap().into();
    let request = http.post(key, "/publications", input).await;
    records.request = request.id();
    approve(&http, &moderator.key, &records).await.ok();
    check_usage(&pool).await;
    assert!(used().await < 4 * RECORD_BYTES);
}

#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn moderators_have_no_quota(pool: PgPool) {
    let db = Database::new(pool.clone()).with_default_quota(0);
    let http = Http::new(&db);
    let user = account(&db, "user", Role::Moderator).await;
    let key = Some(&*user.key);
    // Not even one that the account had, or will have, as a user.
    for quota in [None, Some(0)] {
        db.set_quota(user.id, quota).await.unwrap();
        assert_eq!(
            http.get(key, "/account").await.ok()["quota_bytes"],
            json!(null)
        );
        store_file(&http, key, "text", &format!("{quota:?}"))
            .await
            .ok();
    }
    db.set_role(user.id, Role::User).await.unwrap();
    assert_eq!(http.get(key, "/account").await.ok()["quota_bytes"], 0);
    assert_eq!(store_file(&http, key, "text", "more").await.status, 413);
    check_usage(&pool).await;
}

/// Many writes at once cannot exceed the quota together.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn concurrent_writes_share_one_quota(pool: PgPool) {
    let db = Database::new(pool.clone()).with_default_quota(10 * (RECORD_BYTES + 100));
    let user = account(&db, "user", Role::User).await;
    let writes = (0..40).map(|i| {
        let session = user.session.clone();
        tokio::spawn(async move {
            session
                .artifact("text", "text/plain", &[i; 100], Audience::Owner)
                .await
        })
    });
    let mut stored = 0;
    for write in writes.collect::<Vec<_>>() {
        stored += u32::from(write.await.unwrap().is_ok());
    }
    assert_eq!(stored, 10);
    check_usage(&pool).await;
}

/// A record and a new reference to it cannot be deleted and stored at the same time.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn deletion_and_new_references_are_ordered(pool: PgPool) {
    let db = Database::new(pool.clone());
    // Two servers on the same database: nothing depends on the memory of one process.
    let servers = [Http::new(&db), Http::new(&Database::new(pool.clone()))];
    let user = account(&db, "user", Role::User).await;
    let key = Some(&*user.key);
    let (mut deleted, mut kept) = (0, 0);
    for _ in 0..30 {
        let id = servers[0]
            .post(key, "/calibrations", json!({"backend":"d"}))
            .await
            .id();
        let path = format!("/records/{id}");
        let execution = json!({"backend":"d","calibration_id":id});
        let (deletion, reference) = tokio::join!(
            servers[0].delete(key, &path),
            servers[1].post(key, "/executions", execution)
        );
        match (deletion.status, reference.status) {
            (200, 400) => deleted += 1,
            (409, 200) => kept += 1,
            other => panic!("{other:?} {deletion:?} {reference:?}"),
        }
    }
    println!("{deleted} deleted, {kept} kept");
    let dangling: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM storage.links l WHERE NOT EXISTS(SELECT 1 FROM storage.records WHERE id=l.target)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(dangling, 0);
}

/// A key that is revoked while a request is in progress does not store anything any more.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn a_revoked_key_stops_an_upload(pool: PgPool) {
    let db = Database::new(pool.clone());
    let http = Http::new(&db);
    let user = account(&db, "user", Role::User).await;
    let key_id: Uuid = user.key[41..73].parse().unwrap();
    let upload = user
        .session
        .start(
            serde_json::from_value(json!({"n_qubits":2,"backend":"d"})).unwrap(),
            None,
            Audience::Owner,
        )
        .await
        .unwrap();
    let id: Uuid = upload["id"].as_str().unwrap().parse().unwrap();

    // The session was admitted before the revocation, like a request whose body is slow.
    db.revoke_key(key_id).await.unwrap();
    let refused = user.session.put_chunk(id, 0, &block()).await.unwrap_err();
    assert!(refused.to_string().contains("invalid API key"));
    assert!(user.session.finalize(id, None).await.is_err());
    assert!(
        user.session
            .artifact("text", "text/plain", b"x", Audience::Owner)
            .await
            .is_err()
    );
    assert_eq!(
        http.get(Some(&user.key), &format!("/uploads/{id}"))
            .await
            .status,
        401
    );

    // A revocation waits for the change that is being written, and the next one fails.
    let key = db.create_key(user.id, "", None).await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM storage.api_keys WHERE id=$1 FOR SHARE")
        .bind(key.id())
        .execute(&mut *tx)
        .await
        .unwrap();
    let revocation = tokio::spawn({
        let (db, id) = (db.clone(), key.id());
        async move { db.revoke_key(id).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!revocation.is_finished());
    tx.commit().await.unwrap();
    revocation.await.unwrap().unwrap();
    assert!(db.authenticate(key.reveal()).await.is_err());

    // A disabled account and a changed role stop its sessions in the same way.
    let other = account(&db, "other", Role::Moderator).await;
    db.set_role(other.id, Role::User).await.unwrap();
    assert!(
        other
            .session
            .artifact("text", "text/plain", b"x", Audience::Owner)
            .await
            .is_err()
    );
    let third = account(&db, "third", Role::User).await;
    db.set_active(third.id, false).await.unwrap();
    assert!(
        third
            .session
            .artifact("text", "text/plain", b"x", Audience::Owner)
            .await
            .is_err()
    );
    db.set_active(third.id, true).await.unwrap();
    assert!(
        third
            .session
            .artifact("text", "text/plain", b"x", Audience::Owner)
            .await
            .is_ok()
    );
}

#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn keys_belong_to_their_account(pool: PgPool) {
    let db = Database::new(pool.clone());
    let http = Http::new(&db);
    let user = account(&db, "user", Role::User).await;
    let other = account(&db, "other", Role::User).await;
    let key = Some(&*user.key);
    let created = http
        .post(key, "/keys", json!({"label":"laptop"}))
        .await
        .ok();
    let second = created["key"].as_str().unwrap();
    let id = created["id"].as_str().unwrap();
    assert!(second.starts_with("osr_key_") && second != user.key);
    // A key can be read only once, and its hash never.
    let listed = http.get(Some(second), "/keys").await;
    assert_eq!(listed.json()["items"].as_array().unwrap().len(), 2);
    assert_eq!(listed.json()["items"][0]["label"], "laptop");
    let stored = dump(&pool).await;
    for key in [&user.key, second] {
        assert!(!listed.text.contains(&key[74..]) && !stored.contains(&key[74..]));
    }
    assert!(!listed.text.contains("sha256"));
    // It belongs to its account only.
    let path = format!("/keys/{id}");
    assert_eq!(http.delete(Some(&other.key), &path).await.status, 404);
    assert_eq!(
        http.get(Some(&other.key), "/keys").await.ok()["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(http.delete(key, &path).await.status, 204);
    assert_eq!(http.delete(key, &path).await.status, 204);
    assert_eq!(http.get(Some(second), "/account").await.status, 401);

    // A key that expires cannot create a key that lives longer.
    let soon = chrono::Utc::now() + chrono::Duration::hours(1);
    let session = db.create_key(user.id, "short", Some(soon)).await.unwrap();
    let short = Some(session.reveal());
    for expires in [json!(null), json!(soon + chrono::Duration::hours(1))] {
        let answer = http
            .post(short, "/keys", json!({"expires_at":expires}))
            .await;
        assert_eq!(answer.status, 403);
    }
    http.post(
        short,
        "/keys",
        json!({"expires_at":soon - chrono::Duration::minutes(1)}),
    )
    .await
    .ok();
    let past = chrono::Utc::now() - chrono::Duration::hours(1);
    assert_eq!(
        http.post(key, "/keys", json!({"expires_at":past}))
            .await
            .status,
        400
    );
    let _: KeyInput = serde_json::from_value(json!({})).unwrap();

    // One account cannot fill the table with keys.
    let mut last = 200;
    for _ in 0..60 {
        last = http.post(key, "/keys", json!({})).await.status;
    }
    assert_eq!(last, 409);
}

/// All the ways to send a key that is not right. None of them reads like an anonymous caller.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn wrong_credentials_are_never_anonymous(pool: PgPool) {
    let db = Database::new(pool);
    let http = Http::new(&db);
    let user = account(&db, "user", Role::User).await;
    let other = account(&db, "other", Role::User).await;
    let key = &user.key;
    let swapped = format!("{}{}", &other.key[..41], &key[41..]);
    let mut answers = BTreeSet::new();
    for value in [
        format!("Bearer {}0", &key[..137]),
        format!("Bearer {swapped}"),
        format!("Bearer {}", key.to_uppercase()),
        format!("Bearer  {key}"),
        format!("Bearer {key} "),
        format!("Bearer {key},Bearer {key}"),
        format!("Basic {key}"),
        key.clone(),
        "Bearer ".into(),
        "Bearer".into(),
        String::new(),
        format!("Bearer {}", "x".repeat(5000)),
    ] {
        let headers = [("Authorization", &*value)];
        // The last character of the key can be 0 already.
        if value == format!("Bearer {key}") {
            continue;
        }
        let answer = http
            .send_with(None, "GET", "/collections", Body::Empty, &headers)
            .await;
        assert_eq!(answer.status, 401, "{value}");
        assert!(!answer.text.contains(&key[74..]));
        assert!(
            answer
                .headers
                .contains(&("www-authenticate".into(), "Bearer".into()))
        );
        answers.insert(format!("{answer:?}"));
    }
    assert_eq!(
        answers.len(),
        1,
        "the answer says what was wrong: {answers:?}"
    );
    let headers = [
        ("Authorization", &*format!("Bearer {key}")),
        ("Authorization", "Bearer x"),
    ];
    let twice = http
        .send_with(None, "GET", "/collections", Body::Empty, &headers)
        .await;
    assert_eq!(twice.status, 401);
    let headers = [("Authorization", &*format!("bearer {key}"))];
    let lower = http
        .send_with(None, "GET", "/account", Body::Empty, &headers)
        .await;
    assert_eq!(lower.status, 200);
    // Not in the URL either: it is an unknown parameter.
    let path = format!("/collections?api_key={key}");
    assert_eq!(http.get(None, &path).await.status, 400);
}

/// The log at its most detailed level never has a key, whether it is valid or not.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn keys_are_not_logged(pool: PgPool) {
    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let db = Database::new(pool);
    let http = Http::new(&db);
    let user = account(&db, "user", Role::User).await;
    // Other tests can have used the same statements first, without a log.
    http.get(Some(&user.key), "/keys").await;
    tracing::callsite::rebuild_interest_cache();
    let created = http.post(Some(&user.key), "/keys", json!({})).await.ok();
    let wrong = format!("{}{}", &user.key[..74], "ab".repeat(32));
    http.get(Some(&wrong), "/account").await;
    http.get(Some(&user.key), "/collections/x").await;
    http.get(Some(&user.key), "/keys").await;
    let log = String::from_utf8_lossy(&log.0.lock().unwrap()).into_owned();
    assert!(log.contains("/collections/x"), "nothing was logged: {log}");
    for key in [&user.key, &wrong, created["key"].as_str().unwrap()] {
        assert!(!log.contains(&key[74..]), "a key is in the log");
    }
}

/// Every reference between records is in `storage.links`, which deletion and publication use.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn links_cover_every_foreign_key(pool: PgPool) {
    let keys: Vec<String> = sqlx::query_scalar(
        "SELECT t.relname||'.'||a.attname FROM pg_constraint c \
         JOIN pg_class t ON t.oid=c.conrelid JOIN pg_class f ON f.oid=c.confrelid \
         JOIN pg_namespace n ON n.oid=t.relnamespace \
         JOIN pg_attribute a ON a.attrelid=t.oid AND a.attnum=c.conkey[1] \
         WHERE c.contype='f' AND n.nspname='storage' AND f.relname='records' \
         AND NOT (c.confdeltype='c') ORDER BY 1",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let definition: String = sqlx::query_scalar("SELECT pg_get_viewdef('storage.links'::regclass)")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(keys.len(), 14);
    for key in &keys {
        assert!(
            definition.contains(&format!("'{key}'")),
            "{key} is not in storage.links"
        );
    }
    assert_eq!(definition.matches("::text").count(), keys.len());
    // The triggers check the same references.
    let guards: Vec<(String, String)> = sqlx::query_as(
        "SELECT t.relname::text,encode(g.tgargs,'escape') FROM pg_trigger g JOIN pg_class t ON t.oid=g.tgrelid \
         WHERE g.tgname='guard' AND g.tgfoid='storage.guard_content'::regproc",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    for key in keys {
        let (table, column) = key.split_once('.').unwrap();
        let guard = guards.iter().find(|(name, _)| name == table).unwrap();
        let references: Vec<_> = guard.1.split("\\000").skip(1).collect();
        assert!(references.contains(&column), "{key} is not checked");
        let kind: Option<String> = sqlx::query_scalar("SELECT storage.kind_of($1)")
            .bind(column)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(kind.is_some(), "{key} can refer to any kind of record");
    }
}

/// Reading the tables without the filter is possible in a few places only, all listed here.
#[test]
fn few_places_reach_unfiltered_tables() {
    for (file, text) in sources() {
        let code = text.split("#[cfg(test)]").next().unwrap();
        let reads = |table: &str| {
            let found = ["FROM", "JOIN", "from", "join"];
            found
                .iter()
                .any(|word| code.contains(&format!("{word} storage.{table}")))
        };
        let tables = [
            "artifacts",
            "sources",
            "problems",
            "solutions",
            "circuits",
            "calibrations",
            "executions",
            "collections",
            "collection_chunks",
            "collection_sources",
            "collection_parents",
            "problem_equivalence",
            "circuit_forms",
            "uploads",
            "upload_chunks",
            "records",
            "links",
        ];
        let read: Vec<_> = tables.into_iter().filter(|table| reads(table)).collect();
        let allowed: &[&str] = match &*file {
            // `retry_of`, for the caller, and `absent`, for records that were public.
            "access.rs" => &["records"],
            // Deletions of the caller, checked by the triggers, and what they would break.
            "db.rs" => &["uploads", "upload_chunks"],
            "records.rs" => &["records", "links"],
            // Work of the server itself, which answers no request.
            "problems.rs" => &["problems", "problem_equivalence"],
            "operator.rs" => &["uploads", "records", "links"],
            // References and withdrawn records of the records that the caller can read.
            "publications.rs" => &["records", "links"],
            _ => &[],
        };
        assert_eq!(read, allowed, "{file} reads tables without a filter");
        let unfiltered = ["access.rs", "keys.rs", "operator.rs", "problems.rs"];
        assert!(
            !code.contains("unfiltered()") || unfiltered.contains(&&*file),
            "{file}"
        );
        let pools = ["access.rs", "lib.rs", "main.rs"];
        assert!(
            !code.contains("PgPool") || pools.contains(&&*file),
            "{file}"
        );
        assert!(
            !code.contains("search_path") || file == "access.rs",
            "{file}"
        );
        assert!(!code.contains("osr.scope") || file == "access.rs", "{file}");
        let operator = ["operator.rs", "main.rs", "lib.rs", "error.rs"];
        assert!(
            !code.contains("operator::") || operator.contains(&&*file),
            "{file}"
        );
    }
}

/// The filter does not depend on the code that sets it: without a viewer, there is nothing.
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn a_connection_without_a_viewer_sees_nothing(pool: PgPool) {
    let db = Database::new(pool.clone());
    let http = Http::new(&db);
    let user = account(&db, "user", Role::User).await;
    let moderator = account(&db, "moderator", Role::Moderator).await;
    let mut records = bundle(&http, &user.key, "device").await;
    publish(&http, &user.key, &moderator.key, &mut records).await;
    let views: Vec<String> = sqlx::query_scalar(
        "SELECT viewname::text FROM pg_views WHERE schemaname='visible' ORDER BY 1",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT tablename::text FROM pg_tables WHERE schemaname='storage' ORDER BY 1",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let hidden = ["accounts", "api_keys"];
    for table in tables.iter().filter(|table| !hidden.contains(&&***table)) {
        assert!(views.contains(table), "no view for {table}");
    }
    for view in &views {
        for scope in ["", "admin", "Reader"] {
            let mut tx = pool.begin().await.unwrap();
            sqlx::query("SELECT set_config('osr.scope',$1,TRUE),set_config('osr.account',$2,TRUE)")
                .bind(scope)
                .bind(user.id.to_string())
                .execute(&mut *tx)
                .await
                .unwrap();
            let sql = format!("SELECT count(*) FROM visible.{view}");
            let seen: i64 = sqlx::query_scalar(&sql).fetch_one(&mut *tx).await.unwrap();
            assert_eq!(seen, 0, "{view}");
        }
        let seen: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM visible.{view}"))
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(seen, 0, "{view}");
    }
    // The settings of a request do not stay on its connection.
    let left: Vec<Option<String>> =
        sqlx::query_scalar("SELECT NULLIF(current_setting('osr.account',TRUE),'')")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(left, [None]);
}
