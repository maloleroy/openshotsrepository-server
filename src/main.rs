use osr_server::{AppState, create_router, db::Database, equivalence, init_db};
use std::{sync::Arc, time::Duration};
/// Time between two looks at the problems whose equivalence is still undecided.
const BACKFILL_INTERVAL: Duration = Duration::from_secs(600);
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "osr_server=info,tower_http=info".into()),
        )
        .init();
    let url = std::env::var("DATABASE_URL")
        .map_err(|_| "DATABASE_URL must point to PostgreSQL; see docs/deployment.md")?;
    let pool = init_db(&url).await?;
    let work_limit = match std::env::var("OSR_EQUIVALENCE_WORK_LIMIT") {
        Ok(limit) => limit.parse::<u32>()?.into(),
        Err(_) => equivalence::DEFAULT_WORK_LIMIT,
    };
    let db = Arc::new(Database::with_work_limit(pool, work_limit));
    let app = create_router(AppState { db: db.clone() });
    let addr = std::env::var("OSR_BIND_ADDR").unwrap_or_else(|_| "127.0.0.1:8000".into());
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!(address=%addr,"server ready");
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(BACKFILL_INTERVAL);
        loop {
            interval.tick().await;
            match db.backfill_equivalence().await {
                Ok(0) => {}
                Ok(count) => tracing::info!(count, "analysed the equivalence of stored problems"),
                Err(error) => tracing::error!(%error, "equivalence backfill stopped"),
            }
        }
    });
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let ctrl_c = async {
                tokio::signal::ctrl_c()
                    .await
                    .expect("install Ctrl-C handler")
            };
            #[cfg(unix)]
            {
                let mut terminate =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                        .expect("install SIGTERM handler");
                tokio::select! {_=ctrl_c=>{},_=terminate.recv()=>{}}
            }
            #[cfg(not(unix))]
            ctrl_c.await;
        })
        .await?;
    Ok(())
}
