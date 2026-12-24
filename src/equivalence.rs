//! Equivalence of quadratic problems: canonical form, witness and bounded execution.
//!
//! Two problems have the same `qubo-canon-v1` hash when relabelling variables, complementing
//! variables, scaling by a positive constant and adding a constant turn one into the other.
use crate::{
    error::AppError,
    labelling::{Labelling, Limits, SignedGraph, Stop, canonical_labelling},
    objective::{self, Ising, Objective},
};
use num_bigint::{BigInt, BigUint, Sign};
use num_rational::BigRational;
use num_traits::Zero;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fmt::Write,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

pub const SCHEME: &str = "qubo-canon-v1";
/// A work unit takes roughly 4 ns in an optimised build, so this is about two seconds.
pub const DEFAULT_WORK_LIMIT: u64 = 500_000_000;
/// Longest time a request waits for an analysis, including the wait for a free slot.
pub const REQUEST_TIME_LIMIT: Duration = Duration::from_secs(10);
/// Labellings running at the same time.
const SLOTS: usize = 2;

/// How an instance maps to its canonical form: canonical bit `variables[i]` is instance bit `i`,
/// complemented if `flips[i]`. The objective equals `scale * canonical energy + offset`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Witness {
    pub variables: Vec<u16>,
    pub flips: Vec<bool>,
    #[serde(with = "exact")]
    pub scale: BigRational,
    #[serde(with = "exact")]
    pub offset: BigRational,
}

/// Translation of the states of a source problem: target bit `variables[i]` is source bit `i`,
/// complemented if `flips[i]`. Target objective = `objective_scale` * source + `objective_offset`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Mapping {
    pub variables: Vec<u16>,
    pub flips: Vec<bool>,
    #[serde(with = "exact")]
    pub objective_scale: BigRational,
    #[serde(with = "exact")]
    pub objective_offset: BigRational,
}

/// Rationals as strings, `"-3/2"` or `"4"`.
mod exact {
    use num_rational::BigRational;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};
    pub fn serialize<S: Serializer>(value: &BigRational, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(value)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<BigRational, D::Error> {
        String::deserialize(d)?.parse().map_err(D::Error::custom)
    }
}

impl Witness {
    /// Mapping between two instances of the same canonical form.
    pub fn mapping_to(&self, target: &Self) -> Mapping {
        let mut target_variable = vec![0; target.variables.len()];
        for (variable, &canonical) in target.variables.iter().enumerate() {
            target_variable[canonical as usize] = variable as u16;
        }
        let variables: Vec<u16> = self
            .variables
            .iter()
            .map(|&canonical| target_variable[canonical as usize])
            .collect();
        let flips = self
            .flips
            .iter()
            .zip(&variables)
            .map(|(flip, &variable)| flip ^ target.flips[variable as usize])
            .collect();
        let objective_scale = &target.scale / &self.scale;
        Mapping {
            variables,
            flips,
            objective_offset: &target.offset - &objective_scale * &self.offset,
            objective_scale,
        }
    }
}

/// Outcome for one problem, as stored.
#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Canonical { hash: String, witness: Witness },
    NotApplicable(String),
    Unknown(String),
}
#[derive(Clone, Debug, PartialEq)]
pub struct Analysis {
    pub status: Status,
    /// Work units spent on the labelling. Another attempt at an unknown status is only useful
    /// with a higher limit.
    pub work: u64,
}

struct Canonical {
    fields: Vec<BigInt>,
    couplings: BTreeMap<(u16, u16), BigInt>,
}
impl Canonical {
    fn new(ising: &Ising, labelling: &Labelling) -> Self {
        let place = |variable: usize| {
            let sign = if labelling.flipped[variable] { -1 } else { 1 };
            (labelling.position[variable], sign)
        };
        let mut fields = vec![BigInt::zero(); ising.fields.len()];
        for (variable, field) in ising.fields.iter().enumerate() {
            let (position, sign) = place(variable);
            fields[position as usize] = field * sign;
        }
        let couplings = ising
            .couplings
            .iter()
            .map(|(i, j, coupling)| {
                let ((a, s), (b, t)) = (place(*i as usize), place(*j as usize));
                ((a.min(b), a.max(b)), coupling * (s * t))
            })
            .collect();
        Self { fields, couplings }
    }
    /// SHA-256 of the canonical problem written out, see `docs/database-design.md`.
    fn hash(&self) -> String {
        let mut text = format!("{SCHEME}\nn {}\n", self.fields.len());
        for (i, field) in self.fields.iter().enumerate() {
            if !field.is_zero() {
                writeln!(text, "h {i} {field}").expect("write to a string");
            }
        }
        for ((i, j), coupling) in &self.couplings {
            writeln!(text, "J {i} {j} {coupling}").expect("write to a string");
        }
        format!("{:x}", Sha256::digest(text))
    }
    /// Self-check, independent of how the canonical form was built: reading the canonical problem
    /// through the witness must give back every coefficient of the instance.
    fn reproduces(&self, ising: &Ising, witness: &Witness) -> bool {
        let n = ising.fields.len();
        let mut targets = witness.variables.clone();
        targets.sort_unstable();
        let negate = |value: &BigInt, negative: bool| if negative { -value } else { value.clone() };
        targets.into_iter().eq(0..n as u16)
            && witness.flips.len() == n
            && self.fields.len() == n
            && self.couplings.len() == ising.couplings.len()
            && (0..n).all(|i| {
                let field = &self.fields[witness.variables[i] as usize];
                negate(field, witness.flips[i]) == ising.fields[i]
            })
            && ising.couplings.iter().all(|(i, j, expected)| {
                let (i, j) = (*i as usize, *j as usize);
                let (a, b) = (witness.variables[i], witness.variables[j]);
                self.couplings
                    .get(&(a.min(b), a.max(b)))
                    .is_some_and(|coupling| {
                        negate(coupling, witness.flips[i] != witness.flips[j]) == *expected
                    })
            })
    }
}

/// Replaces each distinct magnitude by its rank, and keeps the sign.
struct Colours(Vec<BigUint>);
impl Colours {
    fn new<'a>(values: impl Iterator<Item = &'a BigInt>) -> Self {
        let mut magnitudes: Vec<_> = values
            .filter(|value| !value.is_zero())
            .map(|value| value.magnitude().clone())
            .collect();
        magnitudes.sort_unstable();
        magnitudes.dedup();
        Self(magnitudes)
    }
    fn of(&self, value: &BigInt) -> i32 {
        let colour = self
            .0
            .binary_search(value.magnitude())
            .map_or(0, |rank| rank as i32 + 1);
        if value.sign() == Sign::Minus {
            -colour
        } else {
            colour
        }
    }
}

pub fn analyse(ising: &Ising, limits: Limits) -> Analysis {
    let fields = Colours::new(ising.fields.iter());
    let couplings = Colours::new(ising.couplings.iter().map(|(_, _, value)| value));
    let graph = SignedGraph {
        fields: ising.fields.iter().map(|value| fields.of(value)).collect(),
        couplings: ising
            .couplings
            .iter()
            .map(|(i, j, value)| (*i, *j, couplings.of(value)))
            .collect(),
    };
    let outcome = canonical_labelling(&graph, limits);
    let status = match outcome.result {
        Err(Stop::WorkLimit) => Status::Unknown("work limit reached".into()),
        Err(Stop::Deadline) => Status::Unknown("time limit reached".into()),
        Err(Stop::Cancelled) => Status::Unknown("cancelled".into()),
        Ok(labelling) => {
            let canonical = Canonical::new(ising, &labelling);
            let witness = Witness {
                variables: labelling.position,
                flips: labelling.flipped,
                scale: ising.scale.clone(),
                offset: ising.offset.clone(),
            };
            if canonical.reproduces(ising, &witness) {
                Status::Canonical {
                    hash: canonical.hash(),
                    witness,
                }
            } else {
                tracing::error!("canonical form does not reproduce its instance");
                Status::Unknown("internal self-check failed".into())
            }
        }
    };
    Analysis {
        status,
        work: outcome.work,
    }
}

/// Stops the labelling when the future waiting for it is dropped.
struct CancelOnDrop(Arc<AtomicBool>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Runs the CPU work outside of the async runtime, within limits.
#[derive(Clone)]
pub struct Analyser {
    work_limit: u64,
    slots: Arc<Semaphore>,
}
impl Analyser {
    pub fn new(work_limit: u64) -> Self {
        Self {
            work_limit,
            slots: Arc::new(Semaphore::new(SLOTS)),
        }
    }
    pub fn work_limit(&self) -> u64 {
        self.work_limit
    }

    /// Read the objective of a problem from the JSON text of its `data`.
    pub async fn read(
        &self,
        kind: String,
        variables: usize,
        data: String,
    ) -> Result<Objective, AppError> {
        tokio::task::spawn_blocking(move || objective::read(&kind, variables, &data))
            .await
            .unwrap_or_else(|error| {
                tracing::error!(%error, "reading an objective failed");
                Ok(Objective::Unknown("internal failure".into()))
            })
    }

    /// Without a time limit, only the work limit can stop the labelling, so the outcome does not
    /// depend on the load of the machine.
    pub async fn analyse(&self, objective: Objective, time_limit: Option<Duration>) -> Analysis {
        let unknown = |reason: &str| Analysis {
            status: Status::Unknown(reason.into()),
            work: 0,
        };
        let ising = match objective {
            Objective::Quadratic { ising, .. } => ising,
            Objective::Unknown(reason) => return unknown(&reason),
            Objective::NotApplicable(reason) => {
                return Analysis {
                    status: Status::NotApplicable(reason),
                    work: 0,
                };
            }
        };
        let deadline = time_limit.map(|limit| Instant::now() + limit);
        let slot = self.slots.clone().acquire_owned();
        let slot = match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline.into(), slot).await,
            None => Ok(slot.await),
        };
        let Ok(Ok(slot)) = slot else {
            return unknown("server busy");
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let _guard = CancelOnDrop(cancelled.clone());
        let work = self.work_limit;
        let task = tokio::task::spawn_blocking(move || {
            let _slot = slot; // Released when the computation has really stopped.
            let limits = Limits {
                work,
                deadline,
                cancelled: Some(&cancelled),
            };
            analyse(&ising, limits)
        });
        task.await.unwrap_or_else(|error| {
            tracing::error!(%error, "labelling failed");
            unknown("internal failure")
        })
    }
}
