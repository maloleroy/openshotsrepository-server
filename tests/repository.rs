use osr_server::{
    access::{Audience, Database, Role},
    binary::{BitString, Value, encode},
    models::{CacheInput, CollectionInput, CollectionQuery, PageQuery},
    operator::Unowned,
};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;
#[path = "repository/access.rs"]
mod access;
#[path = "repository/common.rs"]
mod common;
#[path = "repository/matrix.rs"]
mod matrix;
#[path = "repository/migration.rs"]
mod migration;
#[path = "repository/publications.rs"]
mod publications;
#[path = "repository/uploads.rs"]
mod uploads;
use common::{account, server, server_with, session};
fn options(set: serde_json::Value) -> serde_json::Value {
    json!({"scheme":"sampler-options-v1","sampler":"qiskit-ibm-runtime/server-side","options":set})
}
fn input(kind: &str) -> CollectionInput {
    serde_json::from_value(json!({"result_kind":kind,"n_qubits":256,"backend":"device","circuit_hash":"a".repeat(64),"circuit_association":"confirmed","sampler_options":options(json!({}))})).unwrap()
}
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn immutable_publication_and_retries(pool: PgPool) {
    let db = session(&pool).await;
    let upload = db
        .start(
            input("hardware_counts"),
            Some("source-1".into()),
            Audience::Everyone,
        )
        .await
        .unwrap();
    let id: Uuid = upload["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(id.get_version_num(), 4);
    let low = encode(256, &[(BitString([0; 4]), Value::Count(u32::MAX))]);
    let high = encode(256, &[(BitString([u64::MAX; 4]), Value::Count(5))]);
    db.put_chunk(id, 1, &high).await.unwrap();
    assert!(db.finalize(id, None).await.is_err());
    assert!(db.collection(id).await.is_err());
    db.put_chunk(id, 0, &low).await.unwrap();
    let a = db.finalize(id, None).await.unwrap();
    assert_eq!(a["shots"], u32::MAX as u64 + 5);
    assert_eq!(a["chunks"], 2);
    assert_eq!(a, db.finalize(id, None).await.unwrap());
    db.put_chunk(id, 0, &low).await.unwrap();
    assert!(db.put_chunk(id, 0, &high).await.is_err());
    assert!(
        sqlx::query("UPDATE storage.collections SET backend='other' WHERE id=$1")
            .bind(id)
            .execute(&pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("DELETE FROM storage.collection_chunks WHERE collection_id=$1")
            .bind(id)
            .execute(&pool)
            .await
            .is_err()
    );
    assert_eq!(
        db.start(
            input("hardware_counts"),
            Some("source-1".into()),
            Audience::Everyone
        )
        .await
        .unwrap()["id"],
        a["id"]
    );
    assert!(
        db.start(
            input("simulation_counts"),
            Some("source-1".into()),
            Audience::Everyone
        )
        .await
        .is_err()
    );
}
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires PostgreSQL"]
async fn probabilities_and_cross_block_order(pool: PgPool) {
    let db = session(&pool).await;
    let id: Uuid = db
        .start(input("quasi_probabilities"), None, Audience::Everyone)
        .await
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    db.put_chunk(
        id,
        0,
        &encode(
            256,
            &[
                (BitString([0; 4]), Value::Weight(-0.1)),
                (BitString([1, 0, 0, 0]), Value::Weight(1.1)),
            ],
        ),
    )
    .await
    .unwrap();
    assert_eq!(db.finalize(id, None).await.unwrap()["weight_sum"], 1.0);
    let id: Uuid = db
        .start(input("probabilities"), None, Audience::Everyone)
        .await
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        db.put_chunk(
            id,
            0,
            &encode(256, &[(BitString([0; 4]), Value::Weight(-0.1))])
        )
        .await
        .is_err()
    );
    db.put_chunk(
        id,
        0,
        &encode(256, &[(BitString([1, 0, 0, 0]), Value::Weight(0.5))]),
    )
    .await
    .unwrap();
    db.put_chunk(
        id,
        1,
        &encode(256, &[(BitString([0; 4]), Value::Weight(0.5))]),
    )
    .await
    .unwrap();
    assert!(db.finalize(id, None).await.is_err());
}
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires PostgreSQL"]
async fn pagination_and_cache_excludes_derived_results(pool: PgPool) {
    let db = session(&pool).await;
    for kind in [
        "hardware_counts",
        "simulation_counts",
        "mitigated_counts",
        "hardware_counts",
    ] {
        let id: Uuid = db
            .start(input(kind), None, Audience::Everyone)
            .await
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        db.put_chunk(
            id,
            0,
            &encode(
                256,
                &[
                    (BitString([0; 4]), Value::Count(10)),
                    (BitString([u64::MAX; 4]), Value::Count(10)),
                ],
            ),
        )
        .await
        .unwrap();
        db.finalize(id, None).await.unwrap();
    }
    let first = db
        .list(CollectionQuery {
            limit: Some(2),
            ..Default::default()
        })
        .await
        .unwrap();
    let cursor = first["next_cursor"].as_str().unwrap().parse().unwrap();
    let second = db
        .list(CollectionQuery {
            limit: Some(2),
            cursor: Some(cursor),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(second["items"].as_array().unwrap().len(), 2);
    assert!(second["next_cursor"].is_null());
    let req = |shots| CacheInput {
        backend: "device".into(),
        circuit_hash: "a".repeat(64),
        sampler_options: options(json!({})),
        n_qubits: 256,
        shots,
        executed_after: None,
        executed_before: None,
        calibration_id: None,
    };
    let sampled = db.sample(req(35)).await.unwrap();
    assert_eq!(sampled["available_shots"], 40);
    assert_eq!(
        sampled["counts"]
            .as_object()
            .unwrap()
            .values()
            .map(|n| n.as_u64().unwrap())
            .sum::<u64>(),
        35
    );
    assert_eq!(sampled["collection_ids"].as_array().unwrap().len(), 2);
    assert_eq!(db.sample(req(41)).await.unwrap()["hit"], false);
}
#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires PostgreSQL"]
async fn resources_solutions_and_http_errors(pool: PgPool) {
    let database = Database::new(pool);
    let user = account(&database, "tester", Role::User).await;
    let db = user.session;
    let problem=db.create_resource("problems",json!({"kind":"maxcut","n_variables":3,"data":{"edges":[[0,1,-2.5]],"isolated_vertices":[2]}}),Some("problem".into()),Audience::Everyone).await.unwrap();
    let sol=db.create_resource("solutions",json!({"problem_id":problem["id"],"state":"101","status":"optimal","objective":2.5,"data":{"solver":"CPLEX","evidence":"source pool"}}),None,Audience::Everyone).await.unwrap();
    assert_eq!(sol["state"].as_str().unwrap().len(), 66);
    assert!(
        db.create_resource(
            "solutions",
            json!({"problem_id":problem["id"],"state":"1111","status":"optimal"}),
            None,
            Audience::Everyone
        )
        .await
        .is_err()
    );
    let app = server_with(&database, Some(&user.key));
    app.get("/health").await.assert_status_ok();
    let response = app
        .get(&format!(
            "/solutions?problem_id={}&status=optimal",
            problem["id"].as_str().unwrap()
        ))
        .await;
    response.assert_status_ok();
    assert_eq!(
        response.json::<serde_json::Value>()["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let response = app
        .get(&format!("/solutions?problem_id={}", Uuid::new_v4()))
        .await;
    response.assert_status_ok();
    assert!(
        response.json::<serde_json::Value>()["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    app.get("/problems?backend=device")
        .await
        .assert_status_bad_request();
    app.delete(&format!("/shots/{}", Uuid::new_v4()))
        .await
        .assert_status(axum::http::StatusCode::METHOD_NOT_ALLOWED);
    app.post("/collections")
        .json(&json!({"n_qubits":257,"backend":"device","counts":{"0":1}}))
        .await
        .assert_status_bad_request();
    app.get("/collections?limit=0")
        .await
        .assert_status_bad_request();
    for path in [
        "/collections?backed=device",
        "/solutions?problemid=invalid",
        "/shots?circut_hash=invalid",
    ] {
        app.get(path).await.assert_status_bad_request();
    }
    app.post("/cache/sample")
        .json(&json!({
            "backend":"device", "circuit_hash":"a".repeat(64), "n_qubits":256,
            "shots":1, "sampler_options":options(json!({})), "calibraton_id":Uuid::new_v4(),
        }))
        .await
        .assert_status(axum::http::StatusCode::UNPROCESSABLE_ENTITY);
}

#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires PostgreSQL"]
async fn concurrent_replay_has_one_publication(pool: PgPool) {
    let db = session(&pool).await;
    let (a, b) = tokio::join!(
        db.start(
            input("hardware_counts"),
            Some("concurrent".into()),
            Audience::Everyone
        ),
        db.start(
            input("hardware_counts"),
            Some("concurrent".into()),
            Audience::Everyone
        )
    );
    let a = a.unwrap();
    assert_eq!(a["id"], b.unwrap()["id"]);
    let id: Uuid = a["id"].as_str().unwrap().parse().unwrap();
    let bytes = encode(256, &[(BitString([0; 4]), Value::Count(10))]);
    let (a, b) = tokio::join!(db.put_chunk(id, 0, &bytes), db.put_chunk(id, 0, &bytes));
    a.unwrap();
    b.unwrap();
    let (a, b) = tokio::join!(db.finalize(id, None), db.finalize(id, None));
    assert_eq!(a.unwrap(), b.unwrap());
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM storage.collections")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
}

#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires PostgreSQL"]
async fn shorter_retries_cannot_publish_extra_staged_chunks(pool: PgPool) {
    let database = Database::new(pool);
    let user = account(&database, "tester", Role::User).await;
    let db = user.session;
    let id: Uuid = db
        .start(input("hardware_counts"), None, Audience::Everyone)
        .await
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    for index in 0..2 {
        db.put_chunk(
            id,
            index,
            &encode(
                256,
                &[(BitString([index as u64, 0, 0, 0]), Value::Count(10))],
            ),
        )
        .await
        .unwrap();
    }
    let app = server_with(&database, Some(&user.key));
    app.post(&format!("/uploads/{id}/finalize?expected_chunks=1"))
        .await
        .assert_status(axum::http::StatusCode::CONFLICT);
    assert!(db.collection(id).await.is_err());
    assert_eq!(
        db.upload(id).await.unwrap()["chunks"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    app.post(&format!("/uploads/{id}/finalize?expected_chunks=2"))
        .await
        .assert_status_ok();
    assert_eq!(db.collection(id).await.unwrap()["shots"], 20);
    app.post(&format!("/uploads/{id}/finalize?expected_chunks=1"))
        .await
        .assert_status(axum::http::StatusCode::CONFLICT);
    app.post(&format!("/uploads/{id}/finalize?expected_chunks=2"))
        .await
        .assert_status_ok();
    app.post(&format!("/uploads/{id}/finalize?expected_chunks=0"))
        .await
        .assert_status_bad_request();
}

#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires PostgreSQL"]
async fn corrections_remove_old_cache_data_and_preserve_history(pool: PgPool) {
    let db = session(&pool).await;
    let id: Uuid = db
        .start(input("hardware_counts"), None, Audience::Everyone)
        .await
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    db.put_chunk(
        id,
        0,
        &encode(256, &[(BitString([0; 4]), Value::Count(10))]),
    )
    .await
    .unwrap();
    db.finalize(id, None).await.unwrap();
    let mut correction = input("simulation_counts");
    correction.supersedes_id = Some(id);
    let new_id: Uuid = db
        .start(correction, None, Audience::Everyone)
        .await
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    db.put_chunk(
        new_id,
        0,
        &encode(256, &[(BitString([1, 0, 0, 0]), Value::Count(10))]),
    )
    .await
    .unwrap();
    db.finalize(new_id, None).await.unwrap();
    let latest = db.list(CollectionQuery::default()).await.unwrap();
    assert_eq!(latest["items"].as_array().unwrap().len(), 1);
    assert_eq!(latest["items"][0]["id"], new_id.to_string());
    let all = db
        .list(CollectionQuery {
            include_superseded: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(all["items"].as_array().unwrap().len(), 2);
    assert_eq!(db.collection(id).await.unwrap()["shots"], 10);
    let result = db
        .sample(CacheInput {
            backend: "device".into(),
            circuit_hash: "a".repeat(64),
            sampler_options: options(json!({})),
            n_qubits: 256,
            shots: 1,
            executed_after: None,
            executed_before: None,
            calibration_id: None,
        })
        .await
        .unwrap();
    assert_eq!(result["hit"], false);
    assert_eq!(result["available_shots"], 0);
}

async fn post_problem(app: &axum_test::TestServer, body: &str) -> serde_json::Value {
    let response = app
        .post("/problems")
        .text(body)
        .content_type("application/json")
        .await;
    response.assert_status_ok();
    response.json()
}
/// Unweighted complete graph, too large to be labelled within 100 work units.
fn complete(n: usize) -> serde_json::Value {
    let edges: Vec<_> = (0..n)
        .flat_map(|j| (0..j).map(move |i| json!([i, j, 1])))
        .collect();
    json!({"kind":"maxcut","n_variables":n,"data":{"edges":edges}})
}

#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires PostgreSQL"]
async fn equivalent_problems_are_listed_with_mappings(pool: PgPool) {
    let app = server(&Database::new(pool)).await;
    // Cut of the weighted path 0-1-2.
    let cut = post_problem(
        &app,
        r#"{"kind":"maxcut","n_variables":3,"data":{"edges":[[0,1,1],[1,2,3]],"name":"path"}}"#,
    )
    .await;
    // The same path with its middle at 0, one spin flipped, written as a cost.
    let cost = post_problem(
        &app,
        r#"{"kind":"custom","n_variables":3,"data":{"constraints":"none","quadratic_objective":
        {"form":"ising","sense":"minimize","quadratic":[[0,2,-1.0],[0,1,3e0]],"offset":0}}}"#,
    )
    .await;
    let other = post_problem(
        &app,
        r#"{"kind":"maxcut","n_variables":3,"data":{"edges":[[0,1,1],[1,2,2]]}}"#,
    )
    .await;
    let tour = post_problem(
        &app,
        r#"{"kind":"tsp","n_variables":3,"data":{"edges":[[0,1,1]]}}"#,
    )
    .await;
    let hash = cut["equivalence"]["canonical_hash"].as_str().unwrap();
    assert_eq!(cut["equivalence"]["status"], "canonical");
    assert_eq!(cut["equivalence"]["scheme"], "qubo-canon-v1");
    assert_eq!(cost["equivalence"], cut["equivalence"]);
    assert_ne!(other["equivalence"]["canonical_hash"], hash);
    assert_eq!(tour["equivalence"]["status"], "not_applicable");

    let found: serde_json::Value = app
        .get(&format!("/problems?canonical_hash={hash}&kind=custom"))
        .await
        .json();
    assert_eq!(found["items"], json!([cost]));

    let path = |problem: &serde_json::Value| {
        format!("/problems/{}/equivalents", problem["id"].as_str().unwrap())
    };
    let page: serde_json::Value = app.get(&path(&cut)).await.json();
    assert_eq!(page["complete"], true);
    assert_eq!(page["equivalence"], cut["equivalence"]);
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    assert_eq!(page["items"][0]["problem"], cost);
    let mapping = &page["items"][0]["mapping"];
    for state in 0..8usize {
        let bit = |state: usize, i: usize| (state >> i & 1) as f64;
        let image = (0..3).fold(0, |image, i| {
            let flip = usize::from(mapping["flips"][i].as_bool().unwrap());
            image | ((state >> i & 1) ^ flip) << mapping["variables"][i].as_u64().unwrap()
        });
        let spin = |i: usize| 1.0 - 2.0 * bit(image, i);
        let cut =
            (bit(state, 0) - bit(state, 1)).abs() + 3.0 * (bit(state, 1) - bit(state, 2)).abs();
        let cost = -spin(0) * spin(2) + 3.0 * spin(0) * spin(1);
        // Cut = 2 - cost / 2, so cost = 4 - 2 * cut.
        assert_eq!(mapping["objective_scale"], "-2");
        assert_eq!(mapping["objective_offset"], "4");
        assert_eq!(cost, 4.0 - 2.0 * cut);
    }

    let page: serde_json::Value = app.get(&path(&tour)).await.json();
    assert_eq!(page["complete"], false);
    assert!(page["items"].as_array().unwrap().is_empty());

    for bad in [
        "/problems?canonical_hash=ABC".to_owned(),
        format!("/circuits?canonical_hash={hash}"),
        format!("{}?limit=0", path(&cut)),
        format!("{}?kind=maxcut", path(&cut)),
    ] {
        app.get(&bad).await.assert_status_bad_request();
    }
    let missing = format!("/problems/{}/equivalents", Uuid::new_v4());
    app.get(&missing).await.assert_status_not_found();
}

#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires PostgreSQL"]
async fn equivalents_are_paginated(pool: PgPool) {
    let db = session(&pool).await;
    let first = db
        .create_resource("problems", complete(5), None, Audience::Everyone)
        .await
        .unwrap();
    let id: Uuid = first["id"].as_str().unwrap().parse().unwrap();
    let mut expected = Vec::new();
    for _ in 0..5 {
        let problem = db
            .create_resource("problems", complete(5), None, Audience::Everyone)
            .await
            .unwrap();
        expected.insert(0, problem["id"].clone());
    }
    let mut cursor = None;
    let mut seen = Vec::new();
    loop {
        let page = PageQuery {
            cursor,
            limit: Some(2),
        };
        let page = db.equivalents(id, page).await.unwrap();
        let items = page["items"].as_array().unwrap();
        seen.extend(items.iter().map(|item| item["problem"]["id"].clone()));
        match page["next_cursor"].as_str() {
            Some(next) => cursor = Some(next.parse().unwrap()),
            None => break,
        }
    }
    assert_eq!(seen, expected);
}

#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires PostgreSQL"]
async fn objectives_are_stored_and_replayed_exactly(pool: PgPool) {
    let app = server(&Database::new(pool.clone())).await;
    let body = |weight: &str| {
        format!(
            r#"{{"kind":"custom","n_variables":3,"data":{{"note":0.5,"quadratic_objective":{{"form":"qubo","sense":"minimize","quadratic":[[0,1,1],[1,2,{weight}]]}}}}}}"#
        )
    };
    let send = async |key: &str, weight: &str| {
        app.post("/problems")
            .text(body(weight))
            .content_type("application/json")
            .add_header("Idempotency-Key", key)
            .await
    };
    // Both weights are 1e20 as 64-bit floats.
    let (even, odd) = ("100000000000000000000", "100000000000000000001");
    let a: serde_json::Value = send("a", odd).await.json();
    let b: serde_json::Value = send("b", even).await.json();
    assert_ne!(
        a["equivalence"]["canonical_hash"],
        b["equivalence"]["canonical_hash"]
    );
    let stored: String =
        sqlx::query_scalar("SELECT data::text FROM storage.problems WHERE id=$1::uuid")
            .bind(a["id"].as_str().unwrap())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(stored.contains(odd) && stored.contains("0.5"), "{stored}");
    let again: serde_json::Value = send("a", "100000000000000000001.0").await.json();
    assert_eq!(again["id"], a["id"]);
    send("a", even)
        .await
        .assert_status(axum::http::StatusCode::CONFLICT);

    // Explicit objectives are validated, and other bodies are rejected as before.
    let invalid = body("1").replace("[0,1,1]", "[1,1,1]");
    let post = |text: String| app.post("/problems").text(text);
    post(invalid)
        .content_type("application/json")
        .await
        .assert_status_bad_request();
    post("{".into())
        .content_type("application/json")
        .await
        .assert_status_bad_request();
    post(body("1"))
        .content_type("text/plain")
        .await
        .assert_status(axum::http::StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires PostgreSQL"]
async fn unknown_equivalence_is_reported_then_resolved(pool: PgPool) {
    let database = Database::new(pool.clone());
    let db = account(&database, "tester", Role::User).await.session;
    let limited_database = Database::with_work_limit(pool.clone(), 100);
    let limited = limited_database.session(db.viewer());
    let hard = limited
        .create_resource("problems", complete(8), None, Audience::Everyone)
        .await
        .unwrap();
    assert_eq!(hard["equivalence"]["status"], "unknown");
    assert_eq!(hard["equivalence"]["detail"], "work limit reached");
    assert!(hard["equivalence"]["canonical_hash"].is_null());
    let same = db
        .create_resource("problems", complete(8), None, Audience::Everyone)
        .await
        .unwrap();
    let id = |problem: &serde_json::Value| problem["id"].as_str().unwrap().parse().unwrap();
    let equivalents = async |problem| {
        db.equivalents(id(problem), PageQuery::default())
            .await
            .unwrap()
    };
    // The unknown problem is not listed, and the answer says that it is not complete.
    let page = equivalents(&same).await;
    assert_eq!(page["complete"], false);
    assert!(page["items"].as_array().unwrap().is_empty());
    let page = equivalents(&hard).await;
    assert_eq!(page["complete"], false);
    assert_eq!(page["equivalence"]["status"], "unknown");

    // The same limit is not tried again; a higher one resolves the problem once.
    assert_eq!(limited_database.backfill_equivalence().await.unwrap(), 0);
    let (a, b) = tokio::join!(
        database.backfill_equivalence(),
        database.backfill_equivalence()
    );
    assert!(a.unwrap() + b.unwrap() >= 1);
    assert_eq!(database.backfill_equivalence().await.unwrap(), 0);
    let page = equivalents(&same).await;
    assert_eq!(page["complete"], true);
    assert_eq!(page["items"][0]["problem"]["id"], hard["id"]);
    let statuses: Vec<String> = sqlx::query_scalar(
        "SELECT status FROM storage.problem_equivalence WHERE problem_id=$1 ORDER BY status",
    )
    .bind(id(&hard))
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(statuses, ["canonical", "unknown"]);
    for statement in [
        "UPDATE storage.problem_equivalence SET detail='x'",
        "DELETE FROM storage.problem_equivalence",
    ] {
        assert!(sqlx::query(statement).execute(&pool).await.is_err());
    }
}

#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires PostgreSQL"]
async fn concurrent_problem_retries_store_one_analysis(pool: PgPool) {
    let db = session(&pool).await;
    let create = || {
        db.create_resource(
            "problems",
            complete(30),
            Some("same".into()),
            Audience::Everyone,
        )
    };
    let (a, b, c) = tokio::join!(create(), create(), create());
    let a = a.unwrap();
    assert_eq!(a, b.unwrap());
    assert_eq!(a, c.unwrap());
    assert_eq!(a["equivalence"]["status"], "canonical");
    assert_eq!(a, create().await.unwrap());
    let changed = db.create_resource(
        "problems",
        complete(29),
        Some("same".into()),
        Audience::Everyone,
    );
    assert!(changed.await.is_err());
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM storage.problem_equivalence")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
}

#[sqlx::test(migrations = false)]
#[ignore = "requires PostgreSQL"]
async fn problems_stored_before_the_migration_are_backfilled(pool: PgPool) {
    let migrator = sqlx::migrate!("./migrations/postgres");
    let (before, after): (Vec<_>, Vec<_>) = migrator.iter().partition(|m| m.version < 4);
    for migration in before {
        sqlx::raw_sql(&migration.sql).execute(&pool).await.unwrap();
    }
    let old = [
        r#"{"edges":[[0,1,0.1],[1,2,0.3]]}"#,
        r#"{"edges":[[2,0,1],[0,1,3]]}"#,
        r#"{"quadratic_objective":"free text from before the field existed"}"#,
        r#"{"constraints":["x"]}"#,
    ];
    for data in old {
        sqlx::query("INSERT INTO problems(id,kind,n_variables,data,request_hash) VALUES($1,'maxcut',3,$2::text::jsonb,'')")
            .bind(Uuid::new_v4())
            .bind(data)
            .execute(&pool)
            .await
            .unwrap();
    }
    for migration in after {
        sqlx::raw_sql(&migration.sql).execute(&pool).await.unwrap();
    }
    let database = Database::new(pool.clone());
    let user = account(&database, "tester", Role::User).await;
    database.assign(user.id, &Unowned::All).await.unwrap();
    let db = user.session;
    let statuses = async || -> Vec<(String, bool)> {
        let page = db.resources("problems", Default::default()).await.unwrap();
        let items = page["items"].as_array().unwrap().iter().rev();
        items
            .map(|item| {
                let status = item["equivalence"]["status"].as_str().unwrap().to_owned();
                (status, item["data"].is_object())
            })
            .collect()
    };
    assert_eq!(statuses().await, vec![("unknown".to_owned(), true); 4]);
    assert_eq!(database.backfill_equivalence().await.unwrap(), 4);
    let names: Vec<String> = statuses().await.into_iter().map(|(s, _)| s).collect();
    assert_eq!(
        names,
        ["canonical", "canonical", "not_applicable", "not_applicable"]
    );
    let hashes: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT canonical_hash FROM storage.problem_equivalence WHERE canonical_hash IS NOT NULL",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(hashes.len(), 1);
}

/// Publish 10 shots, with the given fields added to the metadata.
async fn publish(app: &axum_test::TestServer, fields: serde_json::Value) -> serde_json::Value {
    let mut body = json!({"backend":"device","n_qubits":2,"circuit_hash":"a".repeat(64),
        "circuit_association":"confirmed","counts":{"00":4,"11":6}});
    let fields = fields.as_object().unwrap().clone();
    body.as_object_mut().unwrap().extend(fields);
    let response = app.post("/collections").json(&body).await;
    response.assert_status_ok();
    response.json()
}
/// Number of shots that `/cache/sample` finds, with the given fields added to the request.
async fn available(app: &axum_test::TestServer, fields: serde_json::Value) -> u64 {
    let mut body = json!({"backend":"device","n_qubits":2,"shots":1});
    let fields = fields.as_object().unwrap().clone();
    body.as_object_mut().unwrap().extend(fields);
    let response = app.post("/cache/sample").json(&body).await;
    response.assert_status_ok();
    let answer: serde_json::Value = response.json();
    let shots = answer["available_shots"].as_u64().unwrap();
    assert_eq!(answer["hit"], shots > 0);
    shots
}

#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires PostgreSQL"]
async fn cache_requires_equal_sampler_options(pool: PgPool) {
    let app = server(&Database::new(pool)).await;
    let on = json!({"dynamical_decoupling.enable":true,"execution.rep_delay":0.00025});
    let mut fractional = options(on.clone());
    fractional["backend"] = json!({"use_fractional_gates":true});
    let mut other_sampler = options(on.clone());
    other_sampler["sampler"] = json!("declared");
    // One run per variant, so that the total tells which ones match.
    let variants = [
        options(on.clone()),
        options(json!({})),
        options(json!({"dynamical_decoupling.enable":false})),
        options(json!({"dynamical_decoupling.enable":true})),
        options(json!({"dynamical_decoupling.enable":true,"execution.rep_delay":0.0005})),
        fractional,
        other_sampler,
    ];
    for variant in &variants {
        let stored = publish(&app, json!({"sampler_options":variant})).await;
        assert_eq!(&stored["sampler_options"], variant);
    }
    let unknown = publish(&app, json!({})).await;
    assert!(unknown["sampler_options"].is_null());
    let hash = "a".repeat(64);
    for variant in &variants {
        let request = json!({"circuit_hash":hash,"sampler_options":variant});
        assert_eq!(available(&app, request).await, 10);
        let listed: serde_json::Value = app
            .get("/collections")
            .add_query_param("sampler_options", variant.to_string())
            .await
            .json();
        assert_eq!(listed["items"].as_array().unwrap().len(), 1);
        assert_eq!(&listed["items"][0]["sampler_options"], variant);
    }
    // The result with unknown options stays readable.
    let all: serde_json::Value = app.get("/collections").await.json();
    assert_eq!(all["items"].as_array().unwrap().len(), variants.len() + 1);

    // A request that does not state its options is refused, not answered.
    let body = json!({"backend":"device","n_qubits":2,"shots":1,"circuit_hash":hash});
    app.post("/cache/sample")
        .json(&body)
        .await
        .assert_status(axum::http::StatusCode::UNPROCESSABLE_ENTITY);
}

#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires PostgreSQL"]
async fn sampler_options_are_validated(pool: PgPool) {
    let app = server(&Database::new(pool)).await;
    let many: serde_json::Map<_, _> = (0..65).map(|i| (i.to_string(), json!(1))).collect();
    let invalid = [
        json!("text"),
        json!([]),
        json!({}),
        json!({"scheme":"sampler-options-v1"}),
        json!({"scheme":"sampler-options-v0","sampler":"x","options":{}}),
        json!({"scheme":"sampler-options-v1","sampler":"","options":{}}),
        json!({"scheme":"sampler-options-v1","sampler":"x","options":[]}),
        json!({"scheme":"sampler-options-v1","sampler":"x","options":{},"note":1}),
        json!({"scheme":"sampler-options-v1","sampler":"x","options":{},"backend":null}),
        options(json!({"a":null})),
        options(json!({"a":{"b":1}})),
        options(json!({"":1})),
        options(json!({"a":"x".repeat(257)})),
        options(json!(many)),
    ];
    let hash = "a".repeat(64);
    for value in invalid {
        let body = json!({"backend":"device","n_qubits":2,"circuit_hash":hash,
            "circuit_association":"confirmed","counts":{"00":1},"sampler_options":value});
        app.post("/collections")
            .json(&body)
            .await
            .assert_status_bad_request();
        let body = json!({"backend":"device","n_qubits":2,"shots":1,"circuit_hash":hash,
            "sampler_options":value});
        app.post("/cache/sample")
            .json(&body)
            .await
            .assert_status_bad_request();
        app.get("/collections")
            .add_query_param("sampler_options", value.to_string())
            .await
            .assert_status_bad_request();
    }
    app.get("/collections?sampler_options=%7B")
        .await
        .assert_status_bad_request();
    for hashes in [json!({"circuit_hash":""}), json!({"circuit_hash":"A"})] {
        let mut body = json!({"backend":"device","n_qubits":2,"shots":1,
            "sampler_options":options(json!({}))});
        body.as_object_mut()
            .unwrap()
            .extend(hashes.as_object().unwrap().clone());
        app.post("/cache/sample")
            .json(&body)
            .await
            .assert_status_bad_request();
    }
}

#[sqlx::test(migrations = false)]
#[ignore = "requires PostgreSQL"]
async fn results_stored_before_options_leave_the_cache_only(pool: PgPool) {
    let migrator = sqlx::migrate!("./migrations/postgres");
    let (before, after): (Vec<_>, Vec<_>) = migrator.iter().partition(|m| m.version < 5);
    for migration in before {
        sqlx::raw_sql(&migration.sql).execute(&pool).await.unwrap();
    }
    let block = encode(2, &[(BitString([3, 0, 0, 0]), Value::Count(10))]);
    let id = Uuid::new_v4();
    // The options are only mentioned in the free metadata.
    sqlx::query("INSERT INTO collections(id,result_kind,n_qubits,backend,circuit_hash,circuit_association,metadata,entries,shots,chunks) VALUES($1,'hardware_counts',2,'device',$2,'confirmed','{\"sampler_options\":{}}',1,10,1)")
        .bind(id)
        .bind("a".repeat(64))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO collection_chunks VALUES($1,0,$2,$3,1,10,NULL)")
        .bind(id)
        .bind(&block)
        .bind(osr_server::binary::sha(&block))
        .execute(&pool)
        .await
        .unwrap();
    for migration in after {
        sqlx::raw_sql(&migration.sql).execute(&pool).await.unwrap();
    }
    let database = Database::new(pool);
    let user = account(&database, "tester", Role::User).await;
    database.assign(user.id, &Unowned::All).await.unwrap();
    let app = server_with(&database, Some(&user.key));
    let hash = "a".repeat(64);
    let request = json!({"circuit_hash":hash,"sampler_options":options(json!({}))});
    assert_eq!(available(&app, request).await, 0);
    let found: serde_json::Value = app
        .get(&format!("/collections?circuit_hash={hash}"))
        .await
        .json();
    assert_eq!(found["items"][0]["id"], id.to_string());
    assert!(found["items"][0]["sampler_options"].is_null());
    let shot: serde_json::Value = app.get(&format!("/shots/{id}")).await.json();
    assert_eq!(shot["counts"], json!({"11": 10}));
}

#[test]
fn uploads_started_before_options_existed_can_be_resumed() {
    // Retries compare a hash of this JSON with the one stored at the first attempt.
    let mut upload = input("hardware_counts");
    upload.sampler_options = None;
    let fields = serde_json::to_value(&upload).unwrap();
    let fields: Vec<_> = fields.as_object().unwrap().keys().cloned().collect();
    assert_eq!(
        fields.join(" "),
        "backend calibration_id circuit_association circuit_hash circuit_id executed_at \
         execution_id metadata n_qubits parents problem_id qaoa_p result_kind sources supersedes_id"
    );
}

/// Store a text artifact and return its ID and hash.
async fn document(app: &axum_test::TestServer, format: &str, text: &str) -> (String, String) {
    let response = app
        .post(&format!("/artifacts?format={format}&media_type=text/plain"))
        .bytes(text.to_owned().into())
        .await;
    response.assert_status_ok();
    let value: serde_json::Value = response.json();
    let field = |name: &str| value[name].as_str().unwrap().to_owned();
    (field("id"), field("sha256"))
}

#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires PostgreSQL"]
async fn physical_forms_group_circuits(pool: PgPool) {
    let app = server(&Database::new(pool.clone())).await;
    let (form_id, form_hash) = document(&app, "osr-physical-v1", "form").await;
    let (other_id, other_hash) = document(&app, "osr-physical-v1", "other form").await;
    let physical = |id: &str, hash: &str| json!({"scheme":"osr-physical-v1","hash":hash,"artifact_id":id,"outputs":[[4,0],null]});
    let form = physical(&form_id, &form_hash);
    let mut circuits = Vec::new();
    for (text, physical) in [("a", Some(&form)), ("b", Some(&form)), ("c", None)] {
        let (id, hash) = document(&app, "qasm3", text).await;
        let mut body = json!({"circuit_hash":hash,"fingerprint_scheme":"qasm3-sha256-v1",
            "fingerprint_artifact_id":id,"n_qubits":5,"n_clbits":2,"data":{"bound":true}});
        if let Some(physical) = physical {
            body["physical"] = physical.clone();
        }
        let circuit: serde_json::Value = app.post("/circuits").json(&body).await.json();
        assert_eq!(circuit["physical"], json!(physical));
        publish(
            &app,
            json!({"circuit_hash":hash,"circuit_id":circuit["id"],"sampler_options":options(json!({}))}),
        )
        .await;
        circuits.push((circuit, body));
    }
    let count = async |path: String| {
        let page: serde_json::Value = app.get(&path).await.json();
        page["items"].as_array().unwrap().len()
    };
    for resource in ["circuits", "collections"] {
        assert_eq!(
            count(format!("/{resource}?physical_hash={form_hash}")).await,
            2
        );
        assert_eq!(
            count(format!("/{resource}?physical_hash={other_hash}")).await,
            0
        );
        app.get(&format!("/{resource}?physical_hash=x"))
            .await
            .assert_status_bad_request();
    }
    app.get(&format!("/problems?physical_hash={form_hash}"))
        .await
        .assert_status_bad_request();
    let exact = &circuits[0].1["circuit_hash"];

    // A retry can add the form to a circuit that has none, but not change it.
    let send = async |body: &serde_json::Value| {
        app.post("/circuits")
            .json(body)
            .add_header("Idempotency-Key", "retry")
            .await
    };
    let mut body = circuits[2].1.clone();
    let first: serde_json::Value = send(&body).await.json();
    assert!(first["physical"].is_null());
    body["physical"] = form.clone();
    let second: serde_json::Value = send(&body).await.json();
    assert_eq!(second["id"], first["id"]);
    assert_eq!(second["physical"], form);
    assert_eq!(
        send(&circuits[2].1).await.json::<serde_json::Value>(),
        second
    );
    body["physical"] = physical(&other_id, &other_hash);
    send(&body)
        .await
        .assert_status(axum::http::StatusCode::CONFLICT);

    let mut wrong_scheme = form.clone();
    wrong_scheme["scheme"] = json!("osr-physical-v0");
    let mut extra = form.clone();
    extra["note"] = json!(1);
    let with_outputs = |outputs: serde_json::Value| {
        let mut form = form.clone();
        form["outputs"] = outputs;
        form
    };
    for physical in [
        json!("text"),
        wrong_scheme,
        extra,
        physical(&form_id, &other_hash),
        physical(
            circuits[0].1["fingerprint_artifact_id"].as_str().unwrap(),
            exact.as_str().unwrap(),
        ),
        physical(&Uuid::new_v4().to_string(), &form_hash),
        with_outputs(json!([[4, 0]])),
        with_outputs(json!([[4, 0], [4, 0]])),
        with_outputs(json!([[5, 0], null])),
        with_outputs(json!([[-1, 0], null])),
        with_outputs(json!([[1, 0, 0], null])),
    ] {
        let mut body = circuits[0].1.clone();
        body["physical"] = physical;
        app.post("/circuits")
            .json(&body)
            .await
            .assert_status_bad_request();
    }
    for statement in [
        "UPDATE storage.circuit_forms SET outputs='[]'",
        "DELETE FROM storage.circuit_forms",
    ] {
        assert!(sqlx::query(statement).execute(&pool).await.is_err());
    }
}

/// Finite floats of every magnitude, with as many digits as they need.
fn random_floats(count: usize) -> Vec<f64> {
    use rand::{Rng, SeedableRng, rngs::StdRng};
    let mut rng = StdRng::seed_from_u64(7);
    let mut floats: Vec<f64> = (0..count / 2).map(|_| rng.gen_range(1e-5..1e-3)).collect();
    while floats.len() < count {
        let float = f64::from_bits(rng.r#gen());
        if float.is_finite() {
            floats.push(float);
        }
    }
    floats
}

#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires PostgreSQL"]
async fn floats_come_back_unchanged(pool: PgPool) {
    let app = server(&Database::new(pool)).await;
    let floats = random_floats(4000);
    // `{:?}` writes the shortest text that reads back as the same float.
    let text = |values: &[f64]| {
        let items: Vec<_> = values.iter().map(|v| format!("{v:?}")).collect();
        format!("[{}]", items.join(","))
    };
    // Python reads the answers with a correct parser, like the standard library here.
    let read = |json: &str| -> Vec<f64> {
        let inner = json.trim_start_matches('[').trim_end_matches(']');
        inner.split(',').map(|v| v.parse().unwrap()).collect()
    };
    let between = |body: &str, start: &str, end: char| {
        let from = body.find(start).unwrap() + start.len();
        body[from..from + body[from..].find(end).unwrap()].to_owned()
    };
    let changed = |stored: &str| {
        let found = read(&between(stored, "\"values\":[", ']'));
        assert_eq!(found.len(), floats.len());
        found.iter().zip(&floats).filter(|(a, b)| a != b).count()
    };
    let hash = "a".repeat(64);
    let post = async |path: &str, body: String| {
        let response = app
            .post(path)
            .content_type("application/json")
            .bytes(body.into())
            .await;
        response.assert_status_ok();
        response.text()
    };
    let body = format!(
        r#"{{"backend":"device","n_qubits":2,"counts":{{"00":1}},"metadata":{{"values":{}}}}}"#,
        text(&floats)
    );
    let stored = post("/collections", body).await;
    assert_eq!(changed(&stored), 0);
    let body = format!(r#"{{"backend":"x","data":{{"values":{}}}}}"#, text(&floats));
    let stored = post("/calibrations", body).await;
    assert_eq!(changed(&stored), 0);
    for block in floats[..3200].chunks(64) {
        let options: Vec<_> = (block.iter().enumerate())
            .map(|(i, v)| format!(r#""o{i}":{v:?}"#))
            .collect();
        let options = format!(
            r#"{{"scheme":"sampler-options-v1","sampler":"x","options":{{{}}}}}"#,
            options.join(",")
        );
        let body = format!(
            r#"{{"backend":"device","n_qubits":2,"circuit_hash":"{hash}","circuit_association":"confirmed","counts":{{"00":1}},"sampler_options":{options}}}"#
        );
        let stored = post("/collections", body).await;
        for (i, value) in block.iter().enumerate() {
            let found = between(&stored, &format!("\"o{i}\":"), ',');
            let found = found.trim_end_matches('}');
            assert_eq!(found.parse::<f64>().unwrap(), *value, "option {value:?}");
        }
        let listed: serde_json::Value = app
            .get("/collections")
            .add_query_param("sampler_options", &options)
            .await
            .json();
        assert_eq!(listed["items"].as_array().unwrap().len(), 1);
    }
}

#[sqlx::test(migrations = "./migrations/postgres")]
#[ignore = "requires PostgreSQL"]
async fn sampling_never_merges_circuits_with_other_bit_orders(pool: PgPool) {
    let app = server(&Database::new(pool)).await;
    let (form_id, form_hash) = document(&app, "osr-physical-v1", "form").await;
    for (text, outputs, counts) in [
        ("a", json!([[0, 0], [1, 0]]), json!({"01":100})),
        ("b", json!([[1, 0], [0, 0]]), json!({"10":100})),
    ] {
        let (id, hash) = document(&app, "qasm3", text).await;
        let circuit: serde_json::Value = app
            .post("/circuits")
            .json(
                &json!({"circuit_hash":hash,"fingerprint_scheme":"qasm3-sha256-v1",
                "fingerprint_artifact_id":id,"n_qubits":2,"n_clbits":2,"data":{"bound":true},
                "physical":{"scheme":"osr-physical-v1","hash":form_hash,"artifact_id":form_id,
                "outputs":outputs}}),
            )
            .await
            .json();
        app.post("/collections")
            .json(&json!({"backend":"device","n_qubits":2,"circuit_hash":hash,
                "circuit_id":circuit["id"],"circuit_association":"confirmed",
                "counts":counts,"sampler_options":options(json!({}))}))
            .await
            .assert_status_ok();
        let request = json!({"circuit_hash":hash,"sampler_options":options(json!({}))});
        assert_eq!(available(&app, request).await, 100);
    }
    // The physical hash does not identify the order of the bits, so it cannot be used here.
    for circuit_hash in [json!(null), json!("a".repeat(64))] {
        let mut body = json!({"backend":"device","n_qubits":2,"shots":200,
            "physical_hash":form_hash,"sampler_options":options(json!({}))});
        if !circuit_hash.is_null() {
            body["circuit_hash"] = circuit_hash;
        }
        app.post("/cache/sample")
            .json(&body)
            .await
            .assert_status(axum::http::StatusCode::UNPROCESSABLE_ENTITY);
    }
}
