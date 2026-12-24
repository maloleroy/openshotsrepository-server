//! Canonical labelling of Ising problems up to relabelling and spin flips.
//!
//! This is an individualisation-refinement search, the method behind nauty and Traces,
//! specialised to signed weighted graphs. Each variable `i` is represented by two literals,
//! `2i` (the variable) and `2i+1` (its complement). A coupling of colour `c` joins equal-sign
//! literals with colour `c` and opposite-sign literals with colour `-c`, so a spin flip is a swap
//! of the two literals and every symmetry becomes a permutation of literals.
//!
//! The result is part of the `qubo-canon-v1` scheme. Any change to the constants, the refinement
//! order, the cell choice or the leaf order changes published hashes and needs a new scheme name.
//! Hash collisions in this file can only make the search slower: leaves are compared exactly.
use std::{
    cmp::Ordering,
    collections::{HashMap, VecDeque},
    sync::atomic::{self, AtomicBool},
    time::Instant,
};

/// Largest number of variables; literals and positions fit `u16`.
pub const MAX_VARIABLES: usize = 256;
/// Leaves remembered to discover automorphisms. A cap only costs time, never correctness.
const MAX_LEAVES: usize = 4096;
/// Automorphisms remembered to skip equivalent branches. Same remark.
const MAX_GENERATORS: usize = 4096;
/// Work units between two looks at the clock and at the cancellation flag.
const CLOCK_INTERVAL: u64 = 1 << 18;

/// Ising problem whose exact coefficients were replaced by signed colours: `-c` is the colour of
/// the opposite coefficient, and 0 means that there is no field. Couplings have `i < j`, are
/// unique, and have nonzero colours.
#[derive(Clone, Debug)]
pub struct SignedGraph {
    pub fields: Vec<i32>,
    pub couplings: Vec<(u16, u16, i32)>,
}

/// Instance variable `i` becomes canonical variable `position[i]`, complemented if `flipped[i]`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Labelling {
    pub position: Vec<u16>,
    pub flipped: Vec<bool>,
}

/// Limits of one search. The work limit is deterministic; the deadline is a safety net.
#[derive(Clone, Copy, Debug)]
pub struct Limits<'a> {
    pub work: u64,
    pub deadline: Option<Instant>,
    pub cancelled: Option<&'a AtomicBool>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stop {
    WorkLimit,
    Deadline,
    Cancelled,
}

/// Work done, and the labelling unless a limit stopped the search.
#[derive(Debug)]
pub struct Outcome {
    pub work: u64,
    pub result: Result<Labelling, Stop>,
}

pub fn canonical_labelling(graph: &SignedGraph, limits: Limits) -> Outcome {
    let mut search = Search::new(graph, limits);
    let result = search.run();
    Outcome {
        work: search.work,
        result,
    }
}

/// splitmix64 finaliser.
const fn mix(value: u64) -> u64 {
    let z = value.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}
const PAIR: u64 = mix(1 << 40);
fn colour_mix(colour: i32) -> u64 {
    mix((2 << 40) | u64::from(colour as u32))
}

/// Ordered partition of the literals into cells. A cell is named by its first position.
#[derive(Clone)]
struct Partition {
    /// Literal at each position.
    elements: Vec<u16>,
    /// Position of each literal.
    positions: Vec<u16>,
    /// Cell of each literal.
    cell: Vec<u16>,
    /// Length of the cell starting at each position; meaningless elsewhere.
    length: Vec<u16>,
    cells: usize,
}
impl Partition {
    fn is_discrete(&self) -> bool {
        self.cells == self.elements.len()
    }
    fn members(&self, cell: u16) -> &[u16] {
        let start = cell as usize;
        &self.elements[start..start + self.length[start] as usize]
    }
    fn swap(&mut self, a: usize, b: usize) {
        self.elements.swap(a, b);
        self.positions[self.elements[a] as usize] = a as u16;
        self.positions[self.elements[b] as usize] = b as u16;
    }
    /// First cell of minimum length above one.
    fn target(&self) -> Option<u16> {
        let mut best: Option<u16> = None;
        let mut start = 0;
        while start < self.elements.len() {
            let length = self.length[start];
            if length > 1 && best.is_none_or(|cell| length < self.length[cell as usize]) {
                best = Some(start as u16);
                if length == 2 {
                    break;
                }
            }
            start += length as usize;
        }
        best
    }
    /// Move one literal into a cell of its own, in front of the rest of its cell.
    fn individualise(&mut self, literal: u16) -> u16 {
        let start = self.cell[literal as usize] as usize;
        self.swap(start, self.positions[literal as usize] as usize);
        let rest = self.length[start] - 1;
        self.length[start] = 1;
        self.length[start + 1] = rest;
        for position in start + 1..=start + rest as usize {
            self.cell[self.elements[position] as usize] = start as u16 + 1;
        }
        self.cells += 1;
        start as u16
    }
}

/// Events of one refinement, compared on the fly with the best refinement known at that depth.
/// Equal traces imply equal cell structures.
struct Trace {
    events: Vec<u64>,
    order: Ordering,
}
impl Trace {
    fn push(&mut self, event: u64, best: Option<&[u64]>) {
        if self.order == Ordering::Equal {
            self.order = match best {
                None => Ordering::Less,
                Some(best) => best
                    .get(self.events.len())
                    .map_or(Ordering::Greater, |other| event.cmp(other)),
            };
        }
        self.events.push(event);
    }
}

#[derive(Clone)]
struct Edge {
    variable: u16,
    same: u64,
    opposite: u64,
}

#[derive(Clone)]
struct Leaf {
    hash: u64,
    labelling: Labelling,
    path: Vec<u16>,
}

struct Node {
    partition: Partition,
    /// Children that may still lead to the canonical leaf.
    pending: Vec<u16>,
    /// Children that are done with: explored, being explored or worse than the best.
    handled: Vec<u16>,
    /// Orbits of the known automorphisms that fix the path to this node.
    orbits: Vec<u16>,
    generators_seen: usize,
}

struct Search<'a> {
    graph: &'a SignedGraph,
    limits: Limits<'a>,
    work: u64,
    next_clock: u64,
    variables: usize,
    adjacency: Vec<Vec<Edge>>,
    /// Coupling colours, `variables * variables`, symmetric.
    matrix: Vec<i32>,
    // Refinement scratch space.
    queue: VecDeque<u16>,
    queued: Vec<bool>,
    sums: Vec<u64>,
    seen: Vec<bool>,
    touched: Vec<u16>,
    touched_cells: Vec<u16>,
    touched_count: Vec<u16>,
    splitter: Vec<u16>,
    // Search state. `stack[d]` is the node reached by `path[..d]`.
    stack: Vec<Node>,
    path: Vec<u16>,
    best_traces: Vec<Vec<u64>>,
    best: Option<Leaf>,
    leaves: HashMap<u64, Leaf>,
    generators: Vec<Vec<u16>>,
}

impl<'a> Search<'a> {
    fn new(graph: &'a SignedGraph, limits: Limits<'a>) -> Self {
        let variables = graph.fields.len();
        assert!((1..=MAX_VARIABLES).contains(&variables));
        let literals = 2 * variables;
        let mut adjacency = vec![Vec::new(); variables];
        let mut matrix = vec![0; variables * variables];
        for &(i, j, colour) in &graph.couplings {
            let (same, opposite) = (colour_mix(colour), colour_mix(-colour));
            for (a, b) in [(i, j), (j, i)] {
                adjacency[a as usize].push(Edge {
                    variable: b,
                    same,
                    opposite,
                });
                matrix[a as usize * variables + b as usize] = colour;
            }
        }
        Self {
            graph,
            limits,
            work: 0,
            next_clock: 0,
            variables,
            adjacency,
            matrix,
            queue: VecDeque::new(),
            queued: vec![false; literals],
            sums: vec![0; literals],
            seen: vec![false; variables],
            touched: Vec::new(),
            touched_cells: Vec::new(),
            touched_count: vec![0; literals],
            splitter: Vec::new(),
            stack: Vec::new(),
            path: Vec::new(),
            best_traces: Vec::new(),
            best: None,
            leaves: HashMap::new(),
            generators: Vec::new(),
        }
    }

    fn spend(&mut self, units: usize) -> Result<(), Stop> {
        self.work += units as u64;
        if self.work > self.limits.work {
            return Err(Stop::WorkLimit);
        }
        if self.work >= self.next_clock {
            self.next_clock = self.work + CLOCK_INTERVAL;
            if self
                .limits
                .cancelled
                .is_some_and(|flag| flag.load(atomic::Ordering::Relaxed))
            {
                return Err(Stop::Cancelled);
            }
            if self.limits.deadline.is_some_and(|at| Instant::now() >= at) {
                return Err(Stop::Deadline);
            }
        }
        Ok(())
    }

    fn run(&mut self) -> Result<Labelling, Stop> {
        let mut root = self.root();
        self.refine(&mut root, None)?;
        self.enter(root)?;
        while let Some(depth) = self.stack.len().checked_sub(1) {
            self.path.truncate(depth);
            let Some(child) = self.next_child(depth)? else {
                self.stack.pop();
                continue;
            };
            let (partition, trace) = self.child(depth, child)?;
            match trace.order {
                Ordering::Greater => {}
                Ordering::Equal => {
                    self.path.push(child);
                    self.enter(partition)?;
                }
                Ordering::Less => self.keep_best_children(depth, child, trace.events)?,
            }
        }
        // The first descent always reaches a leaf, and a leaf is only dropped for a better one.
        Ok(self.best.take().expect("search visits a leaf").labelling)
    }

    /// Partition of the literals by field.
    fn root(&self) -> Partition {
        let literals = 2 * self.variables;
        let field = |literal: u16| {
            let colour = self.graph.fields[literal as usize / 2];
            if literal % 2 == 0 { colour } else { -colour }
        };
        let mut elements: Vec<u16> = (0..literals as u16).collect();
        elements.sort_unstable_by_key(|&literal| field(literal));
        let mut partition = Partition {
            positions: vec![0; literals],
            cell: vec![0; literals],
            length: vec![0; literals],
            cells: 0,
            elements,
        };
        let mut start = 0;
        for position in 0..literals {
            let literal = partition.elements[position];
            if position == 0 || field(partition.elements[position - 1]) != field(literal) {
                start = position;
                partition.cells += 1;
            }
            partition.positions[literal as usize] = position as u16;
            partition.cell[literal as usize] = start as u16;
            partition.length[start] += 1;
        }
        partition
    }

    /// Refine until literals of a cell see every other cell in the same way. At the root every
    /// cell is a splitter; otherwise the caller queued the individualised literal. Stops early when
    /// the trace is worse than `best`.
    fn refine(&mut self, p: &mut Partition, best: Option<&[u64]>) -> Result<Trace, Stop> {
        let mut trace = Trace {
            events: Vec::new(),
            order: Ordering::Equal,
        };
        if self.queue.is_empty() {
            let mut start = 0;
            while start < p.elements.len() {
                self.queue.push_back(start as u16);
                self.queued[start] = true;
                start += p.length[start] as usize;
            }
        }
        while let Some(cell) = self.queue.pop_front() {
            self.queued[cell as usize] = false;
            if p.is_discrete() || trace.order == Ordering::Greater {
                continue; // Only empties the queue.
            }
            self.splitter.clear();
            self.splitter.extend_from_slice(p.members(cell));
            let mut units = 0;
            for &literal in &self.splitter {
                let variable = literal as usize / 2;
                let edges = &self.adjacency[variable];
                units += edges.len() + 1;
                let sign = literal as usize % 2;
                for edge in edges {
                    let other = edge.variable as usize;
                    if !self.seen[other] {
                        self.seen[other] = true;
                        self.touched.push(edge.variable);
                    }
                    let sums = &mut self.sums[2 * other..2 * other + 2];
                    sums[sign] = sums[sign].wrapping_add(edge.same);
                    sums[1 - sign] = sums[1 - sign].wrapping_add(edge.opposite);
                }
                if !self.seen[variable] {
                    self.seen[variable] = true;
                    self.touched.push(variable as u16);
                }
                let mate = &mut self.sums[literal as usize ^ 1];
                *mate = mate.wrapping_add(PAIR);
            }
            units += self.split(p, &mut trace, best);
            self.spend(units)?;
        }
        if trace.order == Ordering::Equal
            && best.is_none_or(|events| trace.events.len() < events.len())
        {
            trace.order = Ordering::Less;
        }
        Ok(trace)
    }

    /// Split the touched cells by the sums collected from one splitter, and reset the sums.
    /// Returns the work done.
    fn split(&mut self, p: &mut Partition, trace: &mut Trace, best: Option<&[u64]>) -> usize {
        let mut units = 2 * self.touched.len();
        let mut singletons = 0u64;
        for index in 0..self.touched.len() {
            let variable = self.touched[index] as usize;
            self.seen[variable] = false;
            for literal in [2 * variable, 2 * variable + 1] {
                let start = p.cell[literal] as usize;
                let length = p.length[start] as usize;
                let sum = self.sums[literal];
                if length == 1 {
                    singletons = singletons.wrapping_add(mix(sum ^ mix(start as u64)));
                    self.sums[literal] = 0;
                } else if sum != 0 {
                    if self.touched_count[start] == 0 {
                        self.touched_cells.push(start as u16);
                    }
                    self.touched_count[start] += 1;
                    let end = start + length - self.touched_count[start] as usize;
                    p.swap(p.positions[literal] as usize, end);
                }
            }
        }
        self.touched.clear();
        trace.push(singletons, best);
        self.touched_cells.sort_unstable();
        for index in 0..self.touched_cells.len() {
            let start = self.touched_cells[index] as usize;
            let end = start + p.length[start] as usize;
            let mut from = end - self.touched_count[start] as usize;
            self.touched_count[start] = 0;
            units += 4 * (end - from) + 8;
            let sums = &mut self.sums;
            p.elements[from..end].sort_unstable_by_key(|&literal| sums[literal as usize]);
            for position in from..end {
                p.positions[p.elements[position] as usize] = position as u16;
            }
            // Fragments are ordered by sum; untouched literals have sum zero and come first.
            let (mut largest, mut largest_length) = (start, from - start);
            let first_new = self.queue.len();
            if from == start {
                from = fragment_end(p, sums, from, end);
                largest_length = from - start;
            }
            trace.push(sums[p.elements[start] as usize], best);
            trace.push(((start as u64) << 32) | (from - start) as u64, best);
            p.length[start] = (from - start) as u16;
            while from < end {
                let to = fragment_end(p, sums, from, end);
                trace.push(sums[p.elements[from] as usize], best);
                trace.push(((from as u64) << 32) | (to - from) as u64, best);
                p.length[from] = (to - from) as u16;
                p.cells += 1;
                for position in from..to {
                    p.cell[p.elements[position] as usize] = from as u16;
                }
                if to - from > largest_length {
                    (largest, largest_length) = (from, to - from);
                }
                self.queue.push_back(from as u16);
                self.queued[from] = true;
                from = to;
            }
            // Counts towards the whole cell are known, so one fragment is redundant.
            if !self.queued[start] && self.queue.len() > first_new && largest != start {
                for slot in self.queue.iter_mut().skip(first_new) {
                    if *slot == largest as u16 {
                        *slot = start as u16;
                    }
                }
                self.queued[largest] = false;
                self.queued[start] = true;
            }
            for &literal in &p.elements[start..end] {
                self.sums[literal as usize] = 0;
            }
        }
        self.touched_cells.clear();
        units
    }

    /// Refined partition of a child, compared with the best trace known at its depth.
    fn child(&mut self, depth: usize, literal: u16) -> Result<(Partition, Trace), Stop> {
        self.spend(self.variables / 4 + 1)?;
        let mut partition = self.stack[depth].partition.clone();
        let start = partition.individualise(literal);
        self.queue.push_back(start);
        self.queued[start as usize] = true;
        let best = self.best_traces.get_mut(depth).map(std::mem::take);
        let trace = self.refine(&mut partition, best.as_deref())?;
        if let Some(best) = best {
            self.best_traces[depth] = best;
        }
        Ok((partition, trace))
    }

    /// `first` improves on the best trace. Compare all its siblings before going deeper, so that
    /// only the best children of this node are ever explored.
    fn keep_best_children(
        &mut self,
        depth: usize,
        first: u16,
        events: Vec<u64>,
    ) -> Result<(), Stop> {
        let mut kept = vec![first];
        self.improve(depth, events);
        while let Some(child) = self.next_child(depth)? {
            let (_, trace) = self.child(depth, child)?;
            match trace.order {
                Ordering::Greater => {}
                Ordering::Equal => kept.push(child),
                Ordering::Less => {
                    self.improve(depth, trace.events);
                    kept = vec![child];
                }
            }
        }
        // `next_child` marked every child as handled; the kept ones are still to explore.
        let node = &mut self.stack[depth];
        node.handled.retain(|child| !kept.contains(child));
        node.pending = kept;
        Ok(())
    }

    fn improve(&mut self, depth: usize, events: Vec<u64>) {
        self.best_traces.truncate(depth);
        self.best_traces.push(events);
        self.best = None;
        self.leaves.clear();
    }

    /// Visit the node reached by the current path.
    fn enter(&mut self, partition: Partition) -> Result<(), Stop> {
        let Some(cell) = partition.target() else {
            return self.leaf(&partition);
        };
        let pending = partition.members(cell).to_vec();
        self.stack.push(Node {
            partition,
            pending,
            handled: Vec::new(),
            orbits: (0..2 * self.variables as u16).collect(),
            generators_seen: 0,
        });
        Ok(())
    }

    /// Next child that no known automorphism maps to a child already handled.
    fn next_child(&mut self, depth: usize) -> Result<Option<u16>, Stop> {
        let node = &mut self.stack[depth];
        if node.handled.is_empty() {
            let child = node.pending.pop();
            node.handled.extend(child);
            return Ok(child);
        }
        let mut units = node.handled.len() + node.orbits.len();
        for generator in &self.generators[node.generators_seen..] {
            units += 1;
            if self.path[..depth]
                .iter()
                .all(|&literal| generator[literal as usize] == literal)
            {
                units += generator.len();
                for (literal, &image) in generator.iter().enumerate() {
                    let (a, b) = (
                        find(&mut node.orbits, literal as u16),
                        find(&mut node.orbits, image),
                    );
                    node.orbits[a.max(b) as usize] = a.min(b);
                }
            }
        }
        node.generators_seen = self.generators.len();
        let mut done = vec![false; node.orbits.len()];
        for &child in &node.handled {
            done[find(&mut node.orbits, child) as usize] = true;
        }
        let mut found = None;
        while let Some(child) = node.pending.pop() {
            if !done[find(&mut node.orbits, child) as usize] {
                node.handled.push(child);
                found = Some(child);
                break;
            }
        }
        self.spend(units)?;
        Ok(found)
    }

    fn leaf(&mut self, partition: &Partition) -> Result<(), Stop> {
        self.spend(self.variables + self.graph.couplings.len())?;
        let mut order: Vec<u16> = (0..self.variables as u16).collect();
        let positions = &partition.positions;
        let first = |variable: u16| {
            let literal = 2 * variable as usize;
            positions[literal].min(positions[literal + 1])
        };
        order.sort_unstable_by_key(|&variable| first(variable));
        let mut labelling = Labelling {
            position: vec![0; self.variables],
            flipped: vec![false; self.variables],
        };
        for (position, &variable) in order.iter().enumerate() {
            let literal = 2 * variable as usize;
            labelling.position[variable as usize] = position as u16;
            labelling.flipped[variable as usize] = positions[literal + 1] < positions[literal];
        }
        let leaf = Leaf {
            hash: self.leaf_hash(&labelling),
            labelling,
            path: self.path.clone(),
        };
        if let Some(known) = self.leaves.get(&leaf.hash) {
            let generator = automorphism(&known.labelling, &leaf.labelling);
            if self.is_automorphism(&generator) {
                // The two branches are images of each other from their fork downwards.
                let fork = known
                    .path
                    .iter()
                    .zip(&leaf.path)
                    .take_while(|(a, b)| a == b)
                    .count();
                if known.path[..=fork]
                    .iter()
                    .zip(&leaf.path)
                    .all(|(&from, &to)| generator[from as usize] == to)
                {
                    self.stack.truncate(fork + 1);
                }
                if self.generators.len() < MAX_GENERATORS {
                    self.generators.push(generator);
                }
                return self.spend(self.graph.couplings.len());
            }
        }
        let better = self.best.as_ref().is_none_or(|best| {
            leaf.hash
                .cmp(&best.hash)
                .then_with(|| {
                    certificate(self.graph, &leaf.labelling)
                        .cmp(&certificate(self.graph, &best.labelling))
                })
                .is_lt()
        });
        if better || self.leaves.len() < MAX_LEAVES {
            self.leaves.entry(leaf.hash).or_insert_with(|| leaf.clone());
        }
        if better {
            self.best = Some(leaf);
        }
        Ok(())
    }

    /// Hash of the relabelled problem, independent of the order of the couplings.
    fn leaf_hash(&self, labelling: &Labelling) -> u64 {
        let (fields, couplings) = relabelled(self.graph, labelling);
        let mut hash = 0u64;
        for (position, colour) in fields {
            hash = hash.wrapping_add(mix(mix(position.into()) ^ u64::from(colour as u32)));
        }
        for (a, b, colour) in couplings {
            let pair = (1 << 32) | (u64::from(a) << 16) | u64::from(b);
            hash = hash.wrapping_add(mix(mix(pair) ^ u64::from(colour as u32)));
        }
        hash
    }

    fn is_automorphism(&self, generator: &[u16]) -> bool {
        let sign = |literal: u16| if literal % 2 == 0 { 1 } else { -1 };
        self.graph.fields.iter().enumerate().all(|(i, &colour)| {
            let image = generator[2 * i];
            colour == sign(image) * self.graph.fields[image as usize / 2]
        }) && self.graph.couplings.iter().all(|&(i, j, colour)| {
            let (a, b) = (generator[2 * i as usize], generator[2 * j as usize]);
            let index = a as usize / 2 * self.variables + b as usize / 2;
            colour == sign(a) * sign(b) * self.matrix[index]
        })
    }
}

fn fragment_end(p: &Partition, sums: &[u64], from: usize, end: usize) -> usize {
    let sum = sums[p.elements[from] as usize];
    (from + 1..end)
        .find(|&position| sums[p.elements[position] as usize] != sum)
        .unwrap_or(end)
}

fn find(parents: &mut [u16], literal: u16) -> u16 {
    let mut root = literal;
    while parents[root as usize] != root {
        parents[root as usize] = parents[parents[root as usize] as usize];
        root = parents[root as usize];
    }
    root
}

/// Literal permutation that sends the first labelling to the second one.
fn automorphism(from: &Labelling, to: &Labelling) -> Vec<u16> {
    let mut variable_at = vec![0u16; to.position.len()];
    for (variable, &position) in to.position.iter().enumerate() {
        variable_at[position as usize] = variable as u16;
    }
    from.position
        .iter()
        .zip(&from.flipped)
        .flat_map(|(&position, &flipped)| {
            let image = variable_at[position as usize];
            let literal = 2 * image + u16::from(flipped != to.flipped[image as usize]);
            [literal, literal ^ 1]
        })
        .collect()
}

/// The relabelled problem in a canonical order, with fields on the diagonal.
fn certificate(graph: &SignedGraph, labelling: &Labelling) -> Vec<(u16, u16, i32)> {
    let (fields, couplings) = relabelled(graph, labelling);
    let mut entries: Vec<_> = fields.map(|(i, colour)| (i, i, colour)).collect();
    entries.extend(couplings);
    entries.sort_unstable();
    entries
}

/// Fields and couplings after relabelling, in instance order.
fn relabelled<'a>(
    graph: &'a SignedGraph,
    labelling: &'a Labelling,
) -> (
    impl Iterator<Item = (u16, i32)> + 'a,
    impl Iterator<Item = (u16, u16, i32)> + 'a,
) {
    let place = move |variable: usize| {
        let sign = if labelling.flipped[variable] { -1 } else { 1 };
        (labelling.position[variable], sign)
    };
    let fields = graph.fields.iter().enumerate().map(move |(i, &colour)| {
        let (position, sign) = place(i);
        (position, sign * colour)
    });
    let couplings = graph.couplings.iter().map(move |&(i, j, colour)| {
        let ((a, s), (b, t)) = (place(i.into()), place(j.into()));
        (a.min(b), a.max(b), s * t * colour)
    });
    (fields, couplings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{Rng, SeedableRng, rngs::StdRng, seq::SliceRandom};

    const UNLIMITED: Limits = Limits {
        work: u64::MAX,
        deadline: None,
        cancelled: None,
    };

    fn canonical(graph: &SignedGraph) -> Vec<(u16, u16, i32)> {
        let labelling = canonical_labelling(graph, UNLIMITED).result.unwrap();
        certificate(graph, &labelling)
    }

    fn disguise(graph: &SignedGraph, rng: &mut StdRng) -> SignedGraph {
        let n = graph.fields.len();
        let mut position: Vec<u16> = (0..n as u16).collect();
        position.shuffle(rng);
        let labelling = Labelling {
            position,
            flipped: (0..n).map(|_| rng.r#gen()).collect(),
        };
        let (fields, couplings) = relabelled(graph, &labelling);
        let mut fields: Vec<_> = fields.collect();
        fields.sort_unstable();
        let mut couplings: Vec<_> = couplings.collect();
        couplings.shuffle(rng);
        SignedGraph {
            fields: fields.into_iter().map(|(_, colour)| colour).collect(),
            couplings,
        }
    }

    #[test]
    fn disguised_copies_have_one_canonical_form() {
        let mut rng = StdRng::seed_from_u64(1);
        for round in 0..200 {
            let n = rng.gen_range(1..=24);
            let palette = [[0, 1, 1], [0, 1, -1], [1, 1, 1], [0, 2, -3]][round % 4];
            let mut couplings = Vec::new();
            for j in 1..n as u16 {
                for i in 0..j {
                    let colour = *palette.choose(&mut rng).unwrap();
                    if colour != 0 {
                        couplings.push((i, j, colour));
                    }
                }
            }
            let strength = i32::from(round % 3 == 0);
            let fields = (0..n).map(|_| strength * rng.gen_range(-1..=1)).collect();
            let graph = SignedGraph { fields, couplings };
            let copy = disguise(&graph, &mut rng);
            assert_eq!(canonical(&graph), canonical(&copy), "{graph:?}");
        }
    }

    #[test]
    fn limits_stop_the_search() {
        let complete = SignedGraph {
            fields: vec![0; 64],
            couplings: (1..64)
                .flat_map(|j| (0..j).map(move |i| (i, j, 1)))
                .collect(),
        };
        let stop = |limits| canonical_labelling(&complete, limits).result.unwrap_err();
        let work = 10_000;
        assert_eq!(stop(Limits { work, ..UNLIMITED }), Stop::WorkLimit);
        let deadline = Some(Instant::now());
        assert_eq!(
            stop(Limits {
                deadline,
                ..UNLIMITED
            }),
            Stop::Deadline
        );
        let flag = AtomicBool::new(true);
        let cancelled = Some(&flag);
        assert_eq!(
            stop(Limits {
                cancelled,
                ..UNLIMITED
            }),
            Stop::Cancelled
        );
    }
}
