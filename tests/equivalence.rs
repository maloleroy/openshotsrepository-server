//! Checks of the `qubo-canon-v1` scheme against results obtained without it: exhaustive
//! enumeration, direct evaluation of the objectives, an unrelated canonical-labelling crate, and
//! graphs whose isomorphism is known.
use canonical_form::Canonize;
use num_rational::BigRational;
use osr_server::{
    equivalence::{self, Analyser, Mapping, Status, Witness},
    labelling::Limits,
    objective::{self, Objective},
};
use rand::{Rng, SeedableRng, rngs::StdRng, seq::SliceRandom};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    time::{Duration, Instant},
};

const UNLIMITED: Limits = Limits {
    work: u64::MAX,
    deadline: None,
    cancelled: None,
};

/// Quadratic function with coefficients in thousandths. Ising unless `qubo`.
#[derive(Clone, Debug)]
struct Model {
    qubo: bool,
    maximize: bool,
    linear: Vec<i64>,
    quadratic: BTreeMap<(usize, usize), i64>,
    offset: i64,
}
impl Model {
    fn ising(n: usize, couplings: impl IntoIterator<Item = (usize, usize, i64)>) -> Self {
        Self {
            qubo: false,
            maximize: false,
            linear: vec![0; n],
            quadratic: couplings
                .into_iter()
                .map(|(i, j, w)| ((i.min(j), i.max(j)), 1000 * w))
                .collect(),
            offset: 0,
        }
    }
    fn graph(n: usize, edges: impl IntoIterator<Item = (usize, usize)>) -> Self {
        Self::ising(n, edges.into_iter().map(|(i, j)| (i, j, 1)))
    }
    fn n(&self) -> usize {
        self.linear.len()
    }
    fn data(&self) -> String {
        let number = |v: i64| {
            let sign = if v < 0 { "-" } else { "" };
            format!("{sign}{}.{:03}", v.abs() / 1000, v.abs() % 1000)
        };
        let linear: Vec<String> = self
            .linear
            .iter()
            .enumerate()
            .map(|(i, &v)| format!("[{i},{}]", number(v)))
            .collect();
        let quadratic: Vec<String> = self
            .quadratic
            .iter()
            .map(|((i, j), &v)| format!("[{i},{j},{}]", number(v)))
            .collect();
        format!(
            r#"{{"quadratic_objective":{{"form":"{}","sense":"{}","linear":[{}],"quadratic":[{}],"offset":{}}}}}"#,
            if self.qubo { "qubo" } else { "ising" },
            if self.maximize {
                "maximize"
            } else {
                "minimize"
            },
            linear.join(","),
            quadratic.join(","),
            number(self.offset),
        )
    }
    /// Direct evaluation, in thousandths.
    fn value(&self, state: &[bool]) -> i64 {
        let x = |i: usize| match (self.qubo, state[i]) {
            (true, bit) => i64::from(bit),
            (false, bit) => 1 - 2 * i64::from(bit),
        };
        self.offset
            + (0..self.n()).map(|i| self.linear[i] * x(i)).sum::<i64>()
            + self
                .quadratic
                .iter()
                .map(|(&(i, j), &w)| w * x(i) * x(j))
                .sum::<i64>()
    }
    /// Random relabelling, complements, positive scale, offset and sense.
    fn disguise(&self, rng: &mut StdRng) -> Self {
        let n = self.n();
        let mut place: Vec<usize> = (0..n).collect();
        place.shuffle(rng);
        let flips: Vec<bool> = (0..n).map(|_| rng.r#gen()).collect();
        let mut linear = vec![0; n];
        let mut quadratic = BTreeMap::new();
        let mut offset = self.offset;
        for i in 0..n {
            let sign = if flips[i] { -1 } else { 1 };
            linear[place[i]] += sign * self.linear[i];
            if flips[i] && self.qubo {
                offset += self.linear[i];
            }
        }
        for (&(i, j), &w) in &self.quadratic {
            let sign = if flips[i] != flips[j] { -1 } else { 1 };
            let (a, b) = (place[i], place[j]);
            quadratic.insert((a.min(b), a.max(b)), sign * w);
            if self.qubo {
                // (1 - y_i) and (1 - y_j) expand into lower-order terms.
                match (flips[i], flips[j]) {
                    (true, true) => {
                        offset += w;
                        linear[a] -= w;
                        linear[b] -= w;
                    }
                    (true, false) => linear[b] += w,
                    (false, true) => linear[a] += w,
                    (false, false) => {}
                }
            }
        }
        let maximize: bool = rng.r#gen();
        let mut scale = rng.gen_range(1..=9);
        if maximize != self.maximize {
            scale = -scale;
        }
        Self {
            qubo: self.qubo,
            maximize,
            linear: linear.into_iter().map(|v| scale * v).collect(),
            quadratic: quadratic.into_iter().map(|(k, v)| (k, scale * v)).collect(),
            offset: scale * offset + rng.gen_range(-5000..5000),
        }
    }
    fn canonical(&self) -> (String, Witness) {
        canonical(self.n(), &self.data())
    }
    fn hash(&self) -> String {
        self.canonical().0
    }
}

fn canonical(variables: usize, data: &str) -> (String, Witness) {
    match equivalence::analyse(&reduced(variables, data), UNLIMITED).status {
        Status::Canonical { hash, witness } => (hash, witness),
        other => panic!("{other:?}"),
    }
}
fn reduced(variables: usize, data: &str) -> objective::Ising {
    match objective::read("custom", variables, data).unwrap() {
        Objective::Quadratic { ising, .. } => ising,
        other => panic!("{other:?}"),
    }
}
fn thousandths(value: i64) -> BigRational {
    BigRational::new(value.into(), 1000.into())
}
fn apply(mapping: &Mapping, state: &[bool]) -> Vec<bool> {
    let mut image = vec![false; state.len()];
    for (i, &bit) in state.iter().enumerate() {
        image[mapping.variables[i] as usize] = bit ^ mapping.flips[i];
    }
    image
}
fn check_mapping(a: &Model, b: &Model, rng: &mut StdRng) {
    let ((hash_a, from), (hash_b, to)) = (a.canonical(), b.canonical());
    assert_eq!(hash_a, hash_b, "{a:?}\n{b:?}");
    let mapping = from.mapping_to(&to);
    for _ in 0..20 {
        let state: Vec<bool> = (0..a.n()).map(|_| rng.r#gen()).collect();
        let image = apply(&mapping, &state);
        let expected =
            &mapping.objective_scale * thousandths(a.value(&state)) + &mapping.objective_offset;
        assert_eq!(thousandths(b.value(&image)), expected);
    }
}

/// Classes of all models with the given coefficients, built only from elementary moves: swapping
/// two neighbouring variables, flipping the first one, and dividing by two. Hashes must give
/// exactly the same classes.
fn exhaustive(n: usize, fields: bool, palette: &[i64]) -> usize {
    let pairs: Vec<(usize, usize)> = (0..n).flat_map(|j| (0..j).map(move |i| (i, j))).collect();
    let linear = if fields { n } else { 0 };
    let digits = linear + pairs.len();
    let count = palette.len().pow(digits as u32);
    let decode = |mut code: usize| -> Vec<i64> {
        (0..digits)
            .map(|_| {
                let value = palette[code % palette.len()];
                code /= palette.len();
                value
            })
            .collect()
    };
    let encode = |values: &[i64]| -> Option<usize> {
        values.iter().rev().try_fold(0, |code, value| {
            Some(code * palette.len() + palette.iter().position(|p| p == value)?)
        })
    };
    let pair = |i: usize, j: usize| {
        linear
            + pairs
                .iter()
                .position(|&p| p == (i.min(j), i.max(j)))
                .unwrap()
    };
    let mut parents: Vec<usize> = (0..count).collect();
    fn find(parents: &mut [usize], mut x: usize) -> usize {
        while parents[x] != x {
            parents[x] = parents[parents[x]];
            x = parents[x];
        }
        x
    }
    for code in 0..count {
        let values = decode(code);
        let mut images = Vec::new();
        for k in 1..n {
            let swap = |i: usize| {
                if i == k {
                    k - 1
                } else if i == k - 1 {
                    k
                } else {
                    i
                }
            };
            let mut image = values.clone();
            for (i, &value) in values[..linear].iter().enumerate() {
                image[swap(i)] = value;
            }
            for &(i, j) in &pairs {
                image[pair(swap(i), swap(j))] = values[pair(i, j)];
            }
            images.push(image);
        }
        let mut image = values.clone();
        if fields {
            image[0] = -values[0];
        }
        for j in 1..n {
            image[pair(0, j)] = -values[pair(0, j)];
        }
        images.push(image);
        if values.iter().all(|v| v % 2 == 0) {
            images.push(values.iter().map(|v| v / 2).collect());
        }
        for image in images {
            let image = encode(&image).expect("the palette is closed under the moves");
            let (a, b) = (find(&mut parents, code), find(&mut parents, image));
            parents[a] = b;
        }
    }
    let mut class_of_hash = HashMap::new();
    let mut hash_of_class = HashMap::new();
    for code in 0..count {
        let values = decode(code);
        let couplings = pairs.iter().map(|&(i, j)| (i, j, values[pair(i, j)]));
        let mut model = Model::ising(n, couplings);
        for (field, value) in model.linear.iter_mut().zip(&values[..linear]) {
            *field = 1000 * value;
        }
        let (hash, class) = (model.hash(), find(&mut parents, code));
        assert_eq!(*class_of_hash.entry(hash.clone()).or_insert(class), class);
        assert_eq!(*hash_of_class.entry(class).or_insert(hash.clone()), hash);
    }
    class_of_hash.len()
}

/// Number of classes of models with coefficients in {-1, 0, 1}, by Burnside's lemma: a signed
/// permutation fixes 3 values per cycle of terms, or only zero if going round the cycle flips the
/// sign.
fn burnside(n: usize, fields: bool) -> usize {
    let mut total = 0;
    let mut elements = 0;
    let mut permutations = vec![vec![]];
    for i in 0..n {
        permutations = permutations
            .into_iter()
            .flat_map(|p: Vec<usize>| {
                (0..=i).map(move |at| {
                    let mut p = p.clone();
                    p.insert(at, i);
                    p
                })
            })
            .collect();
    }
    for p in permutations {
        for signs in 0..1usize << n {
            let sign = |i: usize| signs >> i & 1;
            let mut terms: BTreeSet<(usize, usize)> =
                (0..n).flat_map(|j| (0..j).map(move |i| (i, j))).collect();
            if fields {
                terms.extend((0..n).map(|i| (i, i)));
            }
            let mut fixed = 1;
            while let Some(first) = terms.pop_first() {
                let (mut term, mut parity) = (first, 0);
                loop {
                    let (i, j) = term;
                    parity ^= if i == j { sign(i) } else { sign(i) ^ sign(j) };
                    term = (p[i].min(p[j]), p[i].max(p[j]));
                    if term == first {
                        break;
                    }
                    terms.remove(&term);
                }
                fixed *= if parity == 0 { 3 } else { 1 };
            }
            total += fixed;
            elements += 1;
        }
    }
    assert_eq!(total % elements, 0);
    total / elements
}

#[test]
fn small_problems_match_exhaustive_enumeration() {
    for (n, fields) in [(1, false), (2, false), (3, false), (4, false), (5, false)]
        .into_iter()
        .chain([(1, true), (2, true), (3, true), (4, true)])
    {
        let classes = exhaustive(n, fields, &[0, 1, -1]);
        assert_eq!(classes, burnside(n, fields), "n={n} fields={fields}");
        println!("n={n} fields={fields}: {classes} classes");
    }
    // Weights of different sizes, where a common factor matters.
    exhaustive(3, true, &[0, 1, -1, 2, -2]);
    exhaustive(4, false, &[0, 1, -1, 2, -2]);
}

#[test]
fn disguised_copies_match_and_mappings_preserve_objectives() {
    let mut rng = StdRng::seed_from_u64(2);
    for round in 0..600 {
        let n = rng.gen_range(1..=if round % 20 == 0 { 60 } else { 12 });
        let palette: &[i64] = [
            &[0, 1000][..],
            &[0, 1000, -1000],
            &[0, 100, 250, -3125],
            &[0, 0, 0, 1000],
        ][round % 4];
        let density = rng.gen_range(0.1..1.0);
        let mut model = Model::ising(n, []);
        model.qubo = round % 3 == 0;
        model.maximize = rng.r#gen();
        model.offset = rng.gen_range(-2000..2000);
        for j in 0..n {
            if round % 5 != 0 {
                model.linear[j] = *palette.choose(&mut rng).unwrap();
            }
            for i in 0..j {
                if rng.gen_bool(density) {
                    let weight = *palette.choose(&mut rng).unwrap();
                    model.quadratic.insert((i, j), weight);
                }
            }
        }
        let copy = model.disguise(&mut rng);
        check_mapping(&model, &copy, &mut rng);
    }
}

#[test]
fn qubo_ising_and_maxcut_forms_of_one_problem_match() {
    // Cut of the weighted path 0-1-2, written in three ways by hand.
    let cut = r#"{"edges":[[0,1,0.1],[1,2,3]]}"#;
    let ising = match objective::read("maxcut", 3, cut).unwrap() {
        Objective::Quadratic { ising, .. } => ising,
        other => panic!("{other:?}"),
    };
    let Status::Canonical { hash, .. } = equivalence::analyse(&ising, UNLIMITED).status else {
        panic!("not canonical");
    };
    for data in [
        r#"{"quadratic_objective":{"form":"qubo","sense":"maximize","linear":[[0,0.1],[1,3.1],[2,3]],"quadratic":[[0,1,-0.2],[1,2,-6]]}}"#,
        r#"{"quadratic_objective":{"form":"ising","sense":"minimize","quadratic":[[1,0,1e-1],[2,1,3.000]],"offset":-42}}"#,
        r#"{"quadratic_objective":{"form":"ising","sense":"maximize","quadratic":[[0,1,1],[0,2,30]]}}"#,
    ] {
        assert_eq!(canonical(3, data).0, hash, "{data}");
    }
}

#[test]
fn near_misses_do_not_match() {
    let cycle = |n: usize| (0..n).map(move |i| (i, (i + 1) % n));
    let differ = |a: &Model, b: &Model| assert_ne!(a.hash(), b.hash(), "{a:?}\n{b:?}");
    let same = |a: &Model, b: &Model| assert_eq!(a.hash(), b.hash(), "{a:?}\n{b:?}");
    let square =
        |signs: [i64; 4]| Model::ising(4, cycle(4).zip(signs).map(|((i, j), w)| (i, j, w)));
    // The sign of a cycle is the only invariant left by flips.
    same(&square([1, 1, 1, 1]), &square([-1, 1, -1, 1]));
    same(&square([1, 1, 1, 1]), &square([-1, -1, -1, -1]));
    differ(&square([1, 1, 1, 1]), &square([-1, 1, 1, 1]));
    differ(&square([1, 1, 1, 1]), &square([1, 1, 1, 2]));
    differ(
        &Model::ising(3, [(0, 1, 1), (1, 2, 1), (0, 2, 1)]),
        &Model::ising(3, [(0, 1, -1), (1, 2, -1), (0, 2, -1)]),
    );
    // Same degrees: a hexagon and two triangles, K33 and the prism.
    differ(
        &Model::graph(6, cycle(6)),
        &Model::graph(6, cycle(3).chain(cycle(3).map(|(i, j)| (i + 3, j + 3)))),
    );
    let k33 = (0..3).flat_map(|i| (3..6).map(move |j| (i, j)));
    let prism = cycle(3)
        .chain(cycle(3).map(|(i, j)| (i + 3, j + 3)))
        .chain((0..3).map(|i| (i, i + 3)));
    differ(&Model::graph(6, k33), &Model::graph(6, prism));
    // One edge moved, one isolated variable added.
    differ(
        &Model::graph(5, [(0, 1), (1, 2), (2, 3), (3, 4)]),
        &Model::graph(5, [(0, 1), (1, 2), (2, 3), (2, 4)]),
    );
    differ(&Model::graph(4, cycle(4)), &Model::graph(5, cycle(4)));
    // All trees on n spins have the same energies: Z = 2 (2 cosh b)^(n-1).
    let (path, star) = (
        Model::graph(4, [(0, 1), (1, 2), (2, 3)]),
        Model::graph(4, [(0, 1), (0, 2), (0, 3)]),
    );
    let energies = |model: &Model| {
        let states = (0..16).map(|s| [0, 1, 2, 3].map(|i| s >> i & 1 == 1));
        let mut values: Vec<i64> = states.map(|state| model.value(&state)).collect();
        values.sort_unstable();
        values
    };
    assert_eq!(energies(&path), energies(&star));
    differ(&path, &star);
}

#[test]
fn numbers_are_compared_exactly() {
    let hash = |a: &str, b: &str| {
        canonical(3, &format!(r#"{{"quadratic_objective":{{"form":"ising","sense":"minimize","quadratic":[[0,1,{a}],[1,2,{b}]]}}}}"#)).0
    };
    assert_eq!(hash("0.1", "0.3"), hash("1", "3"));
    assert_eq!(hash("0.1", "0.3"), hash("3e5", "1E+5"));
    assert_ne!(hash("0.1", "0.3"), hash("0.1", "0.30000000000000004"));
    assert_ne!(
        hash("1", "100000000000000000000"),
        hash("1", "100000000000000000001")
    );
    // Extreme but valid 64-bit floats, 600 orders of magnitude apart.
    assert_eq!(hash("1e-300", "2e300"), hash("2.0e300", "0.1e-299"));
    assert_ne!(hash("1e-300", "2e300"), hash("1e-300", "1e300"));
}

/// The hash can be recomputed from the witness by following the documentation.
#[test]
fn hash_is_the_documented_text() {
    let model = Model {
        qubo: false,
        maximize: false,
        linear: vec![0, -2000, 500],
        quadratic: BTreeMap::from([((0, 1), 1500), ((1, 2), -1000)]),
        offset: 0,
    };
    let (hash, witness) = model.canonical();
    // Coefficients divided by 1/2: h = [0, -4, 1], J01 = 3, J12 = -2.
    let sign = |i: usize| if witness.flips[i] { -1 } else { 1 };
    let at = |i: usize| witness.variables[i];
    let mut fields = [(at(1), -4 * sign(1)), (at(2), sign(2))];
    fields.sort_unstable();
    let mut couplings = [
        (at(0).min(at(1)), at(0).max(at(1)), 3 * sign(0) * sign(1)),
        (at(1).min(at(2)), at(1).max(at(2)), -2 * sign(1) * sign(2)),
    ];
    couplings.sort_unstable();
    let mut text = "qubo-canon-v1\nn 3\n".to_owned();
    for (i, h) in fields {
        text += &format!("h {i} {h}\n");
    }
    for (i, j, w) in couplings {
        text += &format!("J {i} {j} {w}\n");
    }
    assert_eq!(hash, format!("{:x}", Sha256::digest(text)));
}

/// The coloured graph on literals, for an unrelated canonical-labelling implementation.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Literals {
    colours: Vec<i64>,
    edges: BTreeSet<(usize, usize, i64)>,
}
impl Literals {
    fn new(model: &Model) -> Self {
        let ising = reduced(model.n(), &model.data());
        let integer = |v: &num_bigint::BigInt| i64::try_from(v).unwrap();
        let mut edges = BTreeSet::new();
        let mut join = |a: usize, b: usize, colour| edges.insert((a.min(b), a.max(b), colour));
        for i in 0..model.n() {
            join(2 * i, 2 * i + 1, i64::MAX);
        }
        for (i, j, w) in &ising.couplings {
            let (i, j, w) = (2 * *i as usize, 2 * *j as usize, integer(w));
            join(i, j, w);
            join(i + 1, j + 1, w);
            join(i, j + 1, -w);
            join(i + 1, j, -w);
        }
        Self {
            colours: ising
                .fields
                .iter()
                .flat_map(|h| [integer(h), -integer(h)])
                .collect(),
            edges,
        }
    }
}
impl Canonize for Literals {
    fn size(&self) -> usize {
        self.colours.len()
    }
    fn apply_morphism(&self, p: &[usize]) -> Self {
        let mut colours = vec![0; self.colours.len()];
        for (i, &colour) in self.colours.iter().enumerate() {
            colours[p[i]] = colour;
        }
        let edges = self
            .edges
            .iter()
            .map(|&(a, b, c)| (p[a].min(p[b]), p[a].max(p[b]), c))
            .collect();
        Self { colours, edges }
    }
    fn invariant_coloring(&self) -> Option<Vec<u64>> {
        Some(self.colours.iter().map(|&colour| colour as u64).collect())
    }
    fn invariant_neighborhood(&self, u: usize) -> Vec<Vec<usize>> {
        let palette: BTreeSet<i64> = self.edges.iter().map(|&(_, _, c)| c).collect();
        let near = |c: i64| {
            self.edges
                .iter()
                .filter_map(move |&(a, b, d)| match (a == u, b == u) {
                    (true, _) if c == d => Some(b),
                    (_, true) if c == d => Some(a),
                    _ => None,
                })
        };
        palette.into_iter().map(|c| near(c).collect()).collect()
    }
}

#[test]
fn verdicts_agree_with_an_independent_implementation() {
    let mut rng = StdRng::seed_from_u64(3);
    let mut verdicts = [0, 0];
    for round in 0..400 {
        let n = rng.gen_range(5..=9);
        let edges = regular(n + n % 2, 3 + round % 2, &mut rng);
        let signs: &[i64] = if round % 3 == 0 { &[1] } else { &[1, -1] };
        let weighted = |edges: &[(usize, usize)], rng: &mut StdRng| {
            Model::ising(
                n + n % 2,
                edges
                    .iter()
                    .map(|&(i, j)| (i, j, *signs.choose(rng).unwrap()))
                    .collect::<Vec<_>>(),
            )
        };
        let a = weighted(&edges, &mut rng);
        let b = match round % 4 {
            0 => a.disguise(&mut rng),
            1 => weighted(&edges, &mut rng),
            _ => weighted(&regular(n + n % 2, 3 + round % 2, &mut rng), &mut rng),
        };
        let expected = Literals::new(&a).canonical() == Literals::new(&b).canonical();
        assert_eq!(a.hash() == b.hash(), expected, "{a:?}\n{b:?}");
        verdicts[usize::from(expected)] += 1;
    }
    assert!(verdicts.iter().all(|&count| count >= 50), "{verdicts:?}");
}

fn regular(n: usize, degree: usize, rng: &mut StdRng) -> Vec<(usize, usize)> {
    loop {
        let mut points: Vec<usize> = (0..n * degree).map(|p| p / degree).collect();
        points.shuffle(rng);
        let edges: BTreeSet<_> = points
            .chunks(2)
            .map(|p| (p[0].min(p[1]), p[0].max(p[1])))
            .collect();
        if edges.len() == n * degree / 2 && edges.iter().all(|(a, b)| a != b) {
            return edges.into_iter().collect();
        }
    }
}
fn copies(count: usize, n: usize, edges: &[(usize, usize)]) -> Model {
    Model::graph(
        count * n,
        (0..count).flat_map(|c| edges.iter().map(move |&(i, j)| (c * n + i, c * n + j))),
    )
}
fn complete(n: usize) -> Vec<(usize, usize)> {
    (0..n).flat_map(|j| (0..j).map(move |i| (i, j))).collect()
}
/// Graph of a Latin square: cells are adjacent when they share a row, a column or a symbol.
/// Strongly regular, so refinement alone sees nothing.
fn latin(square: &[Vec<usize>]) -> Vec<(usize, usize)> {
    let k = square.len();
    let symbol = |cell: usize| square[cell / k][cell % k];
    complete(k * k)
        .into_iter()
        .filter(|&(a, b)| a / k == b / k || a % k == b % k || symbol(a) == symbol(b))
        .collect()
}
fn cyclic(k: usize) -> Vec<Vec<usize>> {
    (0..k)
        .map(|i| (0..k).map(|j| (i + j) % k).collect())
        .collect()
}

#[test]
fn symmetric_problems_with_up_to_256_variables() {
    let mut rng = StdRng::seed_from_u64(4);
    let paley = |q: usize| {
        let squares: BTreeSet<usize> = (1..q).map(|x| x * x % q).collect();
        Model::graph(
            q,
            complete(q)
                .into_iter()
                .filter(|(a, b)| squares.contains(&(b - a)))
                .collect::<Vec<_>>(),
        )
    };
    let torus = (0..256).flat_map(|v| [(v, (v + 16) % 256), (v, v / 16 * 16 + (v + 1) % 16)]);
    let hadamard = (0..128usize).flat_map(|i| {
        (0..128usize).map(move |j| (i, 128 + j, 1 - 2 * ((i & j).count_ones() as i64 % 2)))
    });
    let petersen: Vec<_> = (0..5)
        .flat_map(|i| [(i, (i + 1) % 5), (i, i + 5), (i + 5, (i + 2) % 5 + 5)])
        .collect();
    for (name, model) in [
        ("no coupling", Model::graph(256, [])),
        ("complete", Model::graph(256, complete(256))),
        ("64 complete graphs", copies(64, 4, &complete(4))),
        ("25 Petersen graphs", copies(25, 10, &petersen)),
        ("Paley", paley(229)),
        ("torus", Model::graph(256, torus)),
        ("Hadamard", Model::ising(256, hadamard)),
        ("Latin square", Model::graph(256, latin(&cyclic(16)))),
        ("cubic", Model::graph(256, regular(256, 3, &mut rng))),
    ] {
        let start = Instant::now();
        let copy = model.disguise(&mut rng);
        let limits = Limits {
            work: equivalence::DEFAULT_WORK_LIMIT,
            ..UNLIMITED
        };
        let within = equivalence::analyse(&reduced(model.n(), &model.data()), limits);
        assert!(
            matches!(within.status, Status::Canonical { .. }),
            "{name}: {} units",
            within.work
        );
        check_mapping(&model, &copy, &mut rng);
        println!(
            "{name}: {} units, {:?} for 3 runs",
            within.work,
            start.elapsed()
        );
    }
}

/// Pairs that colour refinement cannot tell apart, known to be different.
#[test]
fn hard_inequivalent_pairs_are_told_apart() {
    let mut rng = StdRng::seed_from_u64(5);
    // srg(16,6,2,2): the 4x4 rook graph and the Shrikhande graph.
    let rook: Vec<_> = complete(16)
        .into_iter()
        .filter(|(a, b)| a / 4 == b / 4 || a % 4 == b % 4)
        .collect();
    let shrikhande: Vec<_> = complete(16)
        .into_iter()
        .filter(|(a, b)| {
            let step = ((4 + b / 4 - a / 4) % 4, (4 + b % 4 - a % 4) % 4);
            [(0, 1), (0, 3), (1, 0), (3, 0), (1, 1), (3, 3)].contains(&step)
        })
        .collect();
    // srg(16,9,4,6): Latin squares of the two groups of order 4.
    let klein: Vec<Vec<usize>> = (0..4).map(|i| (0..4).map(|j| i ^ j).collect()).collect();
    for (a, b) in [(rook, shrikhande), (latin(&cyclic(4)), latin(&klein))] {
        assert_eq!(a.len(), b.len());
        let (a, b) = (Model::graph(16, a), Model::graph(16, b));
        assert_ne!(a.hash(), b.hash());
        assert_eq!(a.hash(), a.disguise(&mut rng).hash());
        assert_eq!(b.hash(), b.disguise(&mut rng).hash());
    }
}

fn random_latin(k: usize, rng: &mut StdRng) -> Vec<Vec<usize>> {
    let mut square: Vec<Vec<usize>> = Vec::new();
    let mut attempts = 0;
    while square.len() < k {
        let mut row: Vec<usize> = (0..k).collect();
        row.shuffle(rng);
        if (0..k).all(|column| square.iter().all(|other| other[column] != row[column])) {
            square.push(row);
        }
        attempts += 1;
        if attempts % 10_000 == 0 {
            square.clear();
        }
    }
    square
}

/// Disjoint random strongly regular graphs. Nothing prunes the product of their searches, which
/// needs several times the default work limit.
fn adversarial() -> Model {
    let mut rng = StdRng::seed_from_u64(6);
    let edges = (0..7).flat_map(|c| {
        latin(&random_latin(6, &mut rng))
            .into_iter()
            .map(move |(i, j)| (36 * c + i, 36 * c + j))
    });
    Model::graph(252, edges.collect::<Vec<_>>())
}

fn adversarial_objective() -> Objective {
    objective::read("custom", 252, &adversarial().data()).unwrap()
}

#[tokio::test]
async fn work_limit_gives_unknown_without_blocking_the_runtime() {
    let analyser = Analyser::new(equivalence::DEFAULT_WORK_LIMIT);
    let start = Instant::now();
    let mut ticks = 0;
    let analysis = analyser.analyse(adversarial_objective(), None);
    tokio::pin!(analysis);
    // The test runtime has one thread: ticks prove that it stays free.
    let analysis = loop {
        tokio::select! {
            analysis = &mut analysis => break analysis,
            () = tokio::time::sleep(Duration::from_millis(5)) => ticks += 1,
        }
    };
    assert_eq!(
        analysis.status,
        Status::Unknown("work limit reached".into())
    );
    assert!(analysis.work >= equivalence::DEFAULT_WORK_LIMIT);
    assert!(ticks >= 20, "{ticks} ticks");
    assert!(start.elapsed() < Duration::from_secs(20));
}

#[tokio::test]
async fn abandoned_and_late_computations_stop_using_the_cpu() {
    let analyser = Analyser::new(u64::MAX);
    let small = || objective::read("custom", 2, &Model::graph(2, [(0, 1)]).data()).unwrap();
    let abandoned = || {
        let analysis = analyser.analyse(adversarial_objective(), None);
        tokio::time::timeout(Duration::from_millis(200), analysis)
    };
    let request = analyser.analyse(small(), Some(Duration::from_millis(50)));
    // Futures are polled in order: the first two take the slots.
    let (a, b, busy) = tokio::join!(abandoned(), abandoned(), request);
    assert!(a.is_err() && b.is_err());
    assert_eq!(busy.status, Status::Unknown("server busy".into()));
    // Slots are released by the computations themselves, so a free slot means a free CPU.
    let start = Instant::now();
    let limit = Some(Duration::from_millis(100));
    let late = analyser.analyse(adversarial_objective(), limit).await;
    assert_eq!(late.status, Status::Unknown("time limit reached".into()));
    let (a, b) = tokio::join!(
        analyser.analyse(small(), None),
        analyser.analyse(small(), None)
    );
    for analysis in [a, b] {
        assert!(matches!(analysis.status, Status::Canonical { .. }));
    }
    assert!(start.elapsed() < Duration::from_secs(1));
}

/// Published hashes must never change. If this fails, the change needs a new scheme name.
#[test]
fn scheme_is_frozen() {
    let mut weighted = Model::ising(
        9,
        complete(9)
            .into_iter()
            .map(|(i, j)| (i, j, (i * j + i + j) as i64 % 5 - 2)),
    );
    weighted.quadratic.retain(|_, w| *w != 0);
    weighted.linear = (0..9).map(|i| 250 * (i * i % 4 - 1)).collect();
    let hashes = [
        Model::graph(1, []).hash(),
        Model::graph(4, [(0, 1), (1, 2), (2, 3), (0, 3)]).hash(),
        Model::graph(16, latin(&cyclic(4))).hash(),
        weighted.hash(),
    ];
    // The first one is `printf 'qubo-canon-v1\nn 1\n' | sha256sum`.
    let frozen = [
        "17f27e3d501da3a6f579bd26d17bf70d9f831b511166ac92b4a088cbd2aff9cd",
        "e6a8ef4509fdd89f0405f91ecf91a36c0a537417d75ac23300c0d649215ae033",
        "630af8646e4f8d758e3c1730a4352b670fae120db2b889a1f3775717d15fc11c",
        "93805991eb5ef49ef88c1eb7976ffa6ec87bbc49c9d28e7d2b5a4e3e6f407a6a",
    ];
    assert_eq!(hashes, frozen);
}
