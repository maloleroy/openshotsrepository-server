//! Records stored before accounts existed: the migration hides them, the operator assigns them.
use crate::common::*;
use osr_server::{
    MIGRATIONS,
    access::{Database, Role},
    binary::sha,
    operator::Unowned,
};
use serde_json::json;
use sqlx::PgPool;
use std::collections::BTreeMap;
use uuid::Uuid;

async fn migrate(pool: &PgPool, versions: std::ops::Range<i64>) {
    for migration in MIGRATIONS.iter().filter(|m| versions.contains(&m.version)) {
        sqlx::raw_sql(&migration.sql).execute(pool).await.unwrap();
    }
}

/// One record of each kind as the previous server stored them, with the `copy` in their content,
/// and an upload in progress. Returns the ID of each table.
const OLD_RECORDS: &str = r#"
WITH ids AS (SELECT n, $1::text||'-'||n AS name, md5($1::text||n||'a')::uuid AS a, md5($1::text||n||'f')::uuid AS f,
    md5($1::text||n||'s')::uuid AS s, md5($1::text||n||'p')::uuid AS p, md5($1::text||n||'o')::uuid AS o,
    md5($1::text||n||'c')::uuid AS c, md5($1::text||n||'k')::uuid AS k, md5($1::text||n||'e')::uuid AS e,
    md5($1::text||n||'r')::uuid AS r, md5($1::text||n||'q')::uuid AS q, md5($1::text||n||'u')::uuid AS u
    FROM generate_series(1,$2::int) n),
print AS (INSERT INTO artifacts(id,sha256,format,media_type,content,size)
    SELECT a, encode(sha256(convert_to(name,'UTF8')),'hex'), 'qasm3', 'text/plain', convert_to(name,'UTF8'), length(name) FROM ids),
form AS (INSERT INTO artifacts(id,sha256,format,media_type,content,size)
    SELECT f, encode(sha256(convert_to('form '||name,'UTF8')),'hex'), 'osr-physical-v1', 'text/plain', convert_to('form '||name,'UTF8'), 5+length(name) FROM ids),
source AS (INSERT INTO sources(id,uri,sha256,artifact_id,data,idempotency_key,request_hash)
    SELECT s, 'file:'||name, encode(sha256(convert_to(name,'UTF8')),'hex'), a, '{}', 's '||name, 'h' FROM ids),
problem AS (INSERT INTO problems(id,kind,n_variables,data,idempotency_key,request_hash)
    SELECT p, 'maxcut', 2, '{"edges":[[0,1,1]]}', 'p '||name, 'h' FROM ids),
solution AS (INSERT INTO solutions(id,problem_id,state,status,data,idempotency_key,request_hash)
    SELECT o, p, sha256('x'), 'optimal', '{}', 'o '||name, 'h' FROM ids),
circuit AS (INSERT INTO circuits(id,circuit_hash,fingerprint_scheme,fingerprint_artifact_id,n_qubits,n_clbits,problem_id,data,request_hash)
    SELECT c, encode(sha256(convert_to(name,'UTF8')),'hex'), 'qasm3-sha256-v1', a, 2, 2, p, '{"bound":true}', 'h' FROM ids),
circuit_form AS (INSERT INTO circuit_forms(circuit_id,scheme,hash,artifact_id,outputs)
    SELECT c, 'osr-physical-v1', encode(sha256(convert_to('form '||name,'UTF8')),'hex'), f, '[[0,0],[1,0]]' FROM ids),
calibration AS (INSERT INTO calibrations(id,backend,data,idempotency_key,request_hash)
    SELECT k, 'device', '{}', 'k '||name, encode(sha256(convert_to('{"backend":"device","data":{}}','UTF8')),'hex') FROM ids),
execution AS (INSERT INTO executions(id,backend,circuit_id,calibration_id,job_id,data,request_hash)
    SELECT e, 'device', c, k, 'job '||name, '{}', 'h' FROM ids),
upload AS (INSERT INTO uploads(id,metadata,idempotency_key,request_hash,completed)
    SELECT r, '{}'::jsonb, 'r '||name, 'h', TRUE FROM ids UNION ALL
    SELECT u, '{"n_qubits":2,"backend":"device"}', 'u '||name, 'h', FALSE FROM ids),
first AS (INSERT INTO collections(id,result_kind,n_qubits,backend,circuit_hash,circuit_association,circuit_id,problem_id,execution_id,calibration_id,metadata,entries,shots,chunks,sampler_options)
    SELECT q, 'hardware_counts', 2, 'device', encode(sha256(convert_to(name,'UTF8')),'hex'), 'confirmed', c, p, e, k, '{}', 2, 10, 1, $4 FROM ids),
collection AS (INSERT INTO collections(id,result_kind,n_qubits,backend,circuit_hash,circuit_association,circuit_id,problem_id,execution_id,calibration_id,supersedes_id,metadata,entries,shots,chunks,sampler_options)
    SELECT r, 'hardware_counts', 2, 'device', encode(sha256(convert_to(name,'UTF8')),'hex'), 'confirmed', c, p, e, k, q, '{}', 2, 10, 1, $4 FROM ids),
chunk AS (INSERT INTO collection_chunks SELECT q, 0, $3, encode(sha256($3),'hex'), 2, 10, NULL::float8 FROM ids
    UNION ALL SELECT r, 0, $3, encode(sha256($3),'hex'), 2, 10, NULL::float8 FROM ids),
link AS (INSERT INTO collection_sources SELECT r, s, '{}' FROM ids)
INSERT INTO collection_parents SELECT r, q FROM ids"#;
async fn fill(pool: &PgPool, name: &str, copies: i32) {
    sqlx::query(OLD_RECORDS)
        .bind(name)
        .bind(copies)
        .bind(block())
        .bind(options())
        .execute(pool)
        .await
        .unwrap();
}
/// IDs of the first copy of each record, by the letters used above, and of its upload (`u`).
async fn ids(pool: &PgPool, name: &str) -> BTreeMap<String, Uuid> {
    let ids: Vec<(String, Uuid)> = sqlx::query_as(
        "SELECT letter,md5($1::text||'1'||letter)::uuid FROM string_to_table('afspockerqu',NULL) letter",
    )
    .bind(name)
    .fetch_all(pool)
    .await
    .unwrap();
    ids.into_iter().collect()
}
/// All that the previous server stored, table by table.
async fn content(pool: &PgPool, schema: &str) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for table in [
        "artifacts",
        "sources",
        "problems",
        "solutions",
        "circuits",
        "circuit_forms",
        "calibrations",
        "executions",
        "collections",
        "collection_chunks",
        "collection_sources",
        "collection_parents",
        "problem_equivalence",
        "uploads",
        "upload_chunks",
    ] {
        // Columns that moved to the register, or that are new.
        let sql = format!(
            "SELECT COALESCE(md5(string_agg(row,E'\\n' ORDER BY row)),'') FROM (SELECT (to_jsonb(t)\
             -'{{idempotency_key,request_hash,owner_id,bytes,charged,private}}'::text[])::text AS row FROM {schema}.{table} t) rows"
        );
        let hash = sqlx::query_scalar(&sql).fetch_one(pool).await.unwrap();
        found.push((table.into(), hash));
    }
    found
}

#[sqlx::test(migrations = false)]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn old_records_stay_hidden_until_the_operator_assigns_them(pool: PgPool) {
    migrate(&pool, 1..7).await;
    fill(&pool, "one", 3).await;
    fill(&pool, "two", 1).await;
    let old = content(&pool, "public").await;
    migrate(&pool, 7..i64::MAX).await;
    assert_eq!(content(&pool, "storage").await, old);

    let db = Database::new(pool.clone());
    let http = Http::new(&db);
    let user = account(&db, "user", Role::User).await;
    let other = account(&db, "other", Role::User).await;
    let judge = account(&db, "judge", Role::Moderator).await;
    let (one, two) = (ids(&pool, "one").await, ids(&pool, "two").await);
    let get = async |key: Option<&str>, path: String| http.get(key, &path).await;
    let count = async |key: Option<&str>| http.list(key, "/collections").await.len();
    for key in [None, Some(&*user.key), Some(&*judge.key)] {
        assert_eq!(count(key).await, 0);
        for id in one.values() {
            assert_eq!(get(key, format!("/records/{id}")).await.status, 404);
        }
        // Whoever imported it gets a new copy, not the hidden one, nor an error that reveals it.
        if key.is_some() {
            let stored = store_file(&http, key, "qasm3", "one-1").await.id();
            assert_ne!(stored, one["a"].to_string());
        }
    }
    assert_eq!(
        db.unowned()
            .await
            .unwrap()
            .iter()
            .map(|(_, n)| n)
            .sum::<i64>(),
        40
    );

    // One collection, with everything that it refers to, but not its copies.
    let moved = db
        .assign(other.id, &Unowned::Records(vec![two["r"]]))
        .await
        .unwrap();
    assert_eq!(moved, 9); // not the solution, which refers to the problem
    assert_eq!(count(Some(&other.key)).await, 1);
    assert_eq!(count(Some(&user.key)).await, 0);
    let path = format!("/problems/{}", two["p"]);
    assert_eq!(get(Some(&other.key), path.clone()).await.status, 200);
    assert_eq!(get(Some(&user.key), path).await.status, 404);
    // Its solution cannot go to someone who cannot read the problem.
    let refused = db
        .assign(user.id, &Unowned::Records(vec![two["o"]]))
        .await
        .unwrap_err();
    assert!(
        refused.to_string().contains("assigned to another account"),
        "{refused}"
    );
    for wrong in [vec![], vec![Uuid::new_v4()], vec![two["r"]], vec![two["u"]]] {
        assert!(db.assign(user.id, &Unowned::Records(wrong)).await.is_err());
    }
    db.assign(other.id, &Unowned::Records(vec![two["o"]]))
        .await
        .unwrap();
    // The user already stored the same bytes as one of these: both copies remain.
    assert_eq!(db.assign(user.id, &Unowned::All).await.unwrap(), 30);
    assert!(db.assign(user.id, &Unowned::All).await.is_err());
    assert!(db.unowned().await.unwrap().is_empty());
    for (letter, id) in &one {
        let status = if letter == "u" { 404 } else { 200 };
        assert_eq!(
            get(Some(&user.key), format!("/records/{id}")).await.status,
            status
        );
        for key in [None, Some(&*other.key), Some(&*judge.key)] {
            assert_eq!(get(key, format!("/records/{id}")).await.status, 404);
        }
    }

    // They work like any other private record: search, cache, retries, uploads in progress.
    let key = Some(&*user.key);
    assert_eq!(count(key).await, 3); // corrections replace the first results
    assert_eq!(
        http.list(key, "/collections?include_superseded=true")
            .await
            .len(),
        6
    );
    let sample = json!({"backend":"device","circuit_hash":sha(b"one-1"),"n_qubits":2,"shots":10,
        "sampler_options":options()});
    assert_eq!(
        http.post(key, "/cache/sample", sample).await.ok()["hit"],
        true
    );
    let headers = [("Idempotency-Key", "k one-1")];
    let body = Body::Json(json!({"backend":"other"}));
    let retry = http
        .send_with(key, "POST", "/calibrations", body, &headers)
        .await;
    assert_eq!(
        retry.status, 409,
        "a retry of the import finds the stored record"
    );
    let upload = format!("/uploads/{}", one["u"]);
    let chunk = http
        .send(
            key,
            "PUT",
            &format!("{upload}/chunks/0"),
            Body::Bytes(block()),
        )
        .await;
    assert_eq!(chunk.status, 204);
    http.post(key, &format!("{upload}/finalize"), json!({}))
        .await
        .ok();
    let deleted = http.delete(key, &format!("/records/{}", one["r"])).await;
    assert_eq!(deleted.status, 200);
    assert_eq!(count(key).await, 4);
    // What each account stores was counted.
    let wrong: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM storage.accounts a WHERE used_bytes=0 AND name<>'judge' OR used_bytes<>\
         (SELECT COALESCE(sum(charged),0)::bigint FROM storage.records WHERE owner_id=a.id)+\
         (SELECT COALESCE(sum(charged),0)::bigint FROM storage.uploads WHERE owner_id=a.id)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(wrong, 0);
}

/// Retries that this account and the previous server both know are ambiguous.
#[sqlx::test(migrations = false)]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn assignment_refuses_ambiguous_retries(pool: PgPool) {
    migrate(&pool, 1..7).await;
    fill(&pool, "one", 1).await;
    migrate(&pool, 7..i64::MAX).await;
    let db = Database::new(pool.clone());
    let http = Http::new(&db);
    let user = account(&db, "user", Role::User).await;
    let headers = [("Idempotency-Key", "k one-1")];
    let body = Body::Json(json!({"backend":"device"}));
    let sent = http
        .send_with(Some(&user.key), "POST", "/calibrations", body, &headers)
        .await;
    let error = db
        .assign(user.id, &Unowned::All)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains(r#""k one-1""#), "{error}");
    assert_eq!(db.unowned().await.unwrap().len(), 8);
    http.delete(Some(&user.key), &format!("/records/{}", sent.id()))
        .await
        .ok();
    assert_eq!(db.assign(user.id, &Unowned::All).await.unwrap(), 10);
}

/// A whole database goes to one account at once, even beyond its quota.
#[sqlx::test(migrations = false)]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn a_large_database_can_be_assigned_at_once(pool: PgPool) {
    migrate(&pool, 1..7).await;
    fill(&pool, "many", 3000).await;
    migrate(&pool, 7..i64::MAX).await;
    let db = Database::new(pool.clone()).with_default_quota(1 << 20);
    let http = Http::new(&db);
    let user = account(&db, "user", Role::User).await;
    let key = Some(&*user.key);
    let start = std::time::Instant::now();
    assert_eq!(db.assign(user.id, &Unowned::All).await.unwrap(), 30_000);
    println!("30000 records assigned in {:?}", start.elapsed());
    let (used, quota) = db.usage(user.id).await.unwrap();
    assert!(used > 30_000 * 1024 && quota == Some(1 << 20));

    // Everything still works but storing more, and the answer says why and what to do.
    assert_eq!(http.list(key, "/collections").await.len(), 3000);
    let refused = store_file(&http, key, "text", "new").await;
    assert_eq!(refused.status, 413);
    for text in [
        &used.to_string(),
        "of its 1048576 bytes",
        "ask the operator for more",
    ] {
        assert!(refused.text.contains(text), "{refused:?}");
    }
    let account = http.get(key, "/account").await.ok();
    assert_eq!(
        (&account["used_bytes"], &account["quota_bytes"]),
        (&json!(used), &json!(quota))
    );
    let first = ids(&pool, "many").await;
    http.delete(key, &format!("/records/{}?unused=true", first["r"]))
        .await
        .ok();
    db.set_quota(user.id, Some(1 << 30)).await.unwrap();
    store_file(&http, key, "text", "new").await.ok();
}

/// They can also become public at once, and be withdrawn again.
#[sqlx::test(migrations = false)]
#[ignore = "requires DATABASE_URL pointing to a disposable PostgreSQL server"]
async fn a_large_database_can_be_published_at_once(pool: PgPool) {
    migrate(&pool, 1..7).await;
    fill(&pool, "many", 3000).await;
    migrate(&pool, 7..i64::MAX).await;
    let db = Database::new(pool.clone());
    let http = Http::new(&db);
    let moderator = account(&db, "moderator", Role::Moderator).await;
    let start = std::time::Instant::now();
    let done = db.publish(&Unowned::All, "known sources").await.unwrap();
    assert_eq!(done, 30_000);
    println!("30000 records published in {:?}", start.elapsed());
    let listed = http.list(None, "/collections").await;
    assert_eq!(listed.len(), 3000);
    let start = std::time::Instant::now();
    let input = json!({"records":listed[..1000],"reason":"wrong","leave_dependents":true});
    let key = Some(&*moderator.key);
    let done = http.post(key, "/moderation/withdrawals", input).await.ok();
    println!("1000 records withdrawn in {:?}", start.elapsed());
    assert!(start.elapsed().as_secs() < 5);
    // The results that they corrected are current again.
    assert_eq!(done["current_again"].as_array().unwrap().len(), 1000);
    let now = http.list(None, "/collections").await;
    assert_eq!(now.len(), 3000);
    assert!(!now.iter().any(|id| listed[..1000].contains(id)));
}
