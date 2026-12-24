//! API keys: `osr_key_<account>_<key>_<secret>`, in lowercase hexadecimal.
//!
//! The fixed prefix lets scanners recognise a leaked key, and its ID is the one to revoke. Only
//! the SHA-256 of a key is stored: with 256 random bits, a slow hash would not add anything.
use crate::{
    access::{Caller, Database, Role, Session},
    error::{AppError, bad},
};
use chrono::{DateTime, Utc};
use rand::{RngCore, rngs::OsRng};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, Row};
use subtle::ConstantTimeEq;
use uuid::Uuid;

const PREFIX: &str = "osr_key_";
/// Valid keys that an account can have at a time.
const MAX_KEYS: i64 = 50;

/// A key that can still be read. It has no `Debug` or `Display`, so that it is not logged.
pub struct ApiKey {
    account: Uuid,
    id: Uuid,
    text: String,
}
impl ApiKey {
    fn generate(account: Uuid) -> Self {
        let mut secret = [0u8; 32];
        OsRng.fill_bytes(&mut secret);
        let secret: String = secret.iter().map(|byte| format!("{byte:02x}")).collect();
        let id = Uuid::new_v4();
        let text = format!("{PREFIX}{}_{}_{secret}", account.simple(), id.simple());
        Self { account, id, text }
    }
    fn parse(text: &str) -> Option<Self> {
        let hex = |part: &str, length: usize| {
            let valid = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
            part.len() == length && part.bytes().all(valid)
        };
        let mut parts = text.strip_prefix(PREFIX)?.split('_');
        let (account, id, secret) = (parts.next()?, parts.next()?, parts.next()?);
        if parts.next().is_some() || !hex(account, 32) || !hex(id, 32) || !hex(secret, 64) {
            return None;
        }
        Some(Self {
            account: account.parse().ok()?,
            id: id.parse().ok()?,
            text: text.into(),
        })
    }
    fn sha256(&self) -> [u8; 32] {
        Sha256::digest(&self.text).into()
    }
    pub fn id(&self) -> Uuid {
        self.id
    }
    /// The key, to be shown once to its user.
    pub fn reveal(&self) -> &str {
        &self.text
    }
    /// Store the hash of a new key.
    pub(crate) async fn create(
        conn: &mut PgConnection,
        account: Uuid,
        label: &str,
        expires_at: Option<DateTime<Utc>>,
        created_with: Option<Uuid>,
    ) -> Result<Self, AppError> {
        if label.chars().count() > 100 || label.chars().any(char::is_control) {
            return Err(bad("the label of a key has at most 100 characters"));
        }
        if expires_at.is_some_and(|time| time <= Utc::now()) {
            return Err(bad("a key must expire in the future"));
        }
        let valid: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM storage.api_keys WHERE account_id=$1 AND revoked_at IS NULL \
             AND (expires_at IS NULL OR expires_at>clock_timestamp())",
        )
        .bind(account)
        .fetch_one(&mut *conn)
        .await?;
        if valid >= MAX_KEYS {
            return Err(AppError::Conflict(format!(
                "an account has at most {MAX_KEYS} valid keys: revoke one first"
            )));
        }
        let key = Self::generate(account);
        sqlx::query("INSERT INTO storage.api_keys(id,account_id,sha256,label,expires_at,created_with) VALUES($1,$2,$3,$4,$5,$6)")
            .bind(key.id)
            .bind(account)
            .bind(&key.sha256()[..])
            .bind(label)
            .bind(expires_at)
            .bind(created_with)
            .execute(conn)
            .await?;
        Ok(key)
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyInput {
    #[serde(default)]
    pub label: String,
    pub expires_at: Option<DateTime<Utc>>,
}

const DESCRIPTION: &str = "jsonb_build_object('id',k.id,'label',k.label,'created_with',k.created_with,\
    'created_at',k.created_at,'expires_at',k.expires_at,'revoked_at',k.revoked_at)";

/// The keys of an account, newest first. Never their hashes.
pub(crate) async fn list(conn: &mut PgConnection, account: Uuid) -> Result<Vec<Value>, AppError> {
    let sql = format!(
        "SELECT {DESCRIPTION} FROM storage.api_keys k WHERE account_id=$1 ORDER BY created_at DESC,id DESC LIMIT 1000"
    );
    Ok(sqlx::query_scalar(&sql)
        .bind(account)
        .fetch_all(conn)
        .await?)
}

impl Database {
    /// The account that a key belongs to. All failures give the same answer.
    pub async fn authenticate(&self, text: &str) -> Result<Caller, AppError> {
        let key = ApiKey::parse(text).ok_or(AppError::InvalidKey)?;
        let row = sqlx::query(
            "SELECT k.sha256,a.role FROM storage.api_keys k JOIN storage.accounts a ON a.id=k.account_id \
             WHERE k.id=$1 AND a.id=$2 AND a.active AND k.revoked_at IS NULL \
             AND (k.expires_at IS NULL OR k.expires_at>clock_timestamp())",
        )
        .bind(key.id)
        .bind(key.account)
        .fetch_optional(&mut *self.unfiltered().await?)
        .await?
        .ok_or(AppError::InvalidKey)?;
        let stored: Vec<u8> = row.get("sha256");
        if !bool::from(stored.ct_eq(&key.sha256())) {
            return Err(AppError::InvalidKey);
        }
        Ok(Caller {
            account: key.account,
            key: key.id,
            role: row.get::<String, _>("role").parse::<Role>()?,
        })
    }
}

impl Session {
    pub async fn account(&self) -> Result<Value, AppError> {
        let caller = self.caller()?;
        let mut account: Value = sqlx::query_scalar(
            "SELECT jsonb_build_object('id',id,'name',name,'role',role,'used_bytes',used_bytes,\
             'quota_bytes',COALESCE(quota_bytes,$2),'created_at',created_at) \
             FROM storage.accounts WHERE id=$1",
        )
        .bind(caller.account)
        .bind(self.db.default_quota())
        .fetch_one(&mut *self.read().await?)
        .await?;
        account["key_id"] = json!(caller.key);
        Ok(account)
    }
    pub async fn keys(&self) -> Result<Value, AppError> {
        let caller = self.caller()?;
        Ok(json!({"items": list(&mut *self.read().await?, caller.account).await?}))
    }
    /// The answer is the only place where the new key can be read.
    pub async fn create_key(&self, input: KeyInput) -> Result<Value, AppError> {
        let mut tx = self.write().await?;
        let caller = tx.caller;
        // Otherwise, whoever finds a key that expires soon could keep the account.
        let limit: Option<DateTime<Utc>> =
            sqlx::query_scalar("SELECT expires_at FROM storage.api_keys WHERE id=$1")
                .bind(caller.key)
                .fetch_one(&mut **tx)
                .await?;
        if limit.is_some_and(|limit| input.expires_at.is_none_or(|time| time > limit)) {
            return Err(AppError::Forbidden(
                "a key that expires can only create keys that expire before it: give expires_at, \
                 or ask the operator for a new key"
                    .into(),
            ));
        }
        let key = ApiKey::create(
            &mut tx,
            caller.account,
            &input.label,
            input.expires_at,
            Some(caller.key),
        )
        .await?;
        tx.commit().await?;
        Ok(json!({
            "id": key.id(), "key": key.reveal(), "label": input.label,
            "expires_at": input.expires_at,
        }))
    }
    /// Revoke a key of the caller, maybe the one in use. A second time changes nothing.
    pub async fn revoke_key(&self, id: Uuid) -> Result<(), AppError> {
        let mut tx = self.write().await?;
        let caller = tx.caller;
        let found = sqlx::query(
            "UPDATE storage.api_keys SET revoked_at=COALESCE(revoked_at,clock_timestamp()) \
             WHERE id=$1 AND account_id=$2",
        )
        .bind(id)
        .bind(caller.account)
        .execute(&mut **tx)
        .await?;
        if found.rows_affected() == 0 {
            return Err(AppError::NotFound);
        }
        tx.commit().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keys_are_recognisable_and_strictly_parsed() {
        let account = Uuid::new_v4();
        let (a, b) = (ApiKey::generate(account), ApiKey::generate(account));
        assert_ne!(a.text, b.text);
        let text = a.reveal();
        assert_eq!(text.len(), 138);
        let read = ApiKey::parse(text).unwrap();
        assert_eq!((read.account, read.id), (account, a.id));
        assert_eq!(read.sha256(), a.sha256());
        for wrong in [
            "",
            "osr_key_",
            &text[1..],
            &text[..137],
            &format!("{text}0"),
            &format!("{text}_"),
            &format!(" {text}"),
            &text.to_uppercase(),
            &text.replace("osr_key", "osr-key"),
            &text.replacen('_', "\0", 4),
        ] {
            assert!(ApiKey::parse(wrong).is_none(), "{wrong}");
        }
    }
}
