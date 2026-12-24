//! Accounts and servers for the tests.
use axum::http::header::AUTHORIZATION;
use osr_server::{
    AppState,
    access::{Database, Role, Session, Viewer},
    create_router,
};
use sqlx::PgPool;
use std::sync::Arc;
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
