//! Physical forms of circuits, which let a search ignore how a circuit is written.
//!
//! Clients compute them. The server checks that the hash is the one of the stored document, not
//! that the document describes the circuit: readers have to check what matters to them.
use crate::{
    access::Writer,
    error::{AppError, bad},
    models::valid_hash,
};
use serde::Deserialize;
use serde_json::Value;
use sqlx::types::Json;
use std::collections::HashSet;
use uuid::Uuid;

pub const SCHEME: &str = "osr-physical-v1";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhysicalForm {
    scheme: String,
    hash: String,
    artifact_id: Uuid,
    /// For each classical bit, the measurement that sets it: a qubit, and the rank of the
    /// measurement among those of the qubit.
    outputs: Vec<Option<(u32, u32)>>,
}

/// SQL for the public form of a circuit `r`.
pub fn projection() -> String {
    format!(
        "to_jsonb(r)||jsonb_build_object('physical',(\
         SELECT jsonb_build_object('scheme',f.scheme,'hash',f.hash,'artifact_id',f.artifact_id,'outputs',f.outputs) \
         FROM circuit_forms f WHERE f.circuit_id=r.id AND f.scheme='{SCHEME}'))"
    )
}

/// SQL condition, up to the hash: a circuit ID belongs to the circuits with a physical hash.
pub const WITH_HASH: &str = "IN (SELECT circuit_id FROM circuit_forms WHERE hash=";

impl PhysicalForm {
    /// Read the `physical` field of a validated circuit.
    pub fn read(field: Value, circuit: &Value) -> Result<Option<Self>, AppError> {
        let form: Option<Self> = serde_json::from_value(field)
            .map_err(|error| bad(format!("invalid physical form: {error}")))?;
        let Some(form) = form else {
            return Ok(None);
        };
        let size = |name: &str| circuit[name].as_u64().unwrap_or(0);
        if form.scheme != SCHEME || !valid_hash(&form.hash) {
            return Err(bad(format!(
                "a physical form needs the scheme {SCHEME} and a SHA256"
            )));
        }
        let used: Vec<_> = form.outputs.iter().flatten().collect();
        if form.outputs.len() as u64 != size("n_clbits")
            || used
                .iter()
                .any(|(qubit, _)| *qubit as u64 >= size("n_qubits"))
            || used.iter().collect::<HashSet<_>>().len() != used.len()
        {
            return Err(bad(
                "outputs must give, for each classical bit, null or a distinct [qubit, rank]",
            ));
        }
        Ok(Some(form))
    }

    /// Attach the form to a circuit of the caller. A circuit keeps the first form that it gets,
    /// and gets none once it is public.
    pub(crate) async fn attach(&self, tx: &mut Writer, circuit: Uuid) -> Result<(), AppError> {
        let artifact: Option<(String, String)> =
            sqlx::query_as("SELECT sha256,format FROM artifacts WHERE id=$1")
                .bind(self.artifact_id)
                .fetch_optional(&mut ***tx)
                .await?;
        let (sha256, format) = artifact.ok_or_else(|| bad("unknown physical form artifact"))?;
        if sha256 != self.hash || format != self.scheme {
            return Err(bad("physical hash must match its artifact"));
        }
        let stored: Option<String> =
            sqlx::query_scalar("SELECT hash FROM circuit_forms WHERE circuit_id=$1 AND scheme=$2")
                .bind(circuit)
                .bind(&self.scheme)
                .fetch_optional(&mut ***tx)
                .await?;
        if let Some(stored) = stored {
            return if stored == self.hash {
                Ok(())
            } else {
                Err(AppError::Conflict(
                    "circuit already has another physical form".into(),
                ))
            };
        }
        let open: bool = sqlx::query_scalar("SELECT storage.can_change($1)")
            .bind(circuit)
            .fetch_one(&mut ***tx)
            .await?;
        if !open {
            return Err(AppError::Conflict(
                "this circuit cannot change any more: store it again with its physical form".into(),
            ));
        }
        sqlx::query("INSERT INTO storage.circuit_forms(circuit_id,scheme,hash,artifact_id,outputs) VALUES($1,$2,$3,$4,$5)")
            .bind(circuit)
            .bind(&self.scheme)
            .bind(&self.hash)
            .bind(self.artifact_id)
            .bind(Json(&self.outputs))
            .execute(&mut ***tx)
            .await?;
        Ok(())
    }
}
