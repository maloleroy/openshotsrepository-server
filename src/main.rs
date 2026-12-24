use chrono::{Duration as Days, Utc};
use clap::{Args, Parser, Subcommand};
use osr_server::{
    AppState, MIGRATIONS,
    access::{DEFAULT_QUOTA, Database, Role},
    connect, create_router, equivalence,
    operator::Unowned,
};
use sqlx::PgPool;
use std::{process::ExitCode, sync::Arc, time::Duration};
use uuid::Uuid;

type Outcome<T = ()> = Result<T, Box<dyn std::error::Error>>;
/// Time between two looks at the problems whose equivalence is still undecided.
const BACKFILL_INTERVAL: Duration = Duration::from_secs(600);

/// Server of the Open Shots Repository, and its administration.
///
/// Without a command, updates the database and starts the server. Settings come from the
/// environment, see docs/deployment.md.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}
#[derive(Subcommand)]
enum Command {
    /// Update the database, then start the server (the default)
    Serve,
    /// Update the database to this version of the server
    Migrate,
    /// Create and change accounts
    #[command(subcommand)]
    Account(Account),
    /// Issue, list and revoke API keys
    #[command(subcommand)]
    Key(Key),
    /// Handle the records that were stored before accounts existed, and erase public ones
    #[command(subcommand)]
    Records(Records),
    /// Print the last decisions about publications, newest first
    Log {
        #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(i64).range(1..))]
        limit: i64,
    },
}
#[derive(Subcommand)]
enum Account {
    /// Create an account. Its name is public: it is shown on what it publishes
    Create {
        name: String,
        /// user or moderator
        #[arg(long, default_value = "user")]
        role: Role,
        /// Storage for private records, in bytes. The default is that of the server, and moderators
        /// have no limit
        #[arg(long, value_parser = clap::value_parser!(i64).range(0..))]
        quota: Option<i64>,
    },
    List,
    /// Make an account a user or a moderator
    Role {
        account: String,
        role: Role,
    },
    /// Change the storage of an account, in bytes. Without a number, use that of the server
    Quota {
        account: String,
        #[arg(value_parser = clap::value_parser!(i64).range(0..))]
        bytes: Option<i64>,
    },
    /// Refuse the keys of an account. Its records do not change
    Disable {
        account: String,
    },
    Enable {
        account: String,
    },
}
#[derive(Subcommand)]
enum Key {
    /// Issue a key and print it. It cannot be shown again
    Create {
        account: String,
        /// Where the key is used, for the list of keys
        #[arg(long, default_value = "")]
        label: String,
        #[arg(long, value_parser = clap::value_parser!(i64).range(1..=36500))]
        expires_in_days: Option<i64>,
    },
    List {
        account: String,
    },
    /// Revoke a key by its ID: the second group of digits of osr_key_<account>_<ID>_<secret>
    Revoke {
        id: Uuid,
    },
}
#[derive(Subcommand)]
enum Records {
    /// Count the records without an owner
    Unowned,
    /// Give records without an owner to an account. They stay private, and count in its quota
    Assign {
        account: String,
        #[command(flatten)]
        which: Which,
    },
    /// Make records without an owner public, for good, without a contributor
    Publish {
        /// Why, for the log of decisions
        #[arg(long)]
        reason: String,
        #[command(flatten)]
        which: Which,
    },
    /// Destroy the content of public records for good, for example after a legal request.
    /// Moderators can hide a record without destroying it
    Erase {
        /// Why. Everyone who asks for these records reads it, unless they were already withdrawn
        #[arg(long)]
        reason: String,
        /// Erase. Without this, only show what would be erased
        #[arg(long)]
        confirm: bool,
        #[arg(required = true)]
        records: Vec<Uuid>,
    },
}
#[derive(Args)]
#[group(required = true, multiple = false)]
struct Which {
    /// Every record without an owner
    #[arg(long)]
    all: bool,
    /// These records, and those that they refer to
    records: Vec<Uuid>,
}
impl From<Which> for Unowned {
    fn from(which: Which) -> Self {
        if which.all {
            Self::All
        } else {
            Self::Records(which.records)
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let Err(error) = run().await else {
        return ExitCode::SUCCESS;
    };
    eprintln!("error: {error}");
    let mut cause = error.source();
    while let Some(error) = cause {
        eprintln!("cause: {error}");
        cause = error.source();
    }
    ExitCode::FAILURE
}

async fn run() -> Outcome {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "osr_server=info,tower_http=info".into()),
        )
        // Standard output is for the answers of the commands.
        .with_writer(std::io::stderr)
        .init();
    let command = Cli::parse().command.unwrap_or(Command::Serve);
    let url = std::env::var("DATABASE_URL")
        .map_err(|_| "DATABASE_URL must point to PostgreSQL; see docs/deployment.md")?;
    let pool = connect(&url).await?;
    if !matches!(command, Command::Serve | Command::Migrate) {
        check_version(&pool).await?;
    }
    let work_limit = match std::env::var("OSR_EQUIVALENCE_WORK_LIMIT") {
        Ok(limit) => limit.parse::<u32>()?.into(),
        Err(_) => equivalence::DEFAULT_WORK_LIMIT,
    };
    let quota = match std::env::var("OSR_DEFAULT_QUOTA_BYTES") {
        Ok(quota) => quota.parse::<i64>()?,
        Err(_) => DEFAULT_QUOTA,
    };
    if quota < 0 {
        return Err("OSR_DEFAULT_QUOTA_BYTES cannot be negative".into());
    }
    let db = Database::with_work_limit(pool.clone(), work_limit).with_default_quota(quota);
    match command {
        Command::Serve => {
            MIGRATIONS.run(&pool).await?;
            serve(db).await
        }
        Command::Migrate => Ok(MIGRATIONS.run(&pool).await?),
        Command::Account(command) => account(&db, command).await,
        Command::Key(command) => key(&db, command).await,
        Command::Records(command) => records(&db, command).await,
        Command::Log { limit } => {
            for decision in db.moderation_log(limit).await? {
                println!("{decision}");
            }
            Ok(())
        }
    }
}

/// Commands do not update the database: a server of another version may be using it.
async fn check_version(pool: &PgPool) -> Outcome {
    let expected = MIGRATIONS.iter().map(|m| m.version).max();
    let known: Option<String> = sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations')::text")
        .fetch_one(pool)
        .await?;
    let current: Option<i64> = match known {
        Some(_) => {
            sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations WHERE success")
                .fetch_one(pool)
                .await?
        }
        None => None,
    };
    if current != expected {
        return Err(format!(
            "the database has version {current:?}, and this program needs {expected:?}: \
             start the server once, or run `osr-server migrate`"
        )
        .into());
    }
    Ok(())
}

async fn account(db: &Database, command: Account) -> Outcome {
    match command {
        Account::Create { name, role, quota } => {
            println!("{}", db.create_account(&name, role, quota).await?);
        }
        Account::List => {
            for account in db.accounts().await? {
                println!("{account}");
            }
        }
        Account::Role { account, role } => {
            db.set_role(db.find_account(&account).await?, role).await?;
        }
        Account::Quota { account, bytes } => {
            let account = db.find_account(&account).await?;
            db.set_quota(account, bytes).await?;
            if db.usage(account).await?.1.is_none() {
                eprintln!(
                    "Moderators have no quota: this one applies if the account becomes a user."
                );
            }
        }
        Account::Disable { account } => {
            db.set_active(db.find_account(&account).await?, false)
                .await?;
        }
        Account::Enable { account } => {
            db.set_active(db.find_account(&account).await?, true)
                .await?;
        }
    }
    Ok(())
}

async fn key(db: &Database, command: Key) -> Outcome {
    match command {
        Key::Create {
            account,
            label,
            expires_in_days,
        } => {
            let account = db.find_account(&account).await?;
            let expires_at = expires_in_days.map(|days| Utc::now() + Days::days(days));
            let key = db.create_key(account, &label, expires_at).await?;
            eprintln!(
                "Copy this key now, it cannot be shown again. Its ID is {}.",
                key.id()
            );
            println!("{}", key.reveal());
        }
        Key::List { account } => {
            for key in db.keys(db.find_account(&account).await?).await? {
                println!("{key}");
            }
        }
        Key::Revoke { id } => db.revoke_key(id).await?,
    }
    Ok(())
}

async fn records(db: &Database, command: Records) -> Outcome {
    match command {
        Records::Unowned => {
            for (kind, count) in db.unowned().await? {
                println!("{kind}\t{count}");
            }
        }
        Records::Publish { reason, which } => {
            println!("{}", db.publish(&which.into(), &reason).await?);
        }
        Records::Erase {
            reason,
            confirm,
            records,
        } => {
            let erasure = db.erase(&records, &reason, confirm).await?;
            for (id, kind) in &erasure.records {
                println!("{kind}\t{id}");
            }
            for (ids, what) in [
                (
                    &erasure.dependents,
                    "public records refer to these. They stay public",
                ),
                (
                    &erasure.references,
                    "other records are used by these. They keep their content",
                ),
            ] {
                if !ids.is_empty() {
                    let ids: Vec<_> = ids.iter().map(Uuid::to_string).collect();
                    eprintln!("{} {what}: {}", ids.len(), ids.join(" "));
                }
            }
            eprintln!(
                "{}",
                if confirm {
                    "Erased. Older backups still have this content."
                } else {
                    "Nothing was erased. Add --confirm to destroy the content of these records for good."
                }
            );
        }
        Records::Assign { account, which } => {
            let account = db.find_account(&account).await?;
            println!("{}", db.assign(account, &which.into()).await?);
            let (used, quota) = db.usage(account).await?;
            if let Some(quota) = quota.filter(|quota| used > *quota) {
                eprintln!(
                    "This account now uses {used} of its {quota} bytes. It can read, search and \
                     delete, but stores nothing more until `account quota` gives it more."
                );
            }
        }
    }
    Ok(())
}

async fn serve(db: Database) -> Outcome {
    let db = Arc::new(db);
    let unowned: i64 = db.unowned().await?.iter().map(|(_, count)| count).sum();
    if unowned > 0 {
        tracing::warn!(
            unowned,
            "records stored before accounts existed are hidden: see `osr-server records --help`"
        );
    }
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
