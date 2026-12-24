//! Exact quadratic objectives and their reduction to integer Ising form.
//!
//! Coefficients are read from the JSON text, because `serde_json` numbers are 64-bit: they would
//! turn 0.30000000000000004 or 100000000000000000001 into a neighbouring value.
use crate::error::{AppError, bad};
use num_bigint::{BigInt, Sign};
use num_integer::Integer;
use num_rational::BigRational;
use num_traits::{One, Zero};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::collections::{BTreeMap, BTreeSet};

/// Field of a problem's `data` that states its objective explicitly.
pub const FIELD: &str = "quadratic_objective";
/// Most digits accepted on each side of the decimal point. Every 64-bit float fits.
const MAX_DIGITS: usize = 400;
const MAX_TEXT: usize = 1000;
/// `data` fields that do not change the meaning of a MaxCut instance. Any other field might be a
/// constraint or a penalty, so its presence rules out deriving the objective from the edges.
const MAXCUT_FIELDS: [&str; 14] = [
    "comment",
    "description",
    "edges",
    "generator",
    "isolated_vertices",
    "label",
    "metadata",
    "name",
    "provenance",
    "references",
    "seed",
    "source",
    "source_id",
    "tags",
];
const ORDERING_FIELDS: [&str; 2] = ["vertex_order", "vertex_ordering"];

/// Minimise `sum(fields[i] * s[i]) + sum(J * s[i] * s[j])` over spins, where bit 0 is spin +1 and
/// bit 1 is spin -1. Coefficients are coprime integers. The objective as it was stated equals
/// `scale * energy + offset`; the scale is negative for a maximisation.
#[derive(Clone, Debug)]
pub struct Ising {
    pub fields: Vec<BigInt>,
    /// `(i, j, J)` with `i < j`, sorted, unique, nonzero.
    pub couplings: Vec<(u16, u16, BigInt)>,
    pub scale: BigRational,
    pub offset: BigRational,
}

/// What a problem definition says about its objective.
#[derive(Clone, Debug)]
pub enum Objective {
    Quadratic {
        ising: Ising,
        /// JSON object holding the `data` field that was read, with its exact numbers.
        exact: String,
        explicit: bool,
    },
    NotApplicable(String),
    /// The objective is quadratic, but outside of the range handled exactly.
    Unknown(String),
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Form {
    Qubo,
    Ising,
}
#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Sense {
    Minimize,
    Maximize,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input<'a> {
    form: Form,
    sense: Sense,
    #[serde(borrow, default)]
    linear: Vec<(usize, &'a RawValue)>,
    #[serde(borrow, default)]
    quadratic: Vec<(usize, usize, &'a RawValue)>,
    #[serde(borrow, default)]
    offset: Option<&'a RawValue>,
}

/// Read the objective of a problem from the JSON text of its `data`. Only an invalid explicit
/// objective is an error.
pub fn read(kind: &str, variables: usize, data: &str) -> Result<Objective, AppError> {
    let data: BTreeMap<String, &RawValue> = serde_json::from_str(data)?;
    let derived = maxcut(kind, variables, &data);
    let Some(text) = data.get(FIELD) else {
        return Ok(derived);
    };
    let ising = explicit(variables, text.get())
        .map_err(|message| bad(format!("invalid {FIELD}: {message}")))?;
    if let Objective::Quadratic { ising: other, .. } = &derived {
        if ising.fields != other.fields || ising.couplings != other.couplings {
            return Err(bad(format!(
                "{FIELD} differs from the MaxCut objective of the edges"
            )));
        }
    }
    Ok(Objective::Quadratic {
        ising,
        exact: format!("{{\"{FIELD}\":{}}}", text.get()),
        explicit: true,
    })
}

fn explicit(variables: usize, text: &str) -> Result<Ising, String> {
    let input: Input = serde_json::from_str(text).map_err(|error| error.to_string())?;
    let mut seen = BTreeSet::new();
    for &(i, _) in &input.linear {
        if i >= variables {
            return Err(format!("variable {i} is not below n_variables"));
        }
        if !seen.insert(i) {
            return Err(format!("duplicate linear term {i}"));
        }
    }
    pairs(variables, &input.quadratic)?;
    let number = |text: &RawValue| {
        decimal(text.get())
            .ok_or_else(|| "coefficients must be JSON numbers of at most 400 digits on each side of the decimal point".to_owned())
    };
    let linear = input.linear.iter().map(|&(_, value)| number(value));
    let quadratic = input.quadratic.iter().map(|&(_, _, value)| number(value));
    let offset = input.offset.map_or(Ok(Decimal::default()), number);
    let numbers: Vec<Decimal> = linear
        .chain(quadratic)
        .chain([offset])
        .collect::<Result<_, _>>()?;
    let (mut numbers, denominator) = common_denominator(&numbers);
    let mut constant = numbers.pop().unwrap_or_default();
    let mut quadratic = numbers.split_off(input.linear.len());
    let mut fields = vec![BigInt::zero(); variables];
    for (&(i, _), value) in input.linear.iter().zip(numbers) {
        fields[i] = value;
    }
    let denominator = match input.form {
        Form::Ising => denominator,
        // x = (1 - s) / 2, multiplied by 4.
        Form::Qubo => {
            constant *= 4;
            for field in &mut fields {
                *field *= -2;
                constant -= &*field;
            }
            for (&(i, j, _), value) in input.quadratic.iter().zip(&quadratic) {
                fields[i] -= value;
                fields[j] -= value;
                constant += value;
            }
            denominator * 4
        }
    };
    let couplings = input
        .quadratic
        .iter()
        .zip(quadratic.drain(..))
        .map(|(&(i, j, _), value)| (i, j, value))
        .collect();
    Ok(reduce(
        fields,
        couplings,
        constant,
        denominator,
        input.sense,
    ))
}

/// The cut of an unconstrained MaxCut instance, `sum(w * (1 - s[u] * s[v]) / 2)`, is maximised.
fn maxcut(kind: &str, variables: usize, data: &BTreeMap<String, &RawValue>) -> Objective {
    let kind_name: String = kind
        .chars()
        .filter(|c| !['-', '_', ' '].contains(c))
        .flat_map(char::to_lowercase)
        .collect();
    let not_applicable = |reason: String| {
        Objective::NotApplicable(format!("{reason}; state the objective in data.{FIELD}"))
    };
    if kind_name != "maxcut" {
        return not_applicable("no objective is derived for this kind of problem".into());
    }
    for (name, value) in data {
        let ordered = ORDERING_FIELDS.contains(&name.as_str())
            && serde_json::from_str::<Vec<usize>>(value.get())
                .is_ok_and(|order| order.into_iter().eq(0..variables));
        if !ordered && name != FIELD && !MAXCUT_FIELDS.contains(&name.as_str()) {
            let name: String = name.chars().take(64).collect();
            return not_applicable(format!("data.{name} could change the MaxCut objective"));
        }
    }
    let Some(text) = data.get("edges") else {
        return not_applicable("the MaxCut instance has no edges field".into());
    };
    let Ok(edges) = serde_json::from_str::<Vec<(usize, usize, &RawValue)>>(text.get()) else {
        return not_applicable("edges are not a list of [u,v,weight]".into());
    };
    if let Err(message) = pairs(variables, &edges) {
        return not_applicable(message);
    }
    let weights: Option<Vec<Decimal>> = edges
        .iter()
        .map(|(_, _, value)| decimal(value.get()))
        .collect();
    let Some(weights) = weights else {
        return Objective::Unknown("an edge weight has too many digits".into());
    };
    let (weights, denominator) = common_denominator(&weights);
    let total = weights.iter().sum();
    let couplings = edges
        .iter()
        .zip(weights)
        .map(|(&(i, j, _), weight)| (i, j, -weight))
        .collect();
    Objective::Quadratic {
        ising: reduce(
            vec![BigInt::zero(); variables],
            couplings,
            total,
            denominator * 2,
            Sense::Maximize,
        ),
        exact: format!("{{\"edges\":{}}}", text.get()),
        explicit: false,
    }
}

fn pairs(variables: usize, terms: &[(usize, usize, &RawValue)]) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    for &(i, j, _) in terms {
        if i >= variables || j >= variables {
            return Err(format!("pair [{i},{j}] is not below n_variables"));
        }
        if i == j {
            return Err(format!("pair [{i},{j}] joins a variable to itself"));
        }
        if !seen.insert((i.min(j), i.max(j))) {
            return Err(format!("duplicate pair [{i},{j}]"));
        }
    }
    Ok(())
}

fn reduce(
    mut fields: Vec<BigInt>,
    couplings: Vec<(usize, usize, BigInt)>,
    constant: BigInt,
    denominator: BigInt,
    sense: Sense,
) -> Ising {
    let mut couplings: Vec<(u16, u16, BigInt)> = couplings
        .into_iter()
        .filter(|(_, _, value)| !value.is_zero())
        .map(|(i, j, value)| (i.min(j) as u16, i.max(j) as u16, value))
        .collect();
    couplings.sort_unstable_by_key(|&(i, j, _)| (i, j));
    let mut divisor = BigInt::zero();
    for value in fields.iter().chain(couplings.iter().map(|(_, _, j)| j)) {
        divisor = divisor.gcd(value);
        if divisor.is_one() {
            break;
        }
    }
    if divisor.is_zero() {
        divisor = BigInt::one();
    }
    if sense == Sense::Maximize {
        divisor = -divisor;
    }
    for value in fields
        .iter_mut()
        .chain(couplings.iter_mut().map(|(_, _, j)| j))
    {
        *value /= &divisor;
    }
    Ising {
        fields,
        couplings,
        scale: BigRational::new(divisor, denominator.clone()),
        offset: BigRational::new(constant, denominator),
    }
}

/// `mantissa / 10^decimals`
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct Decimal {
    mantissa: BigInt,
    decimals: usize,
}

/// Exact value of a JSON number, or nothing if it is not one or has too many digits.
fn decimal(text: &str) -> Option<Decimal> {
    if text.len() > MAX_TEXT || !text.starts_with(|c: char| c == '-' || c.is_ascii_digit()) {
        return None;
    }
    let (number, exponent) = match text.split_once(['e', 'E']) {
        Some((number, exponent)) => (number, exponent.parse::<i64>().ok()?),
        None => (text, 0),
    };
    if exponent.unsigned_abs() as usize > MAX_TEXT {
        return None;
    }
    let (sign, number) = match number.strip_prefix('-') {
        Some(number) => (Sign::Minus, number),
        None => (Sign::Plus, number),
    };
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    let digits = format!("{whole}{fraction}");
    let significant = digits.trim_end_matches('0');
    if significant.trim_start_matches('0').is_empty() {
        return Some(Decimal::default());
    }
    // The value is `significant * 10^power`.
    let power = exponent - fraction.len() as i64 + (digits.len() - significant.len()) as i64;
    let length = significant.trim_start_matches('0').len() as i64;
    if -power > MAX_DIGITS as i64 || length + power > MAX_DIGITS as i64 {
        return None;
    }
    let mut digits = significant.to_owned();
    digits.extend(std::iter::repeat_n('0', power.max(0) as usize));
    let digits: Vec<u8> = digits.bytes().map(|digit| digit - b'0').collect();
    Some(Decimal {
        mantissa: BigInt::from_radix_be(sign, &digits, 10)?,
        decimals: (-power).max(0) as usize,
    })
}

fn common_denominator(numbers: &[Decimal]) -> (Vec<BigInt>, BigInt) {
    let decimals = numbers.iter().map(|x| x.decimals).max().unwrap_or(0);
    let power = |exponent: usize| BigInt::from(10).pow(exponent as u32);
    let integers = numbers
        .iter()
        .map(|x| &x.mantissa * power(decimals - x.decimals))
        .collect();
    (integers, power(decimals))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ising(kind: &str, variables: usize, data: &str) -> Ising {
        match read(kind, variables, data).unwrap() {
            Objective::Quadratic { ising, .. } => ising,
            other => panic!("{other:?}"),
        }
    }
    fn value(problem: &Ising, state: usize) -> BigRational {
        let spin = |i: usize| if state >> i & 1 == 1 { -1 } else { 1 };
        let mut energy = BigInt::zero();
        for (i, field) in problem.fields.iter().enumerate() {
            energy += field * spin(i);
        }
        for (i, j, coupling) in &problem.couplings {
            energy += coupling * spin(*i as usize) * spin(*j as usize);
        }
        &problem.scale * BigRational::from(energy) + &problem.offset
    }
    fn rational(text: &str) -> BigRational {
        text.parse().unwrap()
    }

    #[test]
    fn decimals_are_exact() {
        let check = |text: &str, expected: &str| {
            let Decimal { mantissa, decimals } = decimal(text).unwrap();
            let denominator = BigInt::from(10).pow(decimals as u32);
            assert_eq!(
                BigRational::new(mantissa, denominator),
                rational(expected),
                "{text}"
            );
        };
        check("0.1", "1/10");
        check("-2.50", "-5/2");
        check("1e2", "100");
        check("1.5E+1", "15");
        check("120e-3", "3/25");
        check("-0", "0");
        check("0.000", "0");
        check("0e5", "0");
        check("100000000000000000001", "100000000000000000001");
        check(
            "0.30000000000000004",
            "30000000000000004/100000000000000000",
        );
        assert!(decimal("5e-324").is_some());
        assert!(decimal("1.7976931348623157e308").is_some());
        for text in [
            "1e400",
            "1e-401",
            "0e-99999",
            "\"1\"",
            "null",
            "[1]",
            "1e99999999999999999999",
        ] {
            assert!(decimal(text).is_none(), "{text}");
        }
        assert!(decimal(&format!("0.1{}", "0".repeat(MAX_TEXT))).is_none());
    }

    #[test]
    fn forms_keep_their_values() {
        let qubo = ising(
            "x",
            3,
            r#"{"quadratic_objective":{"form":"qubo","sense":"maximize","linear":[[0,1.5],[2,-3]],"quadratic":[[1,0,0.1],[1,2,4]],"offset":7}}"#,
        );
        let linear = [1.5, 0.0, -3.0];
        for state in 0..8usize {
            let x = |i: usize| (state >> i & 1) as f64;
            let expected = (0..3).map(|i| linear[i] * x(i)).sum::<f64>()
                + 0.1 * x(0) * x(1)
                + 4.0 * x(1) * x(2)
                + 7.0;
            let actual = value(&qubo, state);
            assert_eq!(
                actual,
                rational(&format!("{}/10", (expected * 10.0).round()))
            );
        }
        assert!(qubo.scale < BigRational::zero());

        let spins = ising(
            "x",
            2,
            r#"{"quadratic_objective":{"form":"ising","sense":"minimize","linear":[[1,2]],"quadratic":[[0,1,-4]],"offset":0.5}}"#,
        );
        // Bit 0 is spin +1: state 0 has energy 2 - 4 + 1/2.
        assert_eq!(value(&spins, 0), rational("-3/2"));
        assert_eq!(value(&spins, 0b10), rational("5/2"));
        assert_eq!(spins.couplings, [(0, 1, BigInt::from(-2))]);

        let cut = ising("Max-Cut", 3, r#"{"edges":[[0,1,2.5],[2,1,-1]]}"#);
        for (state, expected) in [(0, "0"), (0b001, "5/2"), (0b010, "3/2"), (0b011, "-1")] {
            assert_eq!(value(&cut, state), rational(expected));
        }
    }

    #[test]
    fn zero_problems_and_zero_terms() {
        let zero = ising(
            "x",
            2,
            r#"{"quadratic_objective":{"form":"qubo","sense":"maximize","quadratic":[[0,1,0]],"offset":3}}"#,
        );
        assert!(zero.couplings.is_empty() && zero.fields.iter().all(Zero::is_zero));
        assert_eq!(value(&zero, 1), rational("3"));
    }

    #[test]
    fn invalid_explicit_objectives_are_rejected() {
        let base = json!({"form":"qubo","sense":"minimize"});
        let with = |name: &str, field: serde_json::Value| {
            let mut objective = base.clone();
            objective[name] = field;
            read("x", 3, &json!({FIELD: objective}).to_string())
        };
        assert!(with("offset", json!(1)).is_ok());
        for (name, field) in [
            ("form", json!("spin")),
            ("sense", json!("min")),
            ("sense", json!(null)),
            ("linear", json!([[3, 1]])),
            ("linear", json!([[-1, 1]])),
            ("linear", json!([[0.0, 1]])),
            ("linear", json!([[0, 1], [0, 2]])),
            ("linear", json!([[0, "1"]])),
            ("linear", json!([1, 2, 3])),
            ("linear", json!([[0, null]])),
            ("quadratic", json!([[0, 0, 1]])),
            ("quadratic", json!([[0, 1, 1], [1, 0, 1]])),
            ("quadratic", json!([[0, 3, 1]])),
            ("quadratic", json!([[0, 1]])),
            ("quadratic", json!([[0, 1, 1, 1]])),
            ("offset", json!("0")),
            ("quadratics", json!([])),
        ] {
            assert!(with(name, field.clone()).is_err(), "{name} {field}");
        }
        assert!(read("x", 3, r#"{"quadratic_objective":null}"#).is_err());
    }

    #[test]
    fn maxcut_is_derived_only_when_unambiguous() {
        let not_applicable = |kind: &str, data: &str| {
            matches!(read(kind, 3, data).unwrap(), Objective::NotApplicable(_))
        };
        for data in [
            r#"{"edges":[[0,1,1]],"isolated_vertices":[2],"name":"triangle"}"#,
            r#"{"edges":[],"vertex_ordering":[0,1,2]}"#,
        ] {
            assert!(!not_applicable("maxcut", data), "{data}");
        }
        assert!(not_applicable("tsp", r#"{"edges":[[0,1,1]]}"#));
        for data in [
            "{}",
            r#"{"edges":"none"}"#,
            r#"{"edges":[[0,1,1],[1,0,1]]}"#,
            r#"{"edges":[[1,1,1]]}"#,
            r#"{"edges":[[0,1,1]],"constraints":[]}"#,
            r#"{"edges":[[0,1,1]],"penalty":2}"#,
            r#"{"edges":[[0,1,1]],"vertex_ordering":[2,1,0]}"#,
        ] {
            assert!(not_applicable("maxcut", data), "{data}");
        }
        assert!(matches!(
            read("maxcut", 3, r#"{"edges":[[0,1,1e-900]]}"#).unwrap(),
            Objective::Unknown(_)
        ));
    }

    #[test]
    fn explicit_objective_must_agree_with_maxcut_edges() {
        let data = |sense: &str| {
            format!(
                r#"{{"edges":[[0,1,2]],"quadratic_objective":{{"form":"ising","sense":"{sense}","quadratic":[[0,1,1]]}}}}"#
            )
        };
        assert!(read("maxcut", 2, &data("minimize")).is_ok());
        assert!(read("maxcut", 2, &data("maximize")).is_err());
        assert!(read("custom", 2, &data("maximize")).is_ok());
    }
}
